//! `wisp diag` and the GUI's "Create diagnostics bundle": one zip in `%LOCALAPPDATA%\Wisp\diag`
//! with what a bug report needs. Everything passes through [`Redactor`] first; the bundle never
//! holds registry logins, tokens, environment values or the process environment.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use serde_json::Value;
use tokio::time::timeout;
use wisp_core::{EngineState, disk::DiskReport, metrics::MetricsSample};
use wisp_engine::context::{self, ConfigFile};
use wisp_ipc::{Client, EngineVersions};
use wisp_platform::wsl::cli;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use crate::{
    checks::evaluate,
    docker_api,
    facts::{DaemonFacts, Facts},
    gather::{Target, gather},
    redact::{HOSTNAME, Redactor},
    report::Report,
};

/// The newest log files that go in, and how much of each one's end.
const LOG_FILES: usize = 6;
const LOG_TAIL: u64 = 2 << 20;
const DAEMON_TIMEOUT: Duration = Duration::from_secs(20);
const READ_RELEASE: &str = "cat /etc/wisp-release 2>/dev/null || true";

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("cannot write {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot write the zip {}: {source}", path.display())]
    Zip {
        path: PathBuf,
        #[source]
        source: zip::result::ZipError,
    },
}

/// One file in the zip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub contents: String,
}

impl Entry {
    fn new(name: impl Into<String>, contents: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            contents: contents.into(),
        }
    }

    fn json<T: Serialize>(name: &str, value: &T, redactor: &Redactor) -> Self {
        let mut value = serde_json::to_value(value).unwrap_or(Value::Null);
        redactor.json(&mut value);
        Self::new(
            name,
            serde_json::to_string_pretty(&value).unwrap_or_default() + "\n",
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bundle {
    pub path: PathBuf,
    pub entries: Vec<String>,
    /// What could not be collected; also in `problems.txt`.
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonVersion {
    pub version: String,
    pub protocol: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WslVersions {
    pub wsl: String,
    pub kernel: Option<String>,
    pub windows: Option<String>,
    pub default_version: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Versions {
    pub wisp: String,
    pub os: String,
    pub wsl: Option<WslVersions>,
    pub wispd: Option<DaemonVersion>,
    pub engine_state: Option<EngineState>,
    pub engine: Option<EngineVersions>,
    pub distro_release: Option<String>,
    pub created_at: u64,
}

/// What [`collect`] read, before redaction.
#[derive(Debug, Clone, PartialEq)]
pub struct Collected {
    pub versions: Versions,
    pub doctor: Report,
    pub wisp_config: Option<String>,
    pub docker_config: Option<String>,
    pub docker_info: Option<Value>,
    pub wslconfig: Option<String>,
    pub metrics: Vec<MetricsSample>,
    pub disk: Option<DiskReport>,
    /// File name and the end of the file.
    pub logs: Vec<(String, String)>,
    pub problems: Vec<String>,
}

fn unix_seconds(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// `wisp-diag-20261211-143005.zip`, in UTC.
pub fn file_name(at: SystemTime) -> String {
    let seconds = unix_seconds(at);
    let days = i64::try_from(seconds / 86_400).unwrap_or(0);
    let (year, month, day) = civil_from_days(days);
    let rest = seconds % 86_400;
    format!(
        "wisp-diag-{year:04}{month:02}{day:02}-{:02}{:02}{:02}.zip",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60,
    )
}

const README: &str = "Wisp diagnostics bundle\n\
\n\
versions.json   versions of Wisp, wispd, the engine, WSL and Windows\n\
doctor.json     the results of `wisp doctor`\n\
config.toml     Wisp's settings\n\
docker/         the docker CLI config and `docker info`, while the engine runs\n\
wslconfig.txt   %USERPROFILE%\\.wslconfig\n\
metrics.json    the last five minutes of resource samples, disk.json the disk usage\n\
logs/           the end of the newest wispd, engine and app logs\n\
problems.txt    what could not be collected\n\
\n\
Registry logins, tokens, passwords, Authorization headers, credentials in URLs and\n\
environment values are replaced with <redacted>, the home directory with %USERPROFILE%,\n\
the user name with <user>, the computer's name with <hostname> and the registries of\n\
credential helpers with <registry-N>. Read the files before you share them.\n";

fn log_entry_name(name: &str, index: usize) -> String {
    use wisp_core::logging::LogApp;

    let known = [LogApp::Daemon, LogApp::Cli, LogApp::Gui, LogApp::Agent];
    if let Some((app, suffix)) = name.split_once('.')
        && known.iter().any(|kind| kind.file_prefix() == app)
        && (suffix == "log"
            || suffix
                .strip_suffix(".log")
                .or_else(|| suffix.strip_prefix("log."))
                .is_some_and(|date| {
                    date.len() == 10 && date.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                }))
    {
        return format!("logs/{name}");
    }
    format!("logs/other-{index}.log")
}

/// The files of the bundle, redacted.
pub fn entries(collected: &Collected, redactor: &Redactor) -> Vec<Entry> {
    let mut entries = vec![
        Entry::new("README.txt", README),
        Entry::json("versions.json", &collected.versions, redactor),
        Entry::json("doctor.json", &collected.doctor, redactor),
    ];
    if let Some(config) = &collected.wisp_config {
        entries.push(Entry::new("config.toml", redactor.toml(config)));
    }
    if let Some(config) = &collected.docker_config {
        let contents = match serde_json::from_str::<Value>(config) {
            Ok(value) => Entry::json("", &value, redactor).contents,
            Err(_) => redactor.assignments(config),
        };
        entries.push(Entry::new("docker/config.json", contents));
    }
    if let Some(info) = &collected.docker_info {
        let mut info = info.clone();
        if let Some(name) = info.get_mut("Name").filter(|name| name.is_string()) {
            *name = Value::String(HOSTNAME.to_owned());
        }
        entries.push(Entry::json("docker/info.json", &info, redactor));
    }
    if let Some(wslconfig) = &collected.wslconfig {
        entries.push(Entry::new("wslconfig.txt", redactor.assignments(wslconfig)));
    }
    if !collected.metrics.is_empty() {
        entries.push(Entry::json("metrics.json", &collected.metrics, redactor));
    }
    if let Some(disk) = &collected.disk {
        entries.push(Entry::json("disk.json", disk, redactor));
    }
    for (index, (name, text)) in collected.logs.iter().enumerate() {
        entries.push(Entry::new(log_entry_name(name, index), redactor.text(text)));
    }
    if !collected.problems.is_empty() {
        let text = collected.problems.join("\n") + "\n";
        entries.push(Entry::new("problems.txt", redactor.text(&text)));
    }
    entries
}

pub fn write_zip(path: &Path, entries: &[Entry]) -> Result<(), BundleError> {
    let zip_error = |source| BundleError::Zip {
        path: path.to_owned(),
        source,
    };
    let io_error = |source| BundleError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io_error)?;
    }
    let partial = path.with_extension("zip.partial");
    let file = fs::File::create(&partial).map_err(io_error)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for entry in entries {
        zip.start_file(entry.name.as_str(), options)
            .map_err(zip_error)?;
        zip.write_all(entry.contents.as_bytes()).map_err(io_error)?;
    }
    zip.finish()
        .map_err(zip_error)?
        .sync_all()
        .map_err(io_error)?;
    fs::rename(&partial, path).map_err(io_error)
}

fn read_optional(path: &Path, problems: &mut Vec<String>) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            problems.push(format!("cannot read {}: {e}", path.display()));
            None
        }
    }
}

fn tail(path: &Path, max: u64) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(match (start > 0, text.find('\n')) {
        (true, Some(newline)) => text[newline + 1..].to_owned(),
        _ => text.into_owned(),
    })
}

/// The newest files in the log directory, by modification time.
pub fn read_logs(dir: &Path, problems: &mut Vec<String>) -> Vec<(String, String)> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            problems.push(format!("cannot list {}: {e}", dir.display()));
            return Vec::new();
        }
    };
    let mut files: Vec<(SystemTime, PathBuf)> = listing
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            meta.is_file()
                .then(|| (meta.modified().unwrap_or(UNIX_EPOCH), entry.path()))
        })
        .collect();
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    files
        .into_iter()
        .take(LOG_FILES)
        .filter_map(|(_, path)| {
            let name = path.file_name()?.to_string_lossy().into_owned();
            match tail(&path, LOG_TAIL) {
                Ok(text) => Some((name, text)),
                Err(e) => {
                    problems.push(format!("cannot read {}: {e}", path.display()));
                    None
                }
            }
        })
        .collect()
}

fn wsl_versions(facts: &Facts) -> Option<WslVersions> {
    let info = facts.wsl.as_ref().ok()?;
    Some(WslVersions {
        wsl: info.version.wsl.to_string(),
        kernel: info.version.kernel.clone(),
        windows: info.version.windows.clone(),
        default_version: info.default_version,
    })
}

async fn docker_info(pipe: &str) -> Result<Value, docker_api::DockerApiError> {
    let response = docker_api::get(docker_api::open(pipe).await?, "/info").await?;
    Ok(serde_json::from_slice(&response.body)?)
}

struct FromDaemon {
    engine: Option<EngineVersions>,
    metrics: Vec<MetricsSample>,
    disk: Option<DiskReport>,
}

async fn from_daemon(client: &Client, running: bool, problems: &mut Vec<String>) -> FromDaemon {
    let mut out = FromDaemon {
        engine: None,
        metrics: Vec::new(),
        disk: None,
    };
    if running {
        match timeout(DAEMON_TIMEOUT, client.get_engine_versions()).await {
            Ok(Ok(versions)) => out.engine = versions,
            Ok(Err(e)) => problems.push(format!("engine versions: {e}")),
            Err(_) => problems.push("engine versions: wispd did not answer".to_owned()),
        }
    }
    match timeout(DAEMON_TIMEOUT, client.get_metrics()).await {
        Ok(Ok(samples)) => out.metrics = samples,
        Ok(Err(e)) => problems.push(format!("metrics: {e}")),
        Err(_) => problems.push("metrics: wispd did not answer".to_owned()),
    }
    match timeout(DAEMON_TIMEOUT, client.disk_usage()).await {
        Ok(Ok(disk)) => out.disk = Some(disk),
        Ok(Err(e)) => problems.push(format!("disk usage: {e}")),
        Err(_) => problems.push("disk usage: wispd did not answer".to_owned()),
    }
    out
}

/// Reads everything for the bundle. Only reads: a stopped engine stays stopped, because the
/// Docker API and the distro are asked only while the engine runs.
pub async fn collect(target: &Target, now: SystemTime) -> Collected {
    let mut problems = Vec::new();
    let facts = gather(target).await;
    let doctor = Report::new(evaluate(&facts));
    let (wispd, engine_state) = match &facts.daemon {
        DaemonFacts::Running {
            version,
            protocol_version,
            state,
            ..
        } => (
            Some(DaemonVersion {
                version: version.clone(),
                protocol: protocol_version.clone(),
            }),
            state.as_ref().ok().cloned(),
        ),
        _ => (None, None),
    };
    let running = engine_state == Some(EngineState::Running);
    let daemon = match target.connect().await {
        Ok(Some(client)) => Some(from_daemon(&client, running, &mut problems).await),
        Ok(None) => None,
        Err(e) => {
            problems.push(format!("wispd: {e}"));
            None
        }
    };
    let (engine, metrics, disk) =
        daemon.map_or((None, Vec::new(), None), |d| (d.engine, d.metrics, d.disk));
    let mut docker_info_value = None;
    let mut distro_release = None;
    if running {
        match docker_info(&target.docker_pipe).await {
            Ok(info) => docker_info_value = Some(info),
            Err(e) => problems.push(format!("docker info: {e}")),
        }
        match cli::exec(&target.distro, "/bin/sh", &["-c", READ_RELEASE]).await {
            Ok(text) if !text.trim().is_empty() => distro_release = Some(text.trim().to_owned()),
            Ok(_) => {}
            Err(e) => problems.push(format!("distro release: {e}")),
        }
    }
    let docker_config = context::docker_config_dir()
        .ok()
        .and_then(|dir| ConfigFile::load(&dir).ok())
        .and_then(|file| read_optional(file.path(), &mut problems));
    let wslconfig = std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join(".wslconfig"))
        .and_then(|path| read_optional(&path, &mut problems));
    let wisp_config = read_optional(&target.paths.config_file(), &mut problems);
    let logs = read_logs(&target.paths.logs_dir(), &mut problems);
    Collected {
        versions: Versions {
            wisp: wisp_core::VERSION.to_owned(),
            os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            wsl: wsl_versions(&facts),
            wispd,
            engine_state,
            engine,
            distro_release,
            created_at: unix_seconds(now),
        },
        doctor,
        wisp_config,
        docker_config,
        docker_info: docker_info_value,
        wslconfig,
        metrics,
        disk,
        logs,
        problems,
    }
}

/// Collects, redacts and writes the bundle into `Paths::diag_dir`.
pub async fn create(target: &Target) -> Result<Bundle, BundleError> {
    let now = SystemTime::now();
    let collected = collect(target, now).await;
    let path = target.paths.diag_dir().join(file_name(now));
    let destination = path.clone();
    tokio::task::spawn_blocking(move || export(destination, &collected, &Redactor::from_env()))
        .await
        .map_err(|e| BundleError::Io {
            path,
            source: io::Error::other(e),
        })?
}

fn export(
    path: PathBuf,
    collected: &Collected,
    redactor: &Redactor,
) -> Result<Bundle, BundleError> {
    let entries = entries(collected, redactor);
    write_zip(&path, &entries)?;
    Ok(Bundle {
        path,
        entries: entries.into_iter().map(|entry| entry.name).collect(),
        problems: collected
            .problems
            .iter()
            .map(|p| redactor.text(p))
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use zip::ZipArchive;

    use super::*;
    use crate::fixtures::healthy;

    fn collected() -> Collected {
        Collected {
            versions: Versions {
                wisp: "0.1.0".to_owned(),
                os: "windows x86_64".to_owned(),
                wsl: wsl_versions(&healthy()),
                wispd: Some(DaemonVersion {
                    version: "0.1.0".to_owned(),
                    protocol: "1.3".to_owned(),
                }),
                engine_state: Some(EngineState::Running),
                engine: None,
                distro_release: Some("WISP_VERSION=0.1.0".to_owned()),
                created_at: 1_796_983_200,
            },
            doctor: Report::new(evaluate(&healthy())),
            wisp_config: Some(
                "[docker.daemon.proxies]\nhttp-proxy = \"http://alice:hunter2@proxy:3128\"\n"
                    .to_owned(),
            ),
            docker_config: Some(
                json!({
                    "auths": {"registry.example.com": {"auth": "YWxpY2U6aHVudGVyMg=="}},
                    "credsStore": "wincred",
                    "credHelpers": {"registry.corp.example": "ecr-login"},
                })
                .to_string(),
            ),
            docker_info: Some(json!({
                "Name": "build-box",
                "Labels": ["built-on=BUILD-BOX"],
                "HttpProxy": "http://alice:hunter2@proxy:3128",
                "Env": ["SECRET_PLAN=world-domination"],
            })),
            wslconfig: Some(
                "[wsl2]\nmemory=8GB\nswapFile=C:\\\\Users\\\\alice\\\\swap.vhdx\n".to_owned(),
            ),
            metrics: vec![MetricsSample::default()],
            disk: Some(DiskReport::default()),
            logs: vec![(
                "wispd.log.2026-12-11".to_owned(),
                [
                    "INFO login token=abc123",
                    r"INFO C:\Users\Alice\AppData ok",
                    r#"INFO config path="C:\\Users\\Alice\\AppData\\Roaming\\Wisp""#,
                    "INFO bind /mnt/c/Users/alice/src and /run/desktop/mnt/host/c/Users/alice",
                    r"INFO temp C:\Users\ALICE~1\AppData\Local\Temp",
                    "INFO owner alice",
                    "DEBUG Authorization: token ghp_abc",
                    "DEBUG X-Registry-Auth: eyJ1c2VybmFtZSI6ImFsaWNlIn0=",
                    r#"DEBUG password="hunter two words" password=abc,defleak"#,
                    r#"DEBUG {"token":"ab\"cdleak"}"#,
                    "DEBUG https://bob:pa/ss@host https://bob:p#ss@host",
                    "DEBUG AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI SECRET_KEY=s3cr3t",
                    "",
                ]
                .join("\n"),
            )],
            problems: vec!["docker info: timed out".to_owned()],
        }
    }

    #[test]
    fn file_names_carry_the_utc_time() {
        let at = UNIX_EPOCH + Duration::from_secs(1_796_999_405);
        assert_eq!(file_name(at), "wisp-diag-20261211-143005.zip");
        assert_eq!(file_name(UNIX_EPOCH), "wisp-diag-19700101-000000.zip");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(file_name(leap), "wisp-diag-20000229-000000.zip");
    }

    #[test]
    fn the_zip_holds_every_part_and_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diag").join("bundle.zip");
        let redactor = Redactor::new(Some(r"C:\Users\Alice".to_owned()))
            .with_home(Some(r"C:\Users\ALICE~1".to_owned()))
            .with_hostname(Some("BUILD-BOX".to_owned()));
        let entries = entries(&collected(), &redactor);
        write_zip(&path, &entries).unwrap();
        assert!(!path.with_extension("zip.partial").exists());

        let mut archive = ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let mut names = Vec::new();
        let mut all = String::new();
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).unwrap();
            names.push(file.name().unwrap().into_owned());
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            all.push_str(&text);
        }
        assert_eq!(
            names,
            [
                "README.txt",
                "versions.json",
                "doctor.json",
                "config.toml",
                "docker/config.json",
                "docker/info.json",
                "wslconfig.txt",
                "metrics.json",
                "disk.json",
                "logs/wispd.log.2026-12-11",
                "problems.txt",
            ],
        );
        for secret in [
            "YWxpY2U6aHVudGVyMg==",
            "registry.example.com",
            "hunter2",
            "world-domination",
            "abc123",
            "Alice",
            "build-box",
            "BUILD-BOX",
            "alice",
            "ALICE~1",
            "registry.corp.example",
            "ghp_abc",
            "eyJ1c2VybmFtZSI6",
            "two words",
            "defleak",
            "cdleak",
            "ss@host",
            "p#ss",
            "wJalrXUtnFEMI",
            "s3cr3t",
        ] {
            assert!(!all.contains(secret), "{secret} is in the bundle");
        }
        assert!(all.contains("\"<registry-1>\": \"ecr-login\""), "{all}");
        assert!(all.contains(r"swapFile=%USERPROFILE%\\swap.vhdx"), "{all}");
        assert!(all.contains("/mnt/c/Users/<user>/src"), "{all}");
        assert!(all.contains(r"temp %USERPROFILE%\AppData"), "{all}");
        assert!(all.contains("\"auths\": \"<redacted>\""), "{all}");
        assert!(all.contains("\"credsStore\": \"wincred\""), "{all}");
        assert!(all.contains("SECRET_PLAN=<redacted>"), "{all}");
        assert!(all.contains("%USERPROFILE%\\AppData"), "{all}");
        assert!(all.contains("\"Name\": \"<hostname>\""), "{all}");
        assert!(all.contains("built-on=<hostname>"), "{all}");
        assert!(all.contains("\"engine_pipe\""), "the doctor results: {all}");
    }

    #[test]
    fn diagnostic_metadata_hides_log_names_and_collection_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.zip");
        let redactor = Redactor::new(Some(r"C:\Users\Alice".to_owned()));
        let mut data = collected();
        for name in [
            "token=sample-canary.log",
            "Alice.log",
            "wispd.2026-12-11.log",
        ] {
            data.logs.push((name.to_owned(), "safe line".to_owned()));
        }
        data.problems
            .push(r"C:\Users\Alice password=sample-problem".to_owned());
        let bundle = export(path.clone(), &data, &redactor).unwrap();
        assert_eq!(bundle.path, path);
        let mut zip = ZipArchive::new(fs::File::open(path).unwrap()).unwrap();
        let names = zip
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, bundle.entries);
        for name in [
            "logs/other-1.log",
            "logs/other-2.log",
            "logs/wispd.2026-12-11.log",
        ] {
            assert!(names.iter().any(|entry| entry == name));
        }
        let mut problems = String::new();
        zip.by_name("problems.txt")
            .unwrap()
            .read_to_string(&mut problems)
            .unwrap();
        assert_eq!(problems, bundle.problems.join("\n") + "\n");
        let summary = serde_json::to_string(&bundle).unwrap();
        for secret in ["sample-canary", "sample-problem", "Alice"] {
            assert!(!summary.contains(secret));
        }
    }

    #[test]
    fn logs_are_the_newest_files_cut_at_a_line() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..8 {
            let path = dir.path().join(format!("wispd.log.{i}"));
            fs::write(&path, format!("line {i}\n")).unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000 + i))
                .unwrap();
        }
        let mut problems = Vec::new();
        let logs = read_logs(dir.path(), &mut problems);
        assert!(problems.is_empty());
        let names: Vec<&str> = logs.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names.len(), LOG_FILES);
        assert_eq!(names[0], "wispd.log.7");
        assert_eq!(logs[0].1, "line 7\n");

        let long = dir.path().join("long.log");
        fs::write(&long, "first line\nsecond line\nthird\n").unwrap();
        assert_eq!(tail(&long, 15).unwrap(), "third\n");
        assert!(read_logs(&dir.path().join("missing"), &mut problems).is_empty());
    }
}

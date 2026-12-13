//! Buildx runs against the same relay as the GUI, independent of the selected Docker context.
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use super::compose::{ProcessEvent, ProcessRunner, cli::CommandLine};
use crate::state::{logs::LogSource, timestamp::Timestamp};
use futures_util::StreamExt;
use serde_json::Value;
use wisp_core::Paths;

mod lifecycle;
pub use lifecycle::BuilderAction;

const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_RECORDS: usize = 100;

#[derive(Debug, PartialEq)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub summary: String,
}

#[derive(Debug, PartialEq)]
pub struct BuilderInfo {
    pub name: String,
    pub detail: String,
}

const MAX_BUILDERS: usize = 50;

/// `buildx ls --format json`: one builder per line. A builder that cannot be reached still
/// lists, with its error as the detail.
fn builders(text: &str) -> Vec<BuilderInfo> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|row| {
            let name = builder_name(row["Name"].as_str()?).ok()?.to_owned();
            let driver = row["Driver"].as_str().unwrap_or("");
            let status = row["Nodes"]
                .as_array()
                .and_then(|nodes| nodes.first())
                .and_then(|node| node["Status"].as_str())
                .unwrap_or("");
            let detail = match row["Err"].as_str() {
                Some(error) if !error.is_empty() => "unavailable".to_owned(),
                _ => [driver, status]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · "),
            };
            Some(BuilderInfo { name, detail })
        })
        .take(MAX_BUILDERS)
        .collect()
}

fn records(text: &str) -> Result<Vec<Record>, String> {
    text.lines()
        .filter(|s| !s.trim().is_empty())
        .take(MAX_RECORDS)
        .map(|line| {
            let json: Value =
                serde_json::from_str(line).map_err(|e| format!("Invalid Buildx history: {e}"))?;
            let reference = json["ref"].as_str().ok_or("Missing build reference")?;
            let id = reference.rsplit('/').next().unwrap_or_default();
            if id.is_empty()
                || id.starts_with('-')
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err("Invalid build reference".into());
            }
            let name = json["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            let status = json["status"].as_str().unwrap_or("unknown");
            let start = json["created_at"].as_str().and_then(Timestamp::parse);
            let end = json["completed_at"].as_str().and_then(Timestamp::parse);
            let duration = start
                .and_then(|t| {
                    end.map_or_else(SystemTime::now, Timestamp::to_system)
                        .duration_since(t.to_system())
                        .ok()
                })
                .map_or_else(|| "—".into(), |d| format!("{:.1}s", d.as_secs_f64()));
            let cached = json["cached_steps"].as_u64().unwrap_or_default();
            let total = json["total_steps"].as_u64().unwrap_or_default();
            Ok(Record {
                id: id.into(),
                name: name.into(),
                summary: format!("{status} · {duration} · {cached}/{total} cached"),
            })
        })
        .collect()
}

fn cache_summary(text: &str) -> Result<String, String> {
    let summary = text
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("Total:") || line.starts_with("Reclaimable:")
        })
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>();
    if summary.is_empty() {
        return Err("Buildx did not report cache usage.".into());
    }
    Ok(summary.join("   ·   "))
}

pub struct Buildx<R> {
    program: PathBuf,
    host: String,
    builder: String,
    runner: R,
}

pub fn builder_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if !name
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        || name.len() > 128
    {
        return Err("Enter a builder name, for example default.".into());
    }
    Ok(name)
}

fn validate_trace(text: &str) -> Result<(), String> {
    let json: Value = serde_json::from_str(text).map_err(|_| "Invalid trace JSON.")?;
    let traces = json["data"].as_array().ok_or("Missing trace data.")?;
    if traces.is_empty() || traces.iter().any(|trace| !trace["spans"].is_array()) {
        return Err("Expected Buildx trace data with spans.".into());
    }
    Ok(())
}

pub fn read_build_file(path: &Path) -> Result<String, String> {
    if !path.is_absolute() || !path.is_file() {
        return Err("Choose an existing JSON file using its full path.".into());
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take((MAX_OUTPUT + 1) as u64).read_to_string(&mut text))
        .map_err(|e| format!("Cannot read trace. {e}"))?;
    if text.len() > MAX_OUTPUT {
        return Err("Trace exceeds 4 MiB.".into());
    }
    if validate_trace(&text).is_ok() {
        return Ok(text);
    }
    let rows =
        records(&text).map_err(|_| "Expected Buildx history JSON lines or a Jaeger trace.")?;
    if rows.is_empty() || text.lines().filter(|s| !s.trim().is_empty()).count() > MAX_RECORDS {
        return Err("Choose a history file with 1 to 100 records.".into());
    }
    Ok(rows
        .into_iter()
        .map(|r| format!("{} · {} · {}", r.id, r.name, r.summary))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn save_trace(path: &Path, text: &str) -> Result<(), String> {
    validate_trace(text)?;
    let folder = path
        .parent()
        .filter(|p| p.is_absolute())
        .ok_or("Enter a full output path.")?;
    let mut temp = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
    temp.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    temp.persist_noclobber(path)
        .map_err(|e| format!("Cannot save trace. {}", e.error))?;
    Ok(())
}

impl<R: ProcessRunner> Buildx<R> {
    pub fn new(paths: &Paths, pipe: &str, runner: R) -> Self {
        let program = paths.resources_dir.join("cli-plugins/docker-buildx.exe");
        let program = if program.is_file() {
            program
        } else {
            paths.bin_dir().join("docker-buildx.exe")
        };
        Self {
            program,
            host: format!("npipe:////./pipe/{pipe}"),
            builder: "default".into(),
            runner,
        }
    }

    async fn output(&self, args: &[&str], logs: bool) -> Result<String, String> {
        let line = CommandLine {
            program: self.program.clone(),
            host: self.host.clone(),
            args: ["--builder", self.builder.as_str()]
                .iter()
                .chain(args)
                .map(|arg| (*arg).into())
                .collect(),
        };
        self.execute(&line, logs).await
    }

    async fn execute(&self, line: &CommandLine, logs: bool) -> Result<String, String> {
        let mut events = self
            .runner
            .spawn(line)
            .map_err(|e| format!("Cannot start bundled Buildx: {e}"))?;
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let mut truncated = false;
        while let Some(event) = events.next().await {
            match event {
                ProcessEvent::Output(source, bytes) => {
                    let stream = if logs || source == LogSource::Stdout {
                        &mut output
                    } else {
                        &mut errors
                    };
                    let count = bytes.len().min(MAX_OUTPUT - stream.len());
                    stream.extend_from_slice(&bytes[..count]);
                    truncated |= count < bytes.len();
                }
                ProcessEvent::Exited(code) => {
                    if code? != 0 {
                        let message = String::from_utf8_lossy(if errors.is_empty() {
                            &output
                        } else {
                            &errors
                        });
                        return Err(format!(
                            "Buildx failed: {}",
                            message.trim().chars().take(500).collect::<String>(),
                        ));
                    }
                    if truncated && !logs {
                        return Err("Buildx output exceeds 4 MiB.".into());
                    }
                    let mut text = String::from_utf8_lossy(&output).into_owned();
                    if truncated {
                        text.push_str("\n[Log truncated at 4 MiB]");
                    }
                    return Ok(text);
                }
            }
        }
        Err("Buildx stopped without reporting an exit code.".into())
    }

    pub fn select(&mut self, builder: &str) -> Result<(), String> {
        self.builder = builder_name(builder)?.into();
        Ok(())
    }

    pub async fn builders(&self) -> Result<Vec<BuilderInfo>, String> {
        Ok(builders(
            &self.output(&["ls", "--format", "json"], false).await?,
        ))
    }

    pub async fn inspect_builder(&self, bootstrap: bool) -> Result<String, String> {
        if bootstrap {
            self.output(&["inspect", "--bootstrap", "--", &self.builder], false)
                .await
        } else {
            self.output(&["inspect", "--", &self.builder], false).await
        }
    }

    pub async fn export_trace(&self, id: &str, path: PathBuf) -> Result<(), String> {
        // A piped stdout makes Buildx return Jaeger JSON without starting its web UI.
        let text = self.output(&["history", "trace", "--", id], false).await?;
        tokio::task::spawn_blocking(move || save_trace(&path, &text))
            .await
            .map_err(|_| "Could not write trace.")?
    }

    pub async fn history(&self) -> Result<Vec<Record>, String> {
        records(
            &self
                .output(&["history", "ls", "--format", "json", "--no-trunc"], false)
                .await?,
        )
    }

    pub async fn usage(&self) -> Result<String, String> {
        cache_summary(&self.output(&["du"], false).await?)
    }

    pub async fn details(&self, id: &str) -> Result<(String, String), String> {
        let summary = self
            .output(
                &[
                    "history",
                    "inspect",
                    "--format",
                    "{{.Status}} · {{.Duration}} · {{.NumCachedSteps}}/{{.NumTotalSteps}} cached",
                    "--",
                    id,
                ],
                false,
            )
            .await?;
        let log = self
            .output(&["history", "logs", "--progress=plain", "--", id], true)
            .await?;
        Ok((summary.trim().into(), log))
    }

    pub async fn prune(&self) -> Result<(), String> {
        self.output(&["prune", "--force"], false).await.map(drop)
    }
}

pub const TIMEOUT: Duration = Duration::from_secs(90);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::compose::ProcessStream;
    use std::{cell::RefCell, collections::VecDeque, io};

    const HISTORY: &str = r#"{"ref":"default/default/xyz","name":"local","status":"completed","created_at":"2026-12-10T12:00:00Z","completed_at":"2026-12-10T12:00:01.5Z","cached_steps":3,"total_steps":4}"#;

    #[test]
    fn validates_builders_and_only_round_trips_new_trace_files() {
        assert_eq!(builder_name(" worker-1 ").unwrap(), "worker-1");
        for bad in ["", "-other", "../builder", "tcp://host", "a b"] {
            assert!(builder_name(bad).is_err());
        }
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("trace.json");
        assert!(save_trace(&path, "{}").is_err());
        assert!(!path.exists());
        let data = r#"{"data":[{"spans":[]}]}"#;
        save_trace(&path, data).unwrap();
        assert!(save_trace(&path, data).is_err());
        assert_eq!(read_build_file(&path).unwrap(), data);
        std::fs::write(&path, HISTORY).unwrap();
        assert!(read_build_file(&path).unwrap().contains("xyz · local"));
        std::fs::write(&path, "{}").unwrap();
        assert!(read_build_file(&path).is_err());
        std::fs::write(&path, vec![b' '; MAX_OUTPUT + 1]).unwrap();
        assert!(read_build_file(&path).is_err());
    }

    #[test]
    fn lists_builders_with_driver_and_status_and_skips_unsafe_names() {
        let text = [
            r#"{"Current":true,"Driver":"docker","Name":"default","Nodes":[{"Name":"default","Status":"running"}]}"#,
            r#"{"Driver":"docker-container","Name":"wisp-dev","Nodes":[{"Name":"wisp-dev0","Status":"inactive"}]}"#,
            r#"{"Driver":"","Err":"failed to connect","Name":"remote","Nodes":[{"Endpoint":"","Name":""}]}"#,
            r#"{"Name":"--help"}"#,
            "not json",
        ]
        .join("\n");
        assert_eq!(
            builders(&text),
            [
                BuilderInfo {
                    name: "default".into(),
                    detail: "docker · running".into(),
                },
                BuilderInfo {
                    name: "wisp-dev".into(),
                    detail: "docker-container · inactive".into(),
                },
                BuilderInfo {
                    name: "remote".into(),
                    detail: "unavailable".into(),
                },
            ],
        );
    }

    #[test]
    fn reads_json_lines_and_rejects_bad_refs() {
        let rows = records(&format!("{HISTORY}\n{HISTORY}\n")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "xyz");
        assert_eq!(rows[0].summary, "completed · 1.5s · 3/4 cached");
        assert!(records(r#"{"ref":"--help"}"#).is_err());
        assert!(records("").unwrap().is_empty());
        assert_eq!(
            cache_summary("ID  RECLAIMABLE\nx  true\nReclaimable:\t2MB\nTotal:\t 5MB\n").unwrap(),
            "Reclaimable: 2MB   ·   Total: 5MB",
        );
    }

    struct Fake(RefCell<VecDeque<(&'static str, &'static str, i32)>>);

    impl ProcessRunner for Fake {
        fn spawn(&self, line: &CommandLine) -> io::Result<ProcessStream> {
            let (command, output, code) = self.0.borrow_mut().pop_front().unwrap();
            assert_eq!(line.host, "npipe:////./pipe/wisp-test-builds");
            let args = line
                .args
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(args.starts_with(&format!("--builder default {command}")));
            if command.starts_with("history inspect") || command.starts_with("history logs") {
                assert!(args.ends_with("-- xyz"));
            }
            let source = if command == "history logs" {
                LogSource::Stderr
            } else {
                LogSource::Stdout
            };
            Ok(Box::pin(futures_util::stream::iter([
                ProcessEvent::Output(source, output.as_bytes().to_vec()),
                ProcessEvent::Exited(Ok(code)),
            ])))
        }
    }

    #[tokio::test]
    async fn reads_terminal_build_log_and_reports_failed_prune() {
        let runner = Fake(RefCell::new(VecDeque::from([
            ("history ls", HISTORY, 0),
            ("history inspect", "completed", 0),
            ("history logs", "RUN echo hello", 0),
            ("du", "Total: 5MB", 0),
            ("prune --force", "busy", 1),
        ])));
        let bx = Buildx {
            program: "docker-buildx.exe".into(),
            host: "npipe:////./pipe/wisp-test-builds".into(),
            builder: "default".into(),
            runner,
        };
        let row = bx.history().await.unwrap().pop().unwrap();
        assert_eq!(bx.details(&row.id).await.unwrap().1, "RUN echo hello");
        assert_eq!(bx.usage().await.unwrap(), "Total: 5MB");
        assert!(bx.prune().await.is_err());
    }

    /// GH-229 against a real engine: `WISP_TEST_ENGINE_PIPE` names a disposable test engine with
    /// `busybox:1.37`, `BUILDX_CONFIG` a temporary folder and `WISP_TEST_DIST` the CLI bundle.
    #[tokio::test]
    #[ignore = "requires a disposable Wisp engine"]
    async fn live_builders_history_and_trace_against_a_disposable_engine() {
        let pipe = std::env::var("WISP_TEST_ENGINE_PIPE").unwrap();
        assert!(pipe.starts_with("wisp-test-"));
        let config = PathBuf::from(std::env::var_os("BUILDX_CONFIG").unwrap());
        assert!(config.starts_with(std::env::temp_dir()));
        let dist = PathBuf::from(std::env::var_os("WISP_TEST_DIST").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::under(temp.path().join("home"), dist);
        let buildx = Buildx::new(&paths, &pipe, crate::services::compose::TokioRunner);

        let listed = buildx.builders().await.unwrap();
        assert!(
            listed
                .iter()
                .any(|b| b.name == "default" && b.detail.starts_with("docker")),
            "{listed:?}",
        );

        let context = temp.path().join("context");
        std::fs::create_dir(&context).unwrap();
        std::fs::write(
            context.join("Dockerfile"),
            "FROM busybox:1.37\nRUN echo wisp-live-step\n",
        )
        .unwrap();
        let built = std::process::Command::new(&buildx.program)
            .args([
                "--builder",
                "default",
                "build",
                "--progress=plain",
                "--no-cache",
            ])
            .args(["-t", "wisp-test-live-build:1"])
            .arg(&context)
            .env("DOCKER_HOST", &buildx.host)
            .env_remove("DOCKER_CONTEXT")
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr),
        );

        let history = buildx.history().await.unwrap();
        let record = history.first().expect("a build record");
        let (summary, log) = buildx.details(&record.id).await.unwrap();
        assert!(!summary.is_empty());
        assert!(log.contains("wisp-live-step"), "{log}");
        let trace = temp.path().join("trace.json");
        buildx
            .export_trace(&record.id, trace.clone())
            .await
            .unwrap();
        validate_trace(&std::fs::read_to_string(&trace).unwrap()).unwrap();
        assert!(read_build_file(&trace).is_ok());
    }
}

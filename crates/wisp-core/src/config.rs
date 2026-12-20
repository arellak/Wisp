use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use wisp_agent_proto::daemon::{self, DaemonConfigError, DaemonSettings};

pub use crate::resources::{ReclaimMode, ResourcesConfig, SizeLimit};
use crate::{
    error::{ErrorCode, HasErrorCode},
    resources::ResourcesError,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub engine: EngineConfig,
    pub resources: ResourcesConfig,
    pub docker: DockerConfig,
    pub mounts: MountsConfig,
    pub ui: UiConfig,
    pub updates: UpdatesConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub start_at_login: bool,
    pub notifications: bool,
    pub telemetry: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            start_at_login: false,
            notifications: true,
            telemetry: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    pub lazy_start: bool,
    pub start_at_login: bool,
    #[serde(with = "duration")]
    pub idle_timeout: Duration,
    #[serde(with = "duration")]
    pub start_timeout: Duration,
    pub keep_running_with_restart_policies: bool,
    pub transport: EngineTransport,
}

/// The data path for the Docker API between wispd and the engine VM (ADR-011).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EngineTransport {
    /// Hyper-V sockets when the VM can be found, otherwise the stdio mux.
    #[default]
    Auto,
    Hvsocket,
    Stdio,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            lazy_start: true,
            start_at_login: false,
            idle_timeout: Duration::from_secs(5 * 60),
            start_timeout: Duration::from_secs(60),
            keep_running_with_restart_policies: true,
            transport: EngineTransport::Auto,
        }
    }
}

impl EngineConfig {
    pub fn idle_shutdown_enabled(&self) -> bool {
        !self.idle_timeout.is_zero()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerConfig {
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub domains: std::collections::BTreeMap<String, DomainPorts>,
    pub bind_mount_warn_mib: u32,
    pub manage_context: bool,
    pub serve_default_pipe: bool,
    pub inject_host_docker_internal: bool,
    /// Relay published UDP ports to Windows loopback, which WSL's NAT mode does not (GH-275).
    pub forward_udp: bool,
    pub daemon: DaemonSettings,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            domains: Default::default(),
            bind_mount_warn_mib: 512,
            manage_context: true,
            serve_default_pipe: false,
            inject_host_docker_internal: true,
            forward_udp: true,
            daemon: DaemonSettings::default(),
        }
    }
}

/// Guest TCP ports for a container or Compose service. TLS terminates in the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainPorts {
    pub http: Option<std::num::NonZeroU16>,
    pub https: Option<std::num::NonZeroU16>,
}

pub fn domain_address(name: &str) -> std::net::Ipv4Addr {
    // Keep an alias stable when other projects are added or removed.
    let hash = name.bytes().fold(0x811c9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x01000193)
    });
    let [a, b, _, _] = hash.to_le_bytes();
    std::net::Ipv4Addr::new(127, 73, a, b)
}

fn validate_domains(config: &DockerConfig) -> Result<(), ConfigError> {
    if config.domains.len() > 32 {
        return Err(ConfigError::Invalid(
            "at most 32 container domains are allowed".into(),
        ));
    }
    let mut addresses = std::collections::HashSet::new();
    for (name, ports) in &config.domains {
        if name.split('.').count() > 2
            || !name.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            })
        {
            return Err(ConfigError::Invalid(
                "use a lowercase container or service.project name in docker.domains".into(),
            ));
        }
        if ports.http.is_none() && ports.https.is_none() {
            return Err(ConfigError::Invalid(format!(
                "specify http or https for {name}",
            )));
        }
        if !addresses.insert(domain_address(name)) {
            return Err(ConfigError::Invalid(format!(
                "loopback address collision for {name}, rename one service",
            )));
        }
    }
    Ok(())
}

/// Whether wispd turns changes that Windows makes under bind sources into inotify events in the
/// engine (GH-74).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileEvents {
    /// Bridge events for running containers with bind mounts from Windows drives.
    #[default]
    Auto,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MountsConfig {
    pub file_events: FileEvents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: Theme,
    pub tray: bool,
    pub notify_idle_stop: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowGeometry>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            tray: true,
            notify_idle_stop: false,
            window: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    pub check: bool,
    pub channel: UpdateChannel,
    #[serde(with = "duration")]
    pub interval: Duration,
}

pub const MIN_UPDATE_INTERVAL: Duration = Duration::from_secs(60 * 60);

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: true,
            channel: UpdateChannel::Stable,
            interval: Duration::from_secs(24 * 60 * 60),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read or write config file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("config file {path} is not valid TOML: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("invalid config value: {0}")]
    Invalid(String),
    #[error("invalid docker.daemon setting: {0}")]
    Daemon(#[from] DaemonConfigError),
    #[error("invalid config value: {0}")]
    Resources(#[from] ResourcesError),
}

impl HasErrorCode for ConfigError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Io { .. } => ErrorCode::Io,
            Self::Parse { .. } => ErrorCode::ConfigParse,
            Self::Invalid(_) | Self::Daemon(_) | Self::Resources(_) => ErrorCode::ConfigInvalid,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub config: Config,
    pub unknown_keys: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Loaded, ConfigError> {
        let mut loaded = match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Loaded {
                config: Self::default(),
                unknown_keys: Vec::new(),
            }),
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }?;
        crate::policy::current().apply(&mut loaded.config);
        Ok(loaded)
    }

    pub fn parse(text: &str, path: &Path) -> Result<Loaded, ConfigError> {
        let mut unknown_keys = Vec::new();
        let table: toml::Table = text
            .parse()
            .map_err(|e: toml::de::Error| ConfigError::Parse {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;
        let config: Self = serde_ignored::deserialize(toml::Value::Table(table), |p| {
            unknown_keys.push(p.to_string())
        })
        .map_err(|e| ConfigError::Invalid(e.to_string()))?;
        for key in &unknown_keys {
            tracing::warn!(key, file = %path.display(), "ignoring unknown config key");
        }
        config.validate()?;
        Ok(Loaded {
            config,
            unknown_keys,
        })
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_domains(&self.docker)?;
        self.resources.validate()?;
        if self.engine.start_timeout < Duration::from_secs(5) {
            return Err(ConfigError::Invalid(
                "engine.start_timeout must be at least 5s".to_owned(),
            ));
        }
        if self.updates.interval < MIN_UPDATE_INTERVAL {
            return Err(ConfigError::Invalid(
                "updates.interval must be at least 1h".to_owned(),
            ));
        }
        self.docker.daemon.validate()?;
        Ok(())
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError::Invalid(e.to_string()))
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        crate::policy::current().check(self)?;
        self.validate()?;
        // GH-309: check the effective runtime on write. Loading an old file
        // must still let the CLI replace an alias missing from this build.
        daemon::merge(&self.docker.daemon)?;
        let text = self.to_toml()?;
        write_atomic(path, text.as_bytes()).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let tmp = dir.join(format!(".{file_name}.tmp"));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub struct ConfigWatcher {
    _watcher: notify::RecommendedWatcher,
}

const WATCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);

impl ConfigWatcher {
    pub fn spawn(
        path: &Path,
        on_change: impl Fn(Result<Loaded, ConfigError>) + Send + 'static,
    ) -> notify::Result<Self> {
        use notify::{RecursiveMode, Watcher};

        let file = path.to_path_buf();
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        fs::create_dir_all(&dir).map_err(notify::Error::io)?;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let watched = file.clone();
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(event) = res else { return };
                let kind = event.kind;
                let relevant = event.paths.iter().any(|p| p == &watched)
                    && (kind.is_modify() || kind.is_create() || kind.is_remove());
                if relevant {
                    let _ = tx.send(());
                }
            })?;
        watcher.watch(&dir, RecursiveMode::NonRecursive)?;
        std::thread::Builder::new()
            .name("wisp-config-watch".to_owned())
            .spawn(move || {
                while rx.recv().is_ok() {
                    loop {
                        match rx.recv_timeout(WATCH_DEBOUNCE) {
                            Ok(()) => continue,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    on_change(Config::load(&file));
                }
            })
            .map_err(notify::Error::io)?;
        Ok(Self { _watcher: watcher })
    }
}

mod duration {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&crate::duration::format(*d))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Secs(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Secs(s) => Ok(Duration::from_secs(s)),
            Raw::Text(t) => crate::duration::parse(&t).map_err(serde::de::Error::custom),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p() -> PathBuf {
        PathBuf::from("config.toml")
    }

    #[test]
    fn defaults_round_trip() {
        let cfg = Config::default();
        let text = cfg.to_toml().unwrap();
        let loaded = Config::parse(&text, &p()).unwrap();
        assert_eq!(loaded.config, cfg);
        assert!(loaded.unknown_keys.is_empty());
    }

    #[test]
    fn telemetry_defaults_on_and_an_opt_out_survives_saving() {
        let legacy = Config::parse("[general]\nnotifications = false\n", &p()).unwrap();
        assert!(legacy.config.general.telemetry);
        let mut config = Config::parse("[general]\ntelemetry = false\n", &p())
            .unwrap()
            .config;
        config.general.notifications = false;
        let saved = Config::parse(&config.to_toml().unwrap(), &p()).unwrap();
        assert!(saved.unknown_keys.is_empty());
        assert!(!saved.config.general.telemetry);
    }

    #[test]
    fn tray_is_on_and_idle_stop_notices_off_by_default() {
        let ui = Config::default().ui;
        assert!(ui.tray);
        assert!(!ui.notify_idle_stop);
        let loaded = Config::parse("[ui]\ntray = false\nnotify_idle_stop = true\n", &p()).unwrap();
        assert!(!loaded.config.ui.tray);
        assert!(loaded.config.ui.notify_idle_stop);
        assert!(loaded.unknown_keys.is_empty());
    }

    #[test]
    fn file_events_are_bridged_unless_turned_off() {
        assert_eq!(Config::default().mounts.file_events, FileEvents::Auto);
        let loaded = Config::parse("[mounts]\nfile_events = \"off\"\n", &p()).unwrap();
        assert_eq!(loaded.config.mounts.file_events, FileEvents::Off);
        assert!(loaded.unknown_keys.is_empty());
        assert!(Config::parse("[mounts]\nfile_events = \"poll\"\n", &p()).is_err());
    }

    #[test]
    fn partial_file_merges_with_defaults() {
        let loaded = Config::parse(
            "[engine]\nidle_timeout = \"10m\"\n[resources]\nmemory_max = \"4GiB\"\n",
            &p(),
        )
        .unwrap();
        assert_eq!(loaded.config.engine.idle_timeout, Duration::from_secs(600));
        assert!(loaded.config.engine.lazy_start);
        assert_eq!(loaded.config.engine.transport, EngineTransport::Auto);
        assert_eq!(
            loaded.config.resources.memory_max,
            Some(SizeLimit::Bytes(crate::ByteSize::gib(4))),
        );
        assert_eq!(loaded.config.docker, DockerConfig::default());
    }

    #[test]
    fn update_checks_are_daily_and_at_most_hourly() {
        let updates = Config::default().updates;
        assert!(updates.check);
        assert_eq!(updates.interval, Duration::from_secs(24 * 60 * 60));
        let loaded = Config::parse("[updates]\ncheck = false\ninterval = \"6h\"\n", &p()).unwrap();
        assert!(!loaded.config.updates.check);
        assert_eq!(
            loaded.config.updates.interval,
            Duration::from_secs(6 * 60 * 60),
        );
        let err = Config::parse("[updates]\ninterval = \"10m\"\n", &p()).unwrap_err();
        assert!(err.to_string().contains("updates.interval"), "{err}");
    }

    #[test]
    fn unknown_keys_warn_but_load() {
        let loaded = Config::parse(
            "colour = \"red\"\n[engine]\nlazy_start = false\nturbo = true\n",
            &p(),
        )
        .unwrap();
        assert!(!loaded.config.engine.lazy_start);
        assert_eq!(loaded.unknown_keys, vec!["colour", "engine.turbo"]);
    }

    #[test]
    fn config_from_a_newer_version_deserializes() {
        let config: Config = serde_json::from_str(
            r#"{"gpu":{"enabled":true},"engine":{"lazy_start":false,"turbo":true}}"#,
        )
        .unwrap();
        assert!(!config.engine.lazy_start);
        assert_eq!(config.general, GeneralConfig::default());
    }

    #[test]
    fn daemon_table_is_free_form() {
        let loaded = Config::parse(
            "[docker.daemon]\nregistry-mirrors = [\"https://mirror.example\"]\nmtu = 1400\n[docker.daemon.features]\nbuildkit = true\n",
            &p(),
        )
        .unwrap();
        assert!(loaded.unknown_keys.is_empty());
        let daemon = &loaded.config.docker.daemon;
        assert_eq!(
            daemon.registry_mirrors.as_deref(),
            Some(&["https://mirror.example".to_owned()][..]),
        );
        assert!(daemon.features.as_ref().unwrap()["buildkit"]);
        assert_eq!(daemon.extra["mtu"], 1400);
        let text = loaded.config.to_toml().unwrap();
        assert_eq!(Config::parse(&text, &p()).unwrap().config, loaded.config);
    }

    #[test]
    fn stale_default_runtime_is_repairable_but_cannot_replace_valid_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let stale = "[docker.daemon]\ndefault-runtime = \"missing-alias\"\ndebug = true\n";
        fs::write(&path, stale).unwrap();
        let mut config = Config::load(&path).unwrap().config;
        let bad = config.clone();
        config
            .docker
            .daemon
            .extra
            .insert("default-runtime".into(), serde_json::json!("runc"));
        config.save(&path).unwrap();
        let good = fs::read(&path).unwrap();
        let error = bad.save(&path).unwrap_err();
        assert_eq!(error.code(), ErrorCode::ConfigInvalid);
        assert!(error.to_string().contains("missing-alias"));
        assert_eq!(fs::read(&path).unwrap(), good);
        assert_eq!(Config::load(&path).unwrap().config, config);
    }

    #[test]
    fn daemon_settings_are_validated() {
        let owned = Config::parse("[docker.daemon]\nhosts = [\"tcp://0.0.0.0:2375\"]\n", &p());
        let Err(error) = owned else {
            panic!("hosts was accepted");
        };
        assert!(matches!(
            error,
            ConfigError::Daemon(DaemonConfigError::Owned(_)),
        ));
        assert_eq!(error.code(), ErrorCode::ConfigInvalid);
        assert!(error.to_string().contains("`hosts`"), "{error}");

        let wrong_type = Config::parse("[docker.daemon.log-opts]\nmax-file = 3\n", &p());
        let Err(error) = wrong_type else {
            panic!("a number in log-opts was accepted");
        };
        assert_eq!(error.code(), ErrorCode::ConfigInvalid);
        assert!(error.to_string().contains("`log-opts`"), "{error}");

        let mut config = Config::default();
        config
            .docker
            .daemon
            .extra
            .insert("data-root".to_owned(), serde_json::json!("/mnt/c/docker"));
        assert!(matches!(
            config.validate(),
            Err(ConfigError::Daemon(DaemonConfigError::Owned(_))),
        ));
    }

    #[test]
    fn zero_idle_timeout_disables_shutdown() {
        let loaded = Config::parse("[engine]\nidle_timeout = \"0\"\n", &p()).unwrap();
        assert!(!loaded.config.engine.idle_shutdown_enabled());
        let text = loaded.config.to_toml().unwrap();
        assert!(text.contains("idle_timeout = \"0s\""));
    }

    #[test]
    fn invalid_values_rejected() {
        assert!(matches!(
            Config::parse(
                "[resources]\nmemory_max = \"1GiB\"\nmemory_high = \"2GiB\"\nswap_max = \"1GiB\"\n",
                &p()
            ),
            Err(ConfigError::Resources(
                ResourcesError::MemoryHighAboveMax { .. }
            )),
        ));
        assert!(matches!(
            Config::parse("[resources]\nmemory_max = \"100MiB\"\n", &p()),
            Err(ConfigError::Resources(
                ResourcesError::MemoryMaxBelowFloor { .. }
            )),
        ));
        let unlimited = Config::parse("[resources]\nmemory_max = \"unlimited\"\n", &p()).unwrap();
        assert_eq!(
            unlimited.config.resources.memory_max,
            Some(SizeLimit::Unlimited),
        );
        assert!(
            unlimited
                .config
                .to_toml()
                .unwrap()
                .contains("memory_max = \"unlimited\""),
        );
        assert!(matches!(
            Config::parse("[engine\n", &p()),
            Err(ConfigError::Parse { .. }),
        ));
        for value_error in [
            "[engine]\nidle_timeout = -5\n",
            "[ui]\ntheme = \"blue\"\n",
            "[engine]\ntransport = \"tcp\"\n",
            "[resources]\nmemory_max = \"4XB\"\n",
        ] {
            assert!(
                matches!(
                    Config::parse(value_error, &p()),
                    Err(ConfigError::Invalid(_)),
                ),
                "{value_error}",
            );
        }
    }

    #[test]
    fn watcher_debounces_bursts() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let _w = ConfigWatcher::spawn(&path, move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        for _ in 0..20 {
            fs::write(&path, "[engine]\nlazy_start = false\n").unwrap();
        }
        std::thread::sleep(Duration::from_millis(1500));
        let n = count.load(Ordering::SeqCst);
        assert!((1..=3).contains(&n), "reloaded {n} times");
    }

    #[test]
    fn missing_file_gives_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let loaded = Config::load(&tmp.path().join("nope.toml")).unwrap();
        assert_eq!(loaded.config, Config::default());
    }

    #[test]
    fn save_then_load() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cfg").join("config.toml");
        let mut cfg = Config::default();
        cfg.resources.cpus = Some(2.0);
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().config, cfg);
    }

    #[test]
    fn failed_atomic_write_keeps_old_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, "[engine]\nlazy_start = false\n").unwrap();
        fs::create_dir(tmp.path().join(".config.toml.tmp")).unwrap();
        assert!(Config::default().save(&path).is_err());
        let still = Config::load(&path).unwrap();
        assert!(!still.config.engine.lazy_start);
    }

    #[test]
    fn watcher_reports_changes() {
        use std::sync::mpsc;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let (tx, rx) = mpsc::channel();
        let _w = ConfigWatcher::spawn(&path, move |res| {
            let _ = tx.send(res.map(|l| l.config.engine.lazy_start));
        })
        .unwrap();
        fs::write(&path, "[engine]\nlazy_start = false\n").unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(!got);
    }
}

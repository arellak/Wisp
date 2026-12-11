use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    error::{ErrorCode, HasErrorCode},
    size::ByteSize,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    pub engine: EngineConfig,
    pub resources: ResourcesConfig,
    pub docker: DockerConfig,
    pub ui: UiConfig,
    pub updates: UpdatesConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub start_at_login: bool,
    pub notifications: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            start_at_login: true,
            notifications: true,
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
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            lazy_start: true,
            start_at_login: false,
            idle_timeout: Duration::from_secs(5 * 60),
            start_timeout: Duration::from_secs(60),
            keep_running_with_restart_policies: true,
        }
    }
}

impl EngineConfig {
    pub fn idle_shutdown_enabled(&self) -> bool {
        !self.idle_timeout.is_zero()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReclaimMode {
    Off,
    #[default]
    Gentle,
    Aggressive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ResourcesConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_high: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_max: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f32>,
    pub reclaim: ReclaimMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerConfig {
    pub manage_context: bool,
    pub serve_default_pipe: bool,
    pub inject_host_docker_internal: bool,
    pub daemon: serde_json::Map<String, serde_json::Value>,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            manage_context: true,
            serve_default_pipe: false,
            inject_host_docker_internal: true,
            daemon: serde_json::Map::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UiConfig {
    pub theme: Theme,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowGeometry>,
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
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: true,
            channel: UpdateChannel::Stable,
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
}

impl HasErrorCode for ConfigError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::Io { .. } => ErrorCode::Io,
            Self::Parse { .. } => ErrorCode::ConfigParse,
            Self::Invalid(_) => ErrorCode::ConfigInvalid,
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
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text, path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Loaded {
                config: Self::default(),
                unknown_keys: Vec::new(),
            }),
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    pub fn parse(text: &str, path: &Path) -> Result<Loaded, ConfigError> {
        let mut unknown_keys = Vec::new();
        let table: toml::Table = text
            .parse()
            .map_err(|e: toml::de::Error| ConfigError::Parse {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;
        let lenient: Lenient = serde_ignored::deserialize(toml::Value::Table(table), |p| {
            unknown_keys.push(p.to_string())
        })
        .map_err(|e| ConfigError::Invalid(e.to_string()))?;
        for key in &unknown_keys {
            tracing::warn!(key, file = %path.display(), "ignoring unknown config key");
        }
        let config = lenient.into_config();
        config.validate()?;
        Ok(Loaded {
            config,
            unknown_keys,
        })
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let r = &self.resources;
        if let (Some(high), Some(max)) = (r.memory_high, r.memory_max)
            && high > max
        {
            return Err(ConfigError::Invalid(format!(
                "resources.memory_high ({high}) must not exceed resources.memory_max ({max})"
            )));
        }
        if let Some(max) = r.memory_max
            && max < ByteSize::mib(256)
        {
            return Err(ConfigError::Invalid(format!(
                "resources.memory_max ({max}) must be at least 256MiB"
            )));
        }
        if let Some(cpus) = r.cpus
            && !(cpus > 0.0 && cpus.is_finite())
        {
            return Err(ConfigError::Invalid(format!(
                "resources.cpus ({cpus}) must be a positive number"
            )));
        }
        if self.engine.start_timeout < Duration::from_secs(5) {
            return Err(ConfigError::Invalid(
                "engine.start_timeout must be at least 5s".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError::Invalid(e.to_string()))
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let text = self.to_toml()?;
        write_atomic(path, text.as_bytes()).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Lenient {
    general: GeneralConfig,
    engine: EngineConfig,
    resources: ResourcesConfig,
    docker: DockerConfig,
    ui: UiConfig,
    updates: UpdatesConfig,
}

impl Lenient {
    fn into_config(self) -> Config {
        Config {
            general: self.general,
            engine: self.engine,
            resources: self.resources,
            docker: self.docker,
            ui: self.ui,
            updates: self.updates,
        }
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
    fn partial_file_merges_with_defaults() {
        let loaded = Config::parse(
            "[engine]\nidle_timeout = \"10m\"\n[resources]\nmemory_max = \"4GiB\"\n",
            &p(),
        )
        .unwrap();
        assert_eq!(loaded.config.engine.idle_timeout, Duration::from_secs(600));
        assert!(loaded.config.engine.lazy_start);
        assert_eq!(loaded.config.resources.memory_max, Some(ByteSize::gib(4)));
        assert_eq!(loaded.config.docker, DockerConfig::default());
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
    fn daemon_table_is_free_form() {
        let loaded = Config::parse(
            "[docker.daemon]\nregistry-mirrors = [\"https://mirror.example\"]\n[docker.daemon.features]\nbuildkit = true\n",
            &p(),
        )
        .unwrap();
        assert!(loaded.unknown_keys.is_empty());
        assert_eq!(
            loaded.config.docker.daemon["registry-mirrors"][0],
            "https://mirror.example"
        );
        assert_eq!(loaded.config.docker.daemon["features"]["buildkit"], true);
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
                "[resources]\nmemory_max = \"1GiB\"\nmemory_high = \"2GiB\"\n",
                &p()
            ),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            Config::parse("[resources]\nmemory_max = \"100MiB\"\n", &p()),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            Config::parse("[engine\n", &p()),
            Err(ConfigError::Parse { .. }),
        ));
        for value_error in [
            "[engine]\nidle_timeout = -5\n",
            "[ui]\ntheme = \"blue\"\n",
            "[resources]\nmemory_max = \"4XB\"\n",
        ] {
            assert!(
                matches!(
                    Config::parse(value_error, &p()),
                    Err(ConfigError::Invalid(_))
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

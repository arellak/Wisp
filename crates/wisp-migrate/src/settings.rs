//! Docker Desktop's `daemon.json` and `settings.json`/`settings-store.json` mapped onto Wisp's
//! config.toml (GH-55, section 7). Only an allowlist of daemon keys moves; owned keys and
//! settings Wisp has no counterpart for are reported with the reason. Credentials in URLs,
//! such as a proxy's `user:password@`, never reach the plan's output.

use std::fmt;

use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use wisp_agent_proto::daemon::{self, ApplyMode, DaemonSettings, OwnedKey};
use wisp_core::{
    ByteSize, Config,
    config::{ConfigError, SizeLimit},
    resources::{CPUS_FLOOR, MEMORY_MAX_FLOOR},
};

const UTF8_BOM: char = '\u{feff}';

/// Keys copied as they are, after Wisp's own validation.
const COPIED: [&str; 26] = [
    "registry-mirrors",
    "insecure-registries",
    "allow-nondistributable-artifacts",
    "builder",
    "features",
    "dns",
    "dns-search",
    "dns-opts",
    "default-address-pools",
    "bip",
    "fixed-cidr",
    "fixed-cidr-v6",
    "ipv6",
    "mtu",
    "log-driver",
    "log-opts",
    "log-level",
    "default-ulimits",
    "default-shm-size",
    "max-concurrent-downloads",
    "max-concurrent-uploads",
    "max-download-attempts",
    "shutdown-timeout",
    "live-restore",
    "proxies",
    "labels",
];
/// Booleans whose `false` is dockerd's default and carries nothing.
const COPIED_IF_TRUE: [&str; 2] = ["experimental", "debug"];
/// List keys merged with Wisp's existing value instead of losing to it.
const UNION: [&str; 5] = [
    "registry-mirrors",
    "insecure-registries",
    "dns",
    "dns-search",
    "dns-opts",
];
const CONTAINERD_SNAPSHOTTER: &str = "containerd-snapshotter";
const CGROUP_DRIVER_OPT: &str = "native.cgroupdriver";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingSource {
    DaemonJson,
    DesktopSettings,
}

impl fmt::Display for SettingSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DaemonJson => "daemon.json",
            Self::DesktopSettings => "Docker Desktop settings",
        })
    }
}

/// A key of Wisp's config.toml that the migration sets or suggests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigKey {
    Daemon(String),
    MemoryMax,
    SwapMax,
    Cpus,
    StartAtLogin,
}

impl fmt::Display for ConfigKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Daemon(key) => write!(f, "docker.daemon.{key}"),
            Self::MemoryMax => f.write_str("resources.memory_max"),
            Self::SwapMax => f.write_str("resources.swap_max"),
            Self::Cpus => f.write_str("resources.cpus"),
            Self::StartAtLogin => f.write_str("general.start_at_login"),
        }
    }
}

impl Serialize for ConfigKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SettingOutcome {
    /// Moves into config.toml at `target`.
    Mapped {
        target: ConfigKey,
    },
    /// Worth setting by hand; not applied.
    Suggested {
        target: ConfigKey,
        value: String,
        reason: String,
    },
    Unmapped {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingEntry {
    pub source: SettingSource,
    pub key: String,
    #[serde(flatten)]
    pub outcome: SettingOutcome,
}

/// Docker Desktop's resources. They only applied on the Hyper-V backend; on WSL 2 Docker
/// Desktop ignored them, so they are offered instead of applied.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct ResourceSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_max: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swap_max: Option<ByteSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f32>,
    pub apply: bool,
}

#[derive(Clone, PartialEq, Default, Serialize)]
pub struct SettingsPlan {
    /// `daemon.json` keys for `[docker.daemon]`, validated together.
    #[serde(serialize_with = "serialize_redacted")]
    pub daemon: DaemonSettings,
    pub resources: ResourceSettings,
    pub entries: Vec<SettingEntry>,
}

impl fmt::Debug for SettingsPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsPlan")
            .field("daemon", &redacted(&self.daemon))
            .field("resources", &self.resources)
            .field("entries", &self.entries)
            .finish()
    }
}

/// The daemon settings with the credentials of every URL in them replaced by `***`.
pub fn redacted(daemon: &DaemonSettings) -> Value {
    redact_value(Value::Object(Map::from(daemon.clone())))
}

fn serialize_redacted<S: Serializer>(
    daemon: &DaemonSettings,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    redacted(daemon).serialize(serializer)
}

fn redact_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_credentials(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(redact_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, redact_value(value)))
                .collect(),
        ),
        other => other,
    }
}

/// Replaces the user info before every `@` in `text`: `http://me:secret@proxy` becomes
/// `http://me:***@proxy`, and a token without a user name becomes `***`.
pub fn redact_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let before = &rest[..at];
        let token_start = before
            .rfind(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | '(' | '[' | '<'))
            .map_or(0, |i| i + 1);
        let token = &before[token_start..];
        let userinfo_start = token.find("://").map_or(0, |i| i + 3);
        let userinfo = &token[userinfo_start..];
        out.push_str(&before[..token_start + userinfo_start]);
        if userinfo.is_empty() || userinfo.contains('/') {
            out.push_str(userinfo);
        } else if let Some((user, _)) = userinfo.split_once(':') {
            out.push_str(user);
            out.push_str(":***");
        } else {
            out.push_str("***");
        }
        out.push('@');
        rest = &rest[at + 1..];
    }
    out.push_str(rest);
    out
}

/// Parses a JSON object file, with or without the UTF-8 BOM Docker Desktop writes.
pub fn parse_object(text: &str) -> Result<Map<String, Value>, serde_json::Error> {
    serde_json::from_str(text.trim_start_matches(UTF8_BOM))
}

impl SettingsPlan {
    pub fn compute(
        desktop: Option<&Map<String, Value>>,
        daemon_json: Option<&Map<String, Value>>,
    ) -> Self {
        let mut plan = Self::default();
        if let Some(daemon_json) = daemon_json {
            for (key, value) in daemon_json {
                plan.map_daemon_key(key, value);
            }
        }
        if let Some(desktop) = desktop {
            plan.map_desktop(&Desktop(desktop));
        }
        plan
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Adds one key if the daemon settings stay valid with it; the error otherwise.
    fn add_daemon_key(&mut self, key: &str, value: Value) -> Result<(), String> {
        let mut candidate = Map::from(self.daemon.clone());
        candidate.insert(key.to_owned(), value);
        let settings = DaemonSettings::try_from(candidate)
            .and_then(|settings| settings.validated())
            .map_err(|error| redact_credentials(&error.to_string()))?;
        self.daemon = settings;
        Ok(())
    }

    fn entry(&mut self, source: SettingSource, key: &str, outcome: SettingOutcome) {
        self.entries.push(SettingEntry {
            source,
            key: key.to_owned(),
            outcome,
        });
    }

    fn unmapped(&mut self, source: SettingSource, key: &str, reason: impl Into<String>) {
        self.entry(
            source,
            key,
            SettingOutcome::Unmapped {
                reason: reason.into(),
            },
        );
    }

    fn map_daemon_key(&mut self, key: &str, value: &Value) {
        let source = SettingSource::DaemonJson;
        if let Some(reason) = dropped_reason(key) {
            self.unmapped(source, key, reason);
            return;
        }
        let value = match key {
            "features" => {
                let Some(features) = value.as_object() else {
                    self.unmapped(source, key, "is not an object");
                    return;
                };
                if features.contains_key(CONTAINERD_SNAPSHOTTER) {
                    self.unmapped(
                        source,
                        "features.containerd-snapshotter",
                        OwnedKey::ContainerdSnapshotter.reason(),
                    );
                }
                let rest: Map<String, Value> = features
                    .iter()
                    .filter(|(name, _)| *name != CONTAINERD_SNAPSHOTTER)
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                if rest.is_empty() {
                    return;
                }
                Value::Object(rest)
            }
            "exec-opts" => {
                let Some(opts) = value.as_array() else {
                    self.unmapped(source, key, "is not a list");
                    return;
                };
                let (owned, rest): (Vec<&Value>, Vec<&Value>) = opts.iter().partition(|opt| {
                    opt.as_str().is_some_and(|opt| {
                        opt.trim_start()
                            .to_ascii_lowercase()
                            .starts_with(CGROUP_DRIVER_OPT)
                    })
                });
                if !owned.is_empty() {
                    self.unmapped(
                        source,
                        "exec-opts: native.cgroupdriver",
                        OwnedKey::CgroupDriver.reason(),
                    );
                }
                if rest.is_empty() {
                    return;
                }
                Value::Array(rest.into_iter().cloned().collect())
            }
            _ if COPIED_IF_TRUE.contains(&key) => {
                if value != &Value::Bool(true) {
                    self.unmapped(source, key, "false is already the default");
                    return;
                }
                value.clone()
            }
            _ if COPIED.contains(&key) => value.clone(),
            _ => {
                self.unmapped(
                    source,
                    key,
                    format!(
                        "not on Wisp's list of settings to move; set it with `wisp config set \
                         docker.daemon.{key} <value>` if you need it",
                    ),
                );
                return;
            }
        };
        if let Err(reason) = self.add_daemon_key(key, value) {
            self.unmapped(source, key, reason);
            return;
        }
        self.entry(
            source,
            key,
            SettingOutcome::Mapped {
                target: ConfigKey::Daemon(key.to_owned()),
            },
        );
    }

    fn map_desktop(&mut self, desktop: &Desktop<'_>) {
        let source = SettingSource::DesktopSettings;
        if desktop.string("proxyHttpMode") == Some("manual") {
            let proxies: Map<String, Value> = [
                ("http-proxy", "overrideProxyHttp"),
                ("https-proxy", "overrideProxyHttps"),
                ("no-proxy", "overrideProxyExclude"),
            ]
            .into_iter()
            .filter_map(|(target, key)| {
                let value = desktop.string(key)?.trim();
                (!value.is_empty()).then(|| (target.to_owned(), Value::String(value.to_owned())))
            })
            .collect();
            if proxies.is_empty() {
                self.unmapped(
                    source,
                    "proxyHttpMode",
                    "manual mode without proxy addresses",
                );
            } else if Map::from(self.daemon.clone()).contains_key("proxies") {
                self.unmapped(source, "proxyHttpMode", "daemon.json already sets proxies");
            } else if let Err(reason) = self.add_daemon_key("proxies", Value::Object(proxies)) {
                self.unmapped(source, "proxyHttpMode", reason);
            } else {
                self.entry(
                    source,
                    "proxyHttpMode",
                    SettingOutcome::Mapped {
                        target: ConfigKey::Daemon("proxies".to_owned()),
                    },
                );
            }
        }
        self.map_resources(desktop);
        if let Some(size) = desktop.u64("diskSizeMiB") {
            self.unmapped(
                source,
                "diskSizeMiB",
                format!(
                    "{}: Wisp's disk grows on demand; see `wisp disk usage`",
                    ByteSize::mib(size),
                ),
            );
        }
        for (key, reason) in [
            ("kubernetesEnabled", "Wisp has no Kubernetes"),
            (
                "exposeDockerAPIOnTCP2375",
                "Wisp serves the Docker API only on its named pipe (ADR-006)",
            ),
            ("useWindowsContainers", "Wisp runs Linux containers only"),
            (
                "useContainerdSnapshotter",
                OwnedKey::ContainerdSnapshotter.reason(),
            ),
        ] {
            if desktop.bool(key) == Some(true) {
                self.unmapped(source, key, reason);
            }
        }
        if desktop
            .get("integratedWslDistros")
            .and_then(Value::as_array)
            .is_some_and(|distros| !distros.is_empty())
        {
            self.unmapped(
                source,
                "integratedWslDistros",
                "Wisp does not integrate with other WSL distros; use the docker CLI on Windows",
            );
        }
        if let Some(start) = desktop.bool("autoStart") {
            self.entry(
                source,
                "autoStart",
                SettingOutcome::Suggested {
                    target: ConfigKey::StartAtLogin,
                    value: start.to_string(),
                    reason: "Wisp's own login start; change it if you want Docker Desktop's choice"
                        .to_owned(),
                },
            );
        }
    }

    fn map_resources(&mut self, desktop: &Desktop<'_>) {
        let source = SettingSource::DesktopSettings;
        let apply = desktop.bool("wslEngineEnabled") == Some(false);
        self.resources.apply = apply;
        let memory = desktop.u64("memoryMiB").map(ByteSize::mib);
        let swap = desktop.u64("swapMiB").map(ByteSize::mib);
        let cpus = desktop.f64("cpus").map(|cpus| cpus as f32);
        let mut offer = |key: &str, target: ConfigKey, value: String, floor: Option<String>| {
            let outcome = match (floor, apply) {
                (Some(floor), _) => SettingOutcome::Unmapped {
                    reason: format!("{value} is below Wisp's minimum of {floor}"),
                },
                (None, true) => SettingOutcome::Mapped { target },
                (None, false) => SettingOutcome::Suggested {
                    target,
                    value,
                    reason: "Docker Desktop ignored it on the WSL 2 backend".to_owned(),
                },
            };
            self.entries.push(SettingEntry {
                source,
                key: key.to_owned(),
                outcome,
            });
        };
        if let Some(memory) = memory {
            let low = memory < MEMORY_MAX_FLOOR;
            offer(
                "memoryMiB",
                ConfigKey::MemoryMax,
                memory.to_string(),
                low.then(|| MEMORY_MAX_FLOOR.to_string()),
            );
            if !low {
                self.resources.memory_max = Some(memory);
            }
        }
        if let Some(swap) = swap {
            offer("swapMiB", ConfigKey::SwapMax, swap.to_string(), None);
            self.resources.swap_max = Some(swap);
        }
        if let Some(cpus) = cpus {
            let low = cpus < CPUS_FLOOR;
            offer(
                "cpus",
                ConfigKey::Cpus,
                cpus.to_string(),
                low.then(|| CPUS_FLOOR.to_string()),
            );
            if !low {
                self.resources.cpus = Some(cpus);
            }
        }
    }

    /// Merges the plan into `config`. Wisp's own values win, except that list settings such
    /// as registry mirrors are joined.
    pub fn apply(&self, config: &Config) -> Result<Applied, ConfigError> {
        let mut updated = config.clone();
        let mut daemon_map = Map::from(config.docker.daemon.clone());
        let mut changed = Vec::new();
        let mut kept = Vec::new();
        for (key, value) in Map::from(self.daemon.clone()) {
            let target = ConfigKey::Daemon(key.clone());
            match daemon_map.get(&key) {
                None => {
                    daemon_map.insert(key, value);
                    changed.push(target);
                }
                Some(current) if current == &value => {}
                Some(Value::Array(current)) if UNION.contains(&key.as_str()) => {
                    let mut joined = current.clone();
                    for item in value.as_array().into_iter().flatten() {
                        if !joined.contains(item) {
                            joined.push(item.clone());
                        }
                    }
                    daemon_map.insert(key, Value::Array(joined));
                    changed.push(target);
                }
                Some(_) => kept.push(target),
            }
        }
        updated.docker.daemon = DaemonSettings::try_from(daemon_map)?.validated()?;
        if self.resources.apply {
            let resources = &mut updated.resources;
            let mut set = |target: ConfigKey, missing: bool| {
                if missing {
                    changed.push(target);
                } else {
                    kept.push(target);
                }
                missing
            };
            if let Some(memory) = self.resources.memory_max
                && set(ConfigKey::MemoryMax, resources.memory_max.is_none())
            {
                resources.memory_max = Some(SizeLimit::Bytes(memory));
            }
            if let Some(swap) = self.resources.swap_max
                && set(ConfigKey::SwapMax, resources.swap_max.is_none())
            {
                resources.swap_max = Some(SizeLimit::Bytes(swap));
            }
            if let Some(cpus) = self.resources.cpus
                && set(ConfigKey::Cpus, resources.cpus.is_none())
            {
                resources.cpus = Some(cpus);
            }
        }
        updated.validate()?;
        let mode = daemon::classify(&config.docker.daemon, &updated.docker.daemon)
            .map(|change| change.mode)
            .unwrap_or(ApplyMode::Restart);
        Ok(Applied {
            config: updated,
            changed,
            kept,
            mode,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    pub config: Config,
    /// Settings the migration set.
    pub changed: Vec<ConfigKey>,
    /// Settings Wisp already had with another value; Wisp's value stays.
    pub kept: Vec<ConfigKey>,
    /// How the `[docker.daemon]` change reaches a running engine.
    pub mode: ApplyMode,
}

fn dropped_reason(key: &str) -> Option<String> {
    let owned = OwnedKey::ALL
        .into_iter()
        .find(|owned| owned.key() == key)
        .map(|owned| owned.reason().to_owned());
    owned.or_else(|| {
        let reason = match key {
            "graph" => OwnedKey::DataRoot.reason(),
            "storage-driver" => "Wisp keeps overlay2 so migrated images load unchanged (ADR-010)",
            "runtimes" | "default-runtime" => {
                "Docker Desktop's extra runtimes are not installed in Wisp's engine"
            }
            "tls" | "tlsverify" | "tlscacert" | "tlscert" | "tlskey" => {
                "Wisp serves the Docker API only on its named pipe (ADR-006)"
            }
            "group" => "Wisp's engine socket is only reached through wispd",
            _ => return None,
        };
        Some(reason.to_owned())
    })
}

/// Settings keys are camelCase up to Docker Desktop 4.34 and PascalCase from 4.35 on.
struct Desktop<'a>(&'a Map<String, Value>);

impl Desktop<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    }

    fn string(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    fn bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(Value::as_bool)
    }

    fn u64(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(Value::as_u64)
    }

    fn f64(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Value::as_f64)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use std::collections::BTreeSet;

    use super::*;

    const OWNER_SETTINGS: &str = include_str!("../fixtures/settings-4.26.1.json");
    const STORE_SETTINGS: &str = include_str!("../fixtures/settings-store-hyperv.json");
    const OWNER_DAEMON: &str = include_str!("../fixtures/daemon-owner.json");
    const BUSY_DAEMON: &str = include_str!("../fixtures/daemon-busy.json");

    fn outcome<'a>(plan: &'a SettingsPlan, key: &str) -> &'a SettingOutcome {
        &plan
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap_or_else(|| panic!("no entry for {key}: {:#?}", plan.entries))
            .outcome
    }

    fn unmapped(plan: &SettingsPlan, key: &str) -> String {
        match outcome(plan, key) {
            SettingOutcome::Unmapped { reason } => reason.clone(),
            other => panic!("{key} is {other:?}"),
        }
    }

    #[test]
    fn the_owners_settings_map_builder_gc_and_suggest_resources() {
        let desktop = parse_object(OWNER_SETTINGS).unwrap();
        let daemon_json = parse_object(OWNER_DAEMON).unwrap();
        let plan = SettingsPlan::compute(Some(&desktop), Some(&daemon_json));
        assert_eq!(
            Value::Object(Map::from(plan.daemon.clone())),
            json!({"builder": {"gc": {"enabled": true, "defaultKeepStorage": "20GB"}}}),
        );
        assert!(unmapped(&plan, "experimental").contains("default"));
        assert_eq!(
            outcome(&plan, "memoryMiB"),
            &SettingOutcome::Suggested {
                target: ConfigKey::MemoryMax,
                value: "2GiB".to_owned(),
                reason: "Docker Desktop ignored it on the WSL 2 backend".to_owned(),
            },
        );
        assert!(matches!(
            outcome(&plan, "cpus"),
            SettingOutcome::Suggested { .. },
        ));
        assert!(!plan.resources.apply);
        assert!(unmapped(&plan, "diskSizeMiB").starts_with("64GiB"));
        assert!(unmapped(&plan, "integratedWslDistros").contains("WSL"));
        assert!(plan.entries.iter().all(|e| e.key != "proxyHttpMode"));
        assert!(plan.entries.iter().all(|e| e.key != "kubernetesEnabled"));

        let applied = plan.apply(&Config::default()).unwrap();
        assert_eq!(applied.changed, [ConfigKey::Daemon("builder".to_owned())]);
        assert_eq!(
            applied
                .config
                .docker
                .daemon
                .builder
                .unwrap()
                .gc
                .unwrap()
                .default_keep_storage
                .as_deref(),
            Some("20GB"),
        );
        assert_eq!(applied.config.resources, Config::default().resources);
        assert_eq!(applied.mode, ApplyMode::Restart);
    }

    #[test]
    fn settings_store_keys_are_matched_case_insensitively_and_hyperv_resources_apply() {
        let desktop = parse_object(STORE_SETTINGS).unwrap();
        assert!(STORE_SETTINGS.starts_with(UTF8_BOM));
        let plan = SettingsPlan::compute(Some(&desktop), None);
        assert_eq!(
            plan.daemon.extra.get("proxies"),
            Some(&json!({
                "http-proxy": "http://proxy.corp:3128",
                "https-proxy": "http://proxy.corp:3128",
                "no-proxy": "localhost,127.0.0.1,.corp",
            })),
        );
        assert!(plan.resources.apply);
        assert_eq!(plan.resources.memory_max, Some(ByteSize::gib(4)));
        assert_eq!(plan.resources.cpus, Some(4.0));
        assert!(unmapped(&plan, "kubernetesEnabled").contains("Kubernetes"));
        assert!(unmapped(&plan, "exposeDockerAPIOnTCP2375").contains("ADR-006"));
        assert!(unmapped(&plan, "useContainerdSnapshotter").contains("ADR-010"));

        let mut config = Config::default();
        config.resources.cpus = Some(2.0);
        let applied = plan.apply(&config).unwrap();
        assert_eq!(
            applied.config.resources.memory_max,
            Some(SizeLimit::Bytes(ByteSize::gib(4))),
        );
        assert_eq!(applied.config.resources.cpus, Some(2.0));
        assert!(applied.kept.contains(&ConfigKey::Cpus));
        assert!(
            applied
                .changed
                .contains(&ConfigKey::Daemon("proxies".to_owned())),
        );
        assert!(applied.changed.contains(&ConfigKey::SwapMax));
    }

    #[test]
    fn owned_and_unknown_daemon_keys_are_reported_and_valid_ones_move() {
        let daemon_json = parse_object(BUSY_DAEMON).unwrap();
        let plan = SettingsPlan::compute(None, Some(&daemon_json));
        for (key, needle) in [
            ("hosts", "relay"),
            ("data-root", "ADR-010"),
            ("features.containerd-snapshotter", "overlay2"),
            ("exec-opts: native.cgroupdriver", "cgroupfs"),
            ("storage-driver", "overlay2"),
            ("runtimes", "runtimes"),
            ("tlsverify", "pipe"),
            (
                "userland-proxy",
                "wisp config set docker.daemon.userland-proxy",
            ),
            ("debug", "default"),
        ] {
            let reason = unmapped(&plan, key);
            assert!(reason.contains(needle), "{key}: {reason}");
        }
        assert!(unmapped(&plan, "max-concurrent-downloads").contains("at least 1"));
        assert_eq!(
            Map::from(plan.daemon.clone())
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "experimental",
                "features",
                "insecure-registries",
                "log-driver",
                "log-opts",
                "registry-mirrors",
            ]),
        );
        assert_eq!(
            plan.daemon.features,
            Some(std::collections::BTreeMap::from([(
                "buildkit".to_owned(),
                true
            )])),
        );
        let mut config = Config::default();
        config.docker.daemon.registry_mirrors = Some(vec!["https://mirror.local".to_owned()]);
        config.docker.daemon.log_driver = Some("local".to_owned());
        let applied = plan.apply(&config).unwrap();
        assert_eq!(
            applied.config.docker.daemon.registry_mirrors.as_deref(),
            Some(
                [
                    "https://mirror.local".to_owned(),
                    "https://mirror.gcr.io".to_owned(),
                ]
                .as_slice(),
            ),
        );
        assert_eq!(applied.kept, [ConfigKey::Daemon("log-driver".to_owned())]);
        assert_eq!(
            applied.config.docker.daemon.log_driver.as_deref(),
            Some("local"),
        );
        assert_eq!(applied.config.docker.daemon.experimental, Some(true));
        assert!(daemon::render(&applied.config.docker.daemon).is_ok());
    }

    #[test]
    fn applying_twice_changes_nothing_the_second_time() {
        let daemon_json = parse_object(BUSY_DAEMON).unwrap();
        let plan = SettingsPlan::compute(None, Some(&daemon_json));
        let once = plan.apply(&Config::default()).unwrap();
        let twice = plan.apply(&once.config).unwrap();
        assert!(twice.changed.is_empty(), "{:?}", twice.changed);
        assert_eq!(twice.config, once.config);
        assert_eq!(twice.mode, ApplyMode::Unchanged);
    }

    #[test]
    fn tc5_proxy_and_mirror_credentials_never_reach_the_output() {
        let desktop = json!({
            "proxyHttpMode": "manual",
            "overrideProxyHttp": "http://alice:hunter2@proxy.corp:3128",
            "overrideProxyHttps": "http://tok3n@proxy.corp:3128",
            "overrideProxyExclude": "localhost",
        });
        let daemon_json = json!({
            "registry-mirrors": ["https://bob:s3cret@mirror.corp"],
        });
        let plan = SettingsPlan::compute(desktop.as_object(), daemon_json.as_object());
        let output = serde_json::to_string(&plan).unwrap();
        let debug = format!("{plan:?}");
        for text in [&output, &debug] {
            for secret in ["hunter2", "tok3n", "s3cret"] {
                assert!(!text.contains(secret), "{secret} in {text}");
            }
            assert!(text.contains("http://alice:***@proxy.corp:3128"), "{text}");
            assert!(text.contains("https://bob:***@mirror.corp"), "{text}");
        }
        assert_eq!(
            plan.daemon.extra["proxies"]["http-proxy"], "http://alice:hunter2@proxy.corp:3128",
            "the config still gets the real value",
        );
    }

    #[test]
    fn credentials_are_redacted_wherever_they_sit_in_text() {
        for (text, expected) in [
            ("http://u:p@h:1", "http://u:***@h:1"),
            (
                "invalid proxy \"socks5://me:pw@x\"",
                "invalid proxy \"socks5://me:***@x\"",
            ),
            ("u:p@h", "u:***@h"),
            ("https://token@h/path@x", "https://***@h/path@x"),
            ("no credentials here", "no credentials here"),
            ("a@b, c:d@e", "***@b, c:***@e"),
        ] {
            assert_eq!(redact_credentials(text), expected, "{text}");
        }
    }
}

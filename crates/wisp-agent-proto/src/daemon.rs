//! dockerd's `daemon.json`: the user's settings (`[docker.daemon]` in config.toml), Wisp's
//! defaults and the keys Wisp owns. wispd validates and classifies changes with it, the agent
//! renders the file with it, so both sides agree on the result.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::IpAddr,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

pub const DOCKER_SOCKET: &str = "/var/run/docker.sock";
pub const CONTAINERD_SOCKET: &str = "/run/containerd/containerd.sock";
/// dockerd's `cgroup-parent`, as a path below the cgroup2 mount (ADR-012).
pub const CGROUP_PARENT: &str = "/wisp/containers";
pub const DATA_ROOT: &str = "/var/lib/docker";

const CGROUP_DRIVER_OPT: &str = "native.cgroupdriver";
const CGROUP_DRIVER: &str = "cgroupfs";
const CONTAINERD_SNAPSHOTTER: &str = "containerd-snapshotter";
const LOG_OPTS: &str = "log-opts";
/// What dockerd puts in for `host-gateway` in `--add-host` and `ExtraHosts`.
pub const HOST_GATEWAY_IP: &str = "host-gateway-ip";
const HOST_GATEWAY_KEYS: [&str; 2] = [HOST_GATEWAY_IP, "host-gateway-ips"];

/// Keys dockerd re-reads on SIGHUP, from the dockerd reference ("Configuration reload
/// behavior"). `features` is listed there too, but the builder and the image store read it
/// only at start, so a change to it restarts the engine.
pub const RELOADABLE_KEYS: [&str; 12] = [
    "authorization-plugins",
    "debug",
    "default-runtime",
    "insecure-registries",
    "labels",
    "live-restore",
    "max-concurrent-downloads",
    "max-concurrent-uploads",
    "max-download-attempts",
    "registry-mirrors",
    "runtimes",
    "shutdown-timeout",
];

/// A `daemon.json` setting that Wisp sets itself and refuses to take from the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OwnedKey {
    Hosts,
    Containerd,
    CgroupParent,
    DataRoot,
    CgroupDriver,
    ContainerdSnapshotter,
}

impl OwnedKey {
    pub const ALL: [Self; 6] = [
        Self::Hosts,
        Self::Containerd,
        Self::CgroupParent,
        Self::DataRoot,
        Self::CgroupDriver,
        Self::ContainerdSnapshotter,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Hosts => "hosts",
            Self::Containerd => "containerd",
            Self::CgroupParent => "cgroup-parent",
            Self::DataRoot => "data-root",
            Self::CgroupDriver => "exec-opts: native.cgroupdriver",
            Self::ContainerdSnapshotter => "features.containerd-snapshotter",
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Hosts => {
                "dockerd listens only on unix:///var/run/docker.sock and wispd relays it; another \
                 listener would bypass the relay or expose the engine without authentication"
            }
            Self::Containerd => "wisp-agent starts containerd and points dockerd at its socket",
            Self::CgroupParent => {
                "containers must run below /wisp/containers so the memory and CPU limits apply \
                 (ADR-012)"
            }
            Self::DataRoot => {
                "images and volumes live in /var/lib/docker; engine upgrades and the Docker \
                 Desktop migration rely on it (ADR-010)"
            }
            Self::CgroupDriver => "the distro has no systemd, runc uses the cgroupfs driver",
            Self::ContainerdSnapshotter => {
                "Wisp keeps the classic overlay2 image store so migrated images load unchanged \
                 (ADR-010)"
            }
        }
    }

    fn top_level(self) -> Option<&'static str> {
        match self {
            Self::Hosts | Self::Containerd | Self::CgroupParent | Self::DataRoot => {
                Some(self.key())
            }
            Self::CgroupDriver | Self::ContainerdSnapshotter => None,
        }
    }
}

impl fmt::Display for OwnedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonConfigError {
    #[error("`{0}` is set by Wisp and cannot be overridden: {reason}", reason = .0.reason())]
    Owned(OwnedKey),
    #[error("`{key}` is invalid: {reason}")]
    Invalid { key: String, reason: String },
}

impl DaemonConfigError {
    fn invalid(key: &str, reason: impl fmt::Display) -> Self {
        Self::Invalid {
            key: key.to_owned(),
            reason: reason.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonLogLevel {
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

/// dockerd's `firewall-backend`. Wisp keeps dockerd's iptables default, because the nftables
/// backend is experimental and has no Swarm or `DOCKER-USER`; nftables is opt-in and saves
/// about 0.5 s per start (GH-36, GH-191).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirewallBackend {
    Iptables,
    Nftables,
}

pub const DEFAULT_FIREWALL_BACKEND: FirewallBackend = FirewallBackend::Iptables;

/// One entry of `default-address-pools`: networks are cut from `base` in blocks of `/size`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddressPool {
    pub base: String,
    pub size: u8,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BuilderSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc: Option<BuilderGc>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BuilderGc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// A size such as `20GB`.
    #[serde(
        default,
        rename = "defaultKeepStorage",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_keep_storage: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

macro_rules! daemon_settings {
    ($($(#[$doc:meta])* $field:ident: $ty:ty => $key:literal,)+) => {
        /// The user's `daemon.json` overrides. Common keys are typed; every other key passes
        /// through `extra` unchanged. On the wire and in config.toml it is one flat object.
        #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
        #[serde(try_from = "Map<String, Value>", into = "Map<String, Value>")]
        pub struct DaemonSettings {
            $($(#[$doc])* pub $field: Option<$ty>,)+
            pub extra: Map<String, Value>,
        }

        impl TryFrom<Map<String, Value>> for DaemonSettings {
            type Error = DaemonConfigError;

            fn try_from(mut map: Map<String, Value>) -> Result<Self, Self::Error> {
                Ok(Self {
                    $($field: take(&mut map, $key)?,)+
                    extra: map,
                })
            }
        }

        impl From<DaemonSettings> for Map<String, Value> {
            fn from(settings: DaemonSettings) -> Self {
                let mut map = settings.extra;
                $(
                    if let Some(value) = settings.$field {
                        map.insert($key.to_owned(), to_json(&value));
                    }
                )+
                map
            }
        }
    };
}

daemon_settings! {
    registry_mirrors: Vec<String> => "registry-mirrors",
    insecure_registries: Vec<String> => "insecure-registries",
    log_driver: String => "log-driver",
    /// Replaces Wisp's default log options as a whole. Values are strings, as dockerd wants.
    log_opts: BTreeMap<String, String> => "log-opts",
    log_level: DaemonLogLevel => "log-level",
    debug: bool => "debug",
    experimental: bool => "experimental",
    live_restore: bool => "live-restore",
    /// Merged key by key with Wisp's features.
    features: BTreeMap<String, bool> => "features",
    dns: Vec<IpAddr> => "dns",
    dns_opts: Vec<String> => "dns-opts",
    dns_search: Vec<String> => "dns-search",
    default_address_pools: Vec<AddressPool> => "default-address-pools",
    max_concurrent_downloads: u32 => "max-concurrent-downloads",
    max_concurrent_uploads: u32 => "max-concurrent-uploads",
    storage_driver: String => "storage-driver",
    firewall_backend: FirewallBackend => "firewall-backend",
    /// `false` keeps dockerd from enabling IP forwarding, and the agent too.
    ip_forward: bool => "ip-forward",
    /// Kept apart from the cgroup driver, which Wisp appends: dockerd uses the last entry per
    /// key.
    exec_opts: Vec<String> => "exec-opts",
    builder: BuilderSettings => "builder",
}

fn take<T: DeserializeOwned>(
    map: &mut Map<String, Value>,
    key: &str,
) -> Result<Option<T>, DaemonConfigError> {
    map.remove(key)
        .map(|value| serde_json::from_value(value).map_err(|e| DaemonConfigError::invalid(key, e)))
        .transpose()
}

fn to_json<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value)
        .expect("daemon settings hold only strings, numbers, booleans, lists and string maps")
}

impl DaemonSettings {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// Checks the settings and returns them normalized: keys with a typed field that were
    /// put into `extra` move into their field.
    pub fn validated(&self) -> Result<Self, DaemonConfigError> {
        let settings = Self::try_from(Map::from(self.clone()))?;
        settings.check()?;
        Ok(settings)
    }

    pub fn validate(&self) -> Result<(), DaemonConfigError> {
        self.validated().map(drop)
    }

    pub fn firewall_backend(&self) -> FirewallBackend {
        self.firewall_backend.unwrap_or(DEFAULT_FIREWALL_BACKEND)
    }

    /// dockerd's iptables backend enables IPv4 and IPv6 forwarding itself; its nftables backend
    /// only checks them and refuses to set up the default bridge or an IPv6 network without
    /// them, so the agent enables them.
    pub fn needs_host_forwarding(&self) -> bool {
        self.firewall_backend() == FirewallBackend::Nftables && self.ip_forward != Some(false)
    }

    pub fn has_host_gateway(&self) -> bool {
        self.extra.keys().any(|key| {
            HOST_GATEWAY_KEYS
                .iter()
                .any(|owned| go_lower_eq(key, owned))
        })
    }

    /// Sets `host-gateway-ip` unless the user set `host-gateway-ip` or `host-gateway-ips`.
    pub fn with_host_gateway(mut self, address: Option<IpAddr>) -> Self {
        if let Some(address) = address
            && !self.has_host_gateway()
        {
            self.extra
                .insert(HOST_GATEWAY_IP.to_owned(), json!(address.to_string()));
        }
        self
    }

    fn check(&self) -> Result<(), DaemonConfigError> {
        for owned in OwnedKey::ALL {
            if owned
                .top_level()
                .is_some_and(|owned| self.extra.keys().any(|key| go_lower_eq(key, owned)))
            {
                return Err(DaemonConfigError::Owned(owned));
            }
        }
        if self
            .features
            .as_ref()
            .is_some_and(|f| f.contains_key(CONTAINERD_SNAPSHOTTER))
        {
            return Err(DaemonConfigError::Owned(OwnedKey::ContainerdSnapshotter));
        }
        for opt in self.exec_opts.iter().flatten() {
            let Some(key) = opt
                .split_once('=')
                .filter(|(key, value)| !key.trim().is_empty() && !value.trim().is_empty())
                .map(|(key, _)| key.trim())
            else {
                return Err(DaemonConfigError::invalid(
                    "exec-opts",
                    format!("{opt:?} must be formatted opt=value"),
                ));
            };
            if go_lower_eq(key, CGROUP_DRIVER_OPT) {
                return Err(DaemonConfigError::Owned(OwnedKey::CgroupDriver));
            }
        }
        for (key, value) in &self.extra {
            if contains_null(value) {
                return Err(DaemonConfigError::invalid(
                    key,
                    "null is not allowed; remove the key instead",
                ));
            }
        }
        for mirror in self.registry_mirrors.iter().flatten() {
            check_mirror(mirror)?;
        }
        for registry in self.insecure_registries.iter().flatten() {
            check_insecure_registry(registry)?;
        }
        if let Some(driver) = &self.log_driver {
            check_word("log-driver", driver)?;
        }
        if let Some(driver) = &self.storage_driver {
            check_word("storage-driver", driver)?;
        }
        if self
            .features
            .iter()
            .flatten()
            .any(|(name, _)| name.is_empty())
        {
            return Err(DaemonConfigError::invalid(
                "features",
                "feature names must not be empty",
            ));
        }
        for pool in self.default_address_pools.iter().flatten() {
            check_pool(pool)?;
        }
        for (key, value) in [
            ("max-concurrent-downloads", self.max_concurrent_downloads),
            ("max-concurrent-uploads", self.max_concurrent_uploads),
        ] {
            if value == Some(0) {
                return Err(DaemonConfigError::invalid(key, "must be at least 1"));
            }
        }
        if let Some(keep) = self
            .builder
            .as_ref()
            .and_then(|b| b.gc.as_ref())
            .and_then(|gc| gc.default_keep_storage.as_deref())
            && !keep.trim_start().starts_with(|c: char| c.is_ascii_digit())
        {
            return Err(DaemonConfigError::invalid(
                "builder.gc.defaultKeepStorage",
                format!("{keep:?} is not a size such as \"20GB\""),
            ));
        }
        Ok(())
    }
}

/// dockerd lowercases exec-opt keys with Go's `strings.ToLower`, which maps characters such
/// as U+0130 to a single ASCII letter; the first char of Rust's full lowercase mapping matches.
fn go_lower_eq(key: &str, lowercase: &str) -> bool {
    key.chars()
        .flat_map(|c| c.to_lowercase().take(1))
        .eq(lowercase.chars())
}

fn contains_null(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.iter().any(contains_null),
        Value::Object(map) => map.values().any(contains_null),
        _ => false,
    }
}

fn check_word(key: &str, value: &str) -> Result<(), DaemonConfigError> {
    if value.is_empty() || value.contains(char::is_whitespace) {
        return Err(DaemonConfigError::invalid(
            key,
            format!("{value:?} must be a non-empty name without spaces"),
        ));
    }
    Ok(())
}

fn check_mirror(mirror: &str) -> Result<(), DaemonConfigError> {
    let valid = match mirror.split_once("://") {
        Some((scheme, rest)) => {
            matches!(scheme, "http" | "https")
                && !rest.is_empty()
                && !rest.starts_with('/')
                && !mirror.contains(char::is_whitespace)
        }
        None => false,
    };
    if !valid {
        return Err(DaemonConfigError::invalid(
            "registry-mirrors",
            format!("{mirror:?} must be an http:// or https:// URL"),
        ));
    }
    Ok(())
}

fn check_insecure_registry(registry: &str) -> Result<(), DaemonConfigError> {
    let host = registry
        .strip_prefix("http://")
        .or_else(|| registry.strip_prefix("https://"))
        .unwrap_or(registry);
    if host.is_empty() || host.contains("://") || host.contains(char::is_whitespace) {
        return Err(DaemonConfigError::invalid(
            "insecure-registries",
            format!("{registry:?} must be a host[:port] or a CIDR such as 10.0.0.0/8"),
        ));
    }
    Ok(())
}

fn check_pool(pool: &AddressPool) -> Result<(), DaemonConfigError> {
    let invalid = |reason: String| DaemonConfigError::invalid("default-address-pools", reason);
    let (address, prefix) = pool
        .base
        .split_once('/')
        .ok_or_else(|| invalid(format!("base {:?} must be a CIDR", pool.base)))?;
    let address: IpAddr = address
        .parse()
        .map_err(|_| invalid(format!("base {:?} must be a CIDR", pool.base)))?;
    let prefix: u8 = prefix
        .parse()
        .map_err(|_| invalid(format!("base {:?} must be a CIDR", pool.base)))?;
    let bits = if address.is_ipv4() { 32 } else { 128 };
    if prefix > bits {
        return Err(invalid(format!("base {:?} must be a CIDR", pool.base)));
    }
    if pool.size < prefix || pool.size > bits {
        return Err(invalid(format!(
            "size {} must be between the prefix of {} and {bits}",
            pool.size, pool.base,
        )));
    }
    Ok(())
}

/// Wisp's defaults, the same as the image's `/etc/docker/daemon.json` without the owned keys.
fn defaults() -> Map<String, Value> {
    Map::from_iter([
        ("storage-driver".to_owned(), json!("overlay2")),
        (
            "firewall-backend".to_owned(),
            to_json(&DEFAULT_FIREWALL_BACKEND),
        ),
        ("log-driver".to_owned(), json!("local")),
        (
            LOG_OPTS.to_owned(),
            json!({"max-size": "10m", "max-file": "3"}),
        ),
    ])
}

fn check_default_runtime(config: &Map<String, Value>) -> Result<(), DaemonConfigError> {
    let Some(value) = config.get("default-runtime") else {
        return Ok(());
    };
    let name = value
        .as_str()
        .ok_or_else(|| DaemonConfigError::invalid("default-runtime", "expected a runtime name"))?;
    // GH-309: dockerd --validate skips runtime resolution. Moby also accepts
    // containerd runtime types directly without a named entry in runtimes.
    let runtime_type = name.contains('.') && !name.starts_with('.') && !name.contains('/');
    if matches!(name, "" | "runc")
        || runtime_type
        || config
            .get("runtimes")
            .is_some_and(|runtimes| runtimes.get(name).is_some())
    {
        return Ok(());
    }
    Err(DaemonConfigError::invalid(
        "default-runtime",
        format!(
            "runtime {name:?} is not registered. Run `wisp config set docker.daemon.default-runtime runc` or define the runtime in `docker.daemon.runtimes`.",
        ),
    ))
}

/// The complete `daemon.json`, with keys sorted.
///
/// Precedence: Wisp's defaults, then the user's settings (top-level keys replace the default;
/// `features` merges key by key; a `log-driver` without `log-opts` drops the default
/// `log-opts`), then the owned keys. Settings that try to change an owned key are rejected.
pub fn merge(user: &DaemonSettings) -> Result<Map<String, Value>, DaemonConfigError> {
    let mut user = user.validated()?;
    let mut features = user.features.take().unwrap_or_default();
    let mut exec_opts = user.exec_opts.take().unwrap_or_default();

    let mut config = defaults();
    if user.log_driver.is_some() && user.log_opts.is_none() {
        config.remove(LOG_OPTS);
    }
    config.extend(Map::from(user));

    // Keep an explicit alias from a user's existing daemon.json. The stock
    // runtime remains the default unless the user selects a different one.
    let runtimes = config
        .entry("runtimes")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| DaemonConfigError::invalid("runtimes", "expected an object"))?;
    runtimes
        .entry("crun")
        .or_insert_with(|| json!({"path": "/usr/local/bin/crun"}));
    runtimes
        .entry("wisp")
        .or_insert_with(|| json!({"runtimeType": "io.containerd.wisp.v2"}));
    check_default_runtime(&config)?;

    features.insert(CONTAINERD_SNAPSHOTTER.to_owned(), false);
    exec_opts.push(format!("{CGROUP_DRIVER_OPT}={CGROUP_DRIVER}"));
    config.insert("features".to_owned(), to_json(&features));
    config.insert("exec-opts".to_owned(), to_json(&exec_opts));
    config.insert(
        OwnedKey::Hosts.key().to_owned(),
        json!([format!("unix://{DOCKER_SOCKET}")]),
    );
    config.insert(
        OwnedKey::Containerd.key().to_owned(),
        json!(CONTAINERD_SOCKET),
    );
    config.insert(
        OwnedKey::CgroupParent.key().to_owned(),
        json!(CGROUP_PARENT),
    );
    config.insert(OwnedKey::DataRoot.key().to_owned(), json!(DATA_ROOT));

    Ok(sorted_map(config))
}

/// The text of `/etc/docker/daemon.json`: pretty-printed, keys sorted, with a final newline.
pub fn render(user: &DaemonSettings) -> Result<String, DaemonConfigError> {
    let config = merge(user)?;
    Ok(format!("{:#}\n", Value::Object(config)))
}

fn sorted_map(map: Map<String, Value>) -> Map<String, Value> {
    let entries: BTreeMap<String, Value> = map.into_iter().map(|(k, v)| (k, sorted(v))).collect();
    entries.into_iter().collect()
}

fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(sorted_map(map)),
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// How a settings change reaches a running engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyMode {
    Unchanged,
    /// dockerd re-reads `daemon.json` on SIGHUP; containers keep running.
    Reload,
    /// dockerd reads the change only at start: the engine must restart (after the user
    /// confirmed), or the change waits for the next start.
    Restart,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonChange {
    pub mode: ApplyMode,
    /// Top-level `daemon.json` keys whose rendered value differs, sorted.
    pub changed: Vec<String>,
}

/// Compares what `daemon.json` would contain before and after a change. Fails when `new`
/// is invalid; an invalid `old` counts as a change of every key.
pub fn classify(
    old: &DaemonSettings,
    new: &DaemonSettings,
) -> Result<DaemonChange, DaemonConfigError> {
    let new = merge(new)?;
    let old = merge(old).unwrap_or_default();
    let changed: Vec<String> = old
        .keys()
        .chain(new.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|key| old.get(*key) != new.get(*key))
        .cloned()
        .collect();
    let mode = if changed.is_empty() {
        ApplyMode::Unchanged
    } else if changed
        .iter()
        .all(|key| RELOADABLE_KEYS.contains(&key.as_str()))
    {
        ApplyMode::Reload
    } else {
        ApplyMode::Restart
    };
    Ok(DaemonChange { mode, changed })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(value: Value) -> DaemonSettings {
        serde_json::from_value(value).unwrap()
    }

    fn parse(value: Value) -> Result<DaemonSettings, String> {
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    #[test]
    fn the_host_gateway_fills_in_unless_the_user_set_one() {
        let address: IpAddr = "192.168.208.1".parse().unwrap();
        let merged = merge(&DaemonSettings::default().with_host_gateway(Some(address))).unwrap();
        assert_eq!(merged[HOST_GATEWAY_IP], json!("192.168.208.1"));
        assert!(
            !merge(&DaemonSettings::default().with_host_gateway(None))
                .unwrap()
                .contains_key(HOST_GATEWAY_IP),
        );
        for user in [
            json!({"host-gateway-ip": "10.0.0.1"}),
            json!({"Host-Gateway-IP": "10.0.0.1"}),
            json!({"host-gateway-ips": ["10.0.0.1", "fd00::1"]}),
        ] {
            let settings = settings(user.clone());
            assert_eq!(
                settings.clone().with_host_gateway(Some(address)),
                settings,
                "{user}",
            );
        }
    }

    #[test]
    fn the_host_gateway_alone_is_no_change() {
        let address: IpAddr = "192.168.208.1".parse().unwrap();
        let old = DaemonSettings::default().with_host_gateway(Some(address));
        let new = settings(json!({"debug": true})).with_host_gateway(Some(address));
        let change = classify(&old, &new).unwrap();
        assert_eq!(change.mode, ApplyMode::Reload);
        assert_eq!(change.changed, ["debug"]);
        let user =
            settings(json!({"host-gateway-ip": "10.0.0.1"})).with_host_gateway(Some(address));
        assert_eq!(classify(&old, &user).unwrap().mode, ApplyMode::Restart);
    }

    #[test]
    fn typed_keys_parse_and_the_rest_passes_through() {
        let s = settings(json!({
            "registry-mirrors": ["https://mirror.example"],
            "log-opts": {"max-size": "20m"},
            "features": {"buildkit": true},
            "dns": ["1.1.1.1", "2606:4700:4700::1111"],
            "default-address-pools": [{"base": "172.80.0.0/16", "size": 24}],
            "builder": {"gc": {"enabled": true, "defaultKeepStorage": "20GB", "policy": []}},
            "labels": ["team=core"],
        }));
        assert_eq!(
            s.registry_mirrors.as_deref(),
            Some(&["https://mirror.example".to_owned()][..]),
        );
        assert!(s.features.as_ref().unwrap()["buildkit"]);
        assert_eq!(s.dns.as_ref().unwrap().len(), 2);
        let gc = s.builder.as_ref().unwrap().gc.as_ref().unwrap();
        assert_eq!(gc.enabled, Some(true));
        assert_eq!(gc.extra["policy"], json!([]));
        assert_eq!(s.extra.keys().collect::<Vec<_>>(), ["labels"]);
        let back = serde_json::to_value(&s).unwrap();
        assert_eq!(settings(back), s);
    }

    #[test]
    fn wrong_types_for_typed_keys_name_the_key() {
        let cases = [
            (
                json!({"registry-mirrors": "https://m.example"}),
                "registry-mirrors",
            ),
            (json!({"log-opts": {"max-file": 3}}), "log-opts"),
            (json!({"features": {"buildkit": "yes"}}), "features"),
            (json!({"dns": ["not-an-ip"]}), "dns"),
            (json!({"debug": "true"}), "debug"),
            (json!({"log-level": "verbose"}), "log-level"),
            (
                json!({"max-concurrent-downloads": -1}),
                "max-concurrent-downloads",
            ),
            (
                json!({"default-address-pools": [{"base": "10.0.0.0/8"}]}),
                "default-address-pools",
            ),
            (json!({"exec-opts": "native.umask=normal"}), "exec-opts"),
        ];
        for (value, key) in cases {
            let error = parse(value.clone()).unwrap_err();
            assert!(
                error.contains(&format!("`{key}` is invalid")),
                "{value}: {error}",
            );
        }
    }

    #[test]
    fn owned_keys_are_rejected_with_the_key_and_the_reason() {
        let cases = [
            (json!({"hosts": ["tcp://0.0.0.0:2375"]}), OwnedKey::Hosts),
            (
                json!({"hosts": ["unix:///var/run/docker.sock"]}),
                OwnedKey::Hosts,
            ),
            (json!({"containerd": "/run/x.sock"}), OwnedKey::Containerd),
            (
                json!({"cgroup-parent": "/elsewhere"}),
                OwnedKey::CgroupParent,
            ),
            (json!({"data-root": "/mnt/c/docker"}), OwnedKey::DataRoot),
            (
                json!({"exec-opts": ["native.umask=normal", "native.cgroupdriver=systemd"]}),
                OwnedKey::CgroupDriver,
            ),
            (
                json!({"features": {"containerd-snapshotter": true}}),
                OwnedKey::ContainerdSnapshotter,
            ),
        ];
        for (value, owned) in cases {
            let error = settings(value.clone()).validate().unwrap_err();
            assert_eq!(error, DaemonConfigError::Owned(owned), "{value}");
            let message = error.to_string();
            assert!(message.contains(owned.key()), "{message}");
            assert!(message.contains(owned.reason()), "{message}");
            assert!(merge(&settings(value)).is_err());
        }
    }

    #[test]
    fn case_variants_of_owned_keys_are_rejected() {
        let cases = [
            (
                json!({"exec-opts": ["Native.CgroupDriver=systemd"]}),
                OwnedKey::CgroupDriver,
            ),
            (
                json!({"exec-opts": [" NATIVE.CGROUPDRIVER = systemd"]}),
                OwnedKey::CgroupDriver,
            ),
            (
                json!({"exec-opts": ["nat\u{130}ve.cgroupdriver=systemd"]}),
                OwnedKey::CgroupDriver,
            ),
            (json!({"Hosts": ["tcp://0.0.0.0:2375"]}), OwnedKey::Hosts),
            (json!({"DATA-ROOT": "/mnt/c/docker"}), OwnedKey::DataRoot),
            (
                json!({"Cgroup-Parent": "/elsewhere"}),
                OwnedKey::CgroupParent,
            ),
            (json!({"Containerd": "/run/x.sock"}), OwnedKey::Containerd),
        ];
        for (value, owned) in cases {
            assert_eq!(
                settings(value.clone()).validate(),
                Err(DaemonConfigError::Owned(owned)),
                "{value}",
            );
        }
        settings(json!({"exec-opts": ["native.cgroupdriverx=systemd"]}))
            .validate()
            .unwrap();
    }

    #[test]
    fn exec_opts_need_a_key_and_a_value() {
        for opt in ["native.umask", "=normal", "native.umask=", " = "] {
            let error = settings(json!({"exec-opts": [opt]}))
                .validate()
                .unwrap_err();
            assert!(
                matches!(&error, DaemonConfigError::Invalid { key, .. } if key == "exec-opts"),
                "{opt:?}: {error}",
            );
        }
    }

    #[test]
    fn the_owned_cgroup_driver_is_the_last_exec_opt() {
        let merged = merge(&settings(json!({
            "exec-opts": ["native.umask=normal", "isolation=default"],
        })))
        .unwrap();
        assert_eq!(
            merged["exec-opts"],
            json!([
                "native.umask=normal",
                "isolation=default",
                "native.cgroupdriver=cgroupfs",
            ]),
        );
    }

    #[test]
    fn values_that_would_break_the_engine_are_rejected() {
        let cases = [
            (
                json!({"registry-mirrors": ["mirror.example"]}),
                "registry-mirrors",
            ),
            (
                json!({"registry-mirrors": ["ftp://mirror.example"]}),
                "registry-mirrors",
            ),
            (
                json!({"registry-mirrors": ["https://"]}),
                "registry-mirrors",
            ),
            (
                json!({"insecure-registries": ["tcp://r.example:5000"]}),
                "insecure-registries",
            ),
            (json!({"insecure-registries": [""]}), "insecure-registries"),
            (json!({"log-driver": ""}), "log-driver"),
            (json!({"log-driver": "json file"}), "log-driver"),
            (json!({"storage-driver": ""}), "storage-driver"),
            (json!({"features": {"": true}}), "features"),
            (
                json!({"default-address-pools": [{"base": "10.0.0.0", "size": 24}]}),
                "default-address-pools",
            ),
            (
                json!({"default-address-pools": [{"base": "10.0.0.0/33", "size": 24}]}),
                "default-address-pools",
            ),
            (
                json!({"default-address-pools": [{"base": "10.0.0.0/16", "size": 8}]}),
                "default-address-pools",
            ),
            (
                json!({"max-concurrent-uploads": 0}),
                "max-concurrent-uploads",
            ),
            (
                json!({"builder": {"gc": {"defaultKeepStorage": "lots"}}}),
                "builder.gc.defaultKeepStorage",
            ),
            (json!({"labels": null}), "labels"),
            (json!({"runtimes": {"crun": {"path": null}}}), "runtimes"),
        ];
        for (value, key) in cases {
            let error = settings(value.clone()).validate().unwrap_err();
            match &error {
                DaemonConfigError::Invalid { key: got, .. } => assert_eq!(got, key, "{value}"),
                other => panic!("{value}: {other}"),
            }
        }
    }

    #[test]
    fn valid_values_pass() {
        for value in [
            json!({}),
            json!({"registry-mirrors": ["https://mirror.gcr.io", "http://10.0.0.5:5000"]}),
            json!({"insecure-registries": ["r.local:5000", "10.0.0.0/8", "http://r.local"]}),
            json!({"default-address-pools": [{"base": "fd00::/104", "size": 112}]}),
            json!({"exec-opts": ["native.umask=normal"]}),
            json!({"features": {"buildkit": false}}),
            json!({"builder": {"gc": {"enabled": true, "defaultKeepStorage": "20GB"}}}),
            json!({"storage-driver": "fuse-overlayfs", "labels": ["a=b"], "mtu": 1400}),
        ] {
            settings(value.clone())
                .validate()
                .unwrap_or_else(|e| panic!("{value}: {e}"));
        }
    }

    #[test]
    fn typed_keys_in_extra_are_validated_too() {
        let mut s = DaemonSettings::default();
        s.extra
            .insert("log-opts".to_owned(), json!({"max-file": 3}));
        assert!(matches!(
            s.validate(),
            Err(DaemonConfigError::Invalid { ref key, .. }) if key == "log-opts",
        ));
        s.extra
            .insert("log-opts".to_owned(), json!({"max-file": "3"}));
        let normalized = s.validated().unwrap();
        assert!(normalized.extra.is_empty());
        assert_eq!(normalized.log_opts.unwrap()["max-file"], "3");
    }

    #[test]
    fn merge_precedence() {
        let cases = [
            (
                json!({}),
                json!({"log-driver": "local", "log-opts": {"max-size": "10m", "max-file": "3"}}),
            ),
            (
                json!({"log-driver": "json-file"}),
                json!({"log-driver": "json-file", "log-opts": null}),
            ),
            (
                json!({"log-driver": "json-file", "log-opts": {"max-size": "1m"}}),
                json!({"log-driver": "json-file", "log-opts": {"max-size": "1m"}}),
            ),
            (
                json!({"log-opts": {"max-size": "50m"}}),
                json!({"log-driver": "local", "log-opts": {"max-size": "50m"}}),
            ),
            (
                json!({"features": {"buildkit": true}}),
                json!({"features": {"buildkit": true, "containerd-snapshotter": false}}),
            ),
            (
                json!({"storage-driver": "fuse-overlayfs"}),
                json!({"storage-driver": "fuse-overlayfs"}),
            ),
            (
                json!({"exec-opts": ["native.umask=normal"]}),
                json!({"exec-opts": ["native.umask=normal", "native.cgroupdriver=cgroupfs"]}),
            ),
            (
                json!({"registry-mirrors": ["https://m.example"], "mtu": 1400}),
                json!({"registry-mirrors": ["https://m.example"], "mtu": 1400}),
            ),
            (json!({}), json!({"firewall-backend": "iptables"})),
            (
                json!({"firewall-backend": "nftables"}),
                json!({"firewall-backend": "nftables"}),
            ),
        ];
        for (user, expected) in cases {
            let merged = merge(&settings(user.clone())).unwrap();
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(
                    merged.get(key).unwrap_or(&Value::Null),
                    value,
                    "{user} -> {key}",
                );
            }
            assert_eq!(merged["hosts"], json!(["unix:///var/run/docker.sock"]));
            assert_eq!(merged["cgroup-parent"], CGROUP_PARENT);
            assert_eq!(merged["data-root"], DATA_ROOT);
            assert_eq!(merged["features"]["containerd-snapshotter"], false);
        }
    }

    #[test]
    fn nftables_needs_forwarding_unless_the_user_turns_it_off() {
        let cases = [
            (json!({}), FirewallBackend::Iptables, false),
            (
                json!({"firewall-backend": "nftables"}),
                FirewallBackend::Nftables,
                true,
            ),
            (
                json!({"firewall-backend": "nftables", "ip-forward": true}),
                FirewallBackend::Nftables,
                true,
            ),
            (
                json!({"firewall-backend": "nftables", "ip-forward": false}),
                FirewallBackend::Nftables,
                false,
            ),
            (
                json!({"firewall-backend": "iptables"}),
                FirewallBackend::Iptables,
                false,
            ),
        ];
        for (user, backend, forwarding) in cases {
            let user = settings(user);
            assert_eq!(user.firewall_backend(), backend);
            assert_eq!(user.needs_host_forwarding(), forwarding, "{user:?}");
        }
        assert!(parse(json!({"firewall-backend": "pf"})).is_err());
    }

    #[test]
    fn wisp_runtime_is_available_alongside_user_runtimes() {
        let defaults = merge(&DaemonSettings::default()).unwrap();
        assert_eq!(
            defaults["runtimes"]["wisp"],
            json!({"runtimeType": "io.containerd.wisp.v2"}),
        );
        assert!(!defaults.contains_key("default-runtime"));
        let user = settings(json!({
            "runtimes": {"other": {"path": "/opt/other"}},
            "default-runtime": "wisp",
        }));
        let config = merge(&user).unwrap();
        assert_eq!(config["runtimes"]["other"]["path"], "/opt/other");
        assert_eq!(config["runtimes"]["wisp"], defaults["runtimes"]["wisp"]);
        assert_eq!(config["default-runtime"], "wisp");
        let custom = settings(json!({"runtimes": {"wisp": {"path": "/existing"}}}));
        assert_eq!(
            merge(&custom).unwrap()["runtimes"]["wisp"],
            json!({"path": "/existing"}),
        );
    }

    #[test]
    fn crun_is_opt_in_and_does_not_replace_user_aliases() {
        let defaults = merge(&DaemonSettings::default()).unwrap();
        assert_eq!(
            defaults["runtimes"]["crun"],
            json!({"path": "/usr/local/bin/crun"}),
        );
        assert!(!defaults.contains_key("default-runtime"));

        let selected = settings(json!({
            "default-runtime": "crun",
            "runtimes": {"other": {"path": "/opt/other"}},
        }));
        let selected = merge(&selected).unwrap();
        assert_eq!(selected["default-runtime"], "crun");
        assert_eq!(selected["runtimes"]["crun"], defaults["runtimes"]["crun"]);
        assert_eq!(selected["runtimes"]["other"]["path"], "/opt/other");
        assert_eq!(selected["runtimes"]["wisp"], defaults["runtimes"]["wisp"]);

        let custom = settings(json!({
            "runtimes": {"crun": {"path": "/opt/site/crun"}},
            "default-runtime": "runc",
        }));
        let actual = merge(&custom).unwrap();
        assert_eq!(actual["runtimes"]["crun"]["path"], "/opt/site/crun");
        assert_eq!(actual["default-runtime"], "runc");
    }

    #[test]
    fn default_runtime_must_resolve_in_the_effective_config() {
        for missing in ["missing-alias", "Wisp", ".shim", "/tmp/runtime.v2"] {
            let bad = settings(json!({"default-runtime": missing}));
            let problem = render(&bad).unwrap_err().to_string();
            assert!(problem.contains("default-runtime"), "{problem}");
            assert!(problem.contains(missing), "{problem}");
            assert!(problem.contains("runc"), "{problem}");
            assert!(classify(&DaemonSettings::default(), &bad).is_err());
            assert!(classify(&bad, &DaemonSettings::default()).is_ok());
        }
        assert!(merge(&settings(json!({"default-runtime": 7}))).is_err());
        for name in ["", "runc", "wisp", "other", "io.containerd.other.v2"] {
            let user = settings(json!({
                "default-runtime": name,
                "runtimes": {"other": {"path": "/opt/other"}},
            }));
            assert_eq!(merge(&user).unwrap()["default-runtime"], name);
        }
    }

    #[test]
    fn golden_daemon_json() {
        let user = settings(json!({
            "registry-mirrors": ["https://mirror.example"],
            "insecure-registries": ["registry.local:5000"],
            "log-driver": "json-file",
            "log-opts": {"max-size": "20m", "max-file": "5"},
            "features": {"buildkit": true},
            "dns": ["1.1.1.1"],
            "default-address-pools": [{"base": "172.80.0.0/16", "size": 24}],
            "builder": {"gc": {"enabled": true, "defaultKeepStorage": "20GB"}},
            "exec-opts": ["native.umask=normal"],
            "labels": ["wisp=golden"],
        }));
        assert_eq!(
            render(&user).unwrap(),
            include_str!("../tests/golden/daemon.json"),
        );
    }

    #[test]
    fn defaults_match_the_image_file() {
        let image: Value = serde_json::from_str(include_str!(
            "../../../distro/rootfs/etc/docker/daemon.json",
        ))
        .unwrap();
        let mut merged = merge(&DaemonSettings::default()).unwrap();
        for agent_only in ["hosts", "containerd", "cgroup-parent", "exec-opts"] {
            merged.remove(agent_only);
        }
        assert_eq!(Value::Object(merged), image);
    }

    #[test]
    fn rendering_sorts_keys_at_every_level() {
        let text = render(&settings(json!({"zzz": {"b": 1, "a": 2}, "aaa": 1}))).unwrap();
        let position = |needle: &str| text.find(needle).unwrap();
        assert!(position("\"aaa\"") < position("\"cgroup-parent\""));
        assert!(position("\"storage-driver\"") < position("\"zzz\""));
        assert!(position("\"a\"") < position("\"b\""));
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn change_classification() {
        let base = json!({"registry-mirrors": ["https://a.example"], "debug": false});
        let cases = [
            (base.clone(), ApplyMode::Unchanged, vec![]),
            (
                json!({"registry-mirrors": ["https://b.example"], "debug": true}),
                ApplyMode::Reload,
                vec!["debug", "registry-mirrors"],
            ),
            (
                json!({"debug": false}),
                ApplyMode::Reload,
                vec!["registry-mirrors"],
            ),
            (
                json!({"registry-mirrors": ["https://a.example"], "debug": false, "insecure-registries": ["r:5000"], "labels": ["x=y"]}),
                ApplyMode::Reload,
                vec!["insecure-registries", "labels"],
            ),
            (
                json!({"registry-mirrors": ["https://b.example"], "debug": false, "log-driver": "json-file"}),
                ApplyMode::Restart,
                vec!["log-driver", "log-opts", "registry-mirrors"],
            ),
            (
                json!({"registry-mirrors": ["https://a.example"], "debug": false, "features": {"buildkit": false}}),
                ApplyMode::Restart,
                vec!["features"],
            ),
            (
                json!({"registry-mirrors": ["https://a.example"], "debug": false, "storage-driver": "overlay2"}),
                ApplyMode::Unchanged,
                vec![],
            ),
            (
                json!({"registry-mirrors": ["https://a.example"], "debug": false, "mtu": 1400}),
                ApplyMode::Restart,
                vec!["mtu"],
            ),
        ];
        let old = settings(base);
        for (new, mode, changed) in cases {
            let change = classify(&old, &settings(new.clone())).unwrap();
            assert_eq!(change.mode, mode, "{new}");
            assert_eq!(change.changed, changed, "{new}");
        }
        let invalid_old = settings(json!({"hosts": ["tcp://0.0.0.0:2375"]}));
        let change = classify(&invalid_old, &DaemonSettings::default()).unwrap();
        assert_eq!(change.mode, ApplyMode::Restart);
        assert!(classify(&old, &invalid_old).is_err());
    }
}

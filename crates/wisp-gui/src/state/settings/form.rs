//! The edited settings: what the page shows, checked with wisp-core's parsers and
//! `Config::validate`, so the page rejects exactly what wispd would reject.

use std::collections::BTreeMap;

use wisp_agent_proto::daemon::{DEFAULT_FIREWALL_BACKEND, FirewallBackend};
use wisp_core::{
    ByteSize, Config,
    config::{ConfigError, EngineTransport, FileEvents, Theme, UpdateChannel},
    duration,
    resources::{ReclaimMode, ResourcesError, SizeLimit},
};

use super::{
    daemon::{self, DaemonErrors, DaemonRow},
    field::{Choices, Field},
};

#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    Toggle(Field, bool),
    Text(Field, String),
    Choice(Field, usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub start_at_login: bool,
    pub theme: Theme,
    pub telemetry: bool,
    pub notifications: bool,
    pub tray: bool,
    pub notify_idle_stop: bool,
    pub update_check: bool,
    pub update_channel: UpdateChannel,
    pub lazy_start: bool,
    pub engine_at_login: bool,
    pub keep_running: bool,
    pub idle_timeout: String,
    pub start_timeout: String,
    pub transport: EngineTransport,
    pub memory_max: String,
    pub memory_high: String,
    pub swap_max: String,
    pub cpus: String,
    pub reclaim: ReclaimMode,
    pub manage_context: bool,
    pub default_pipe: bool,
    pub host_internal: bool,
    pub file_events: bool,
    pub daemon: Vec<DaemonRow>,
    /// `firewall-backend` as loaded, so choosing that backend again restores it exactly.
    pub saved_firewall: Option<FirewallBackend>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormErrors {
    pub fields: BTreeMap<Field, String>,
    pub daemon: DaemonErrors,
    /// A check wisp-core added that the page cannot place on a field.
    pub general: Option<String>,
}

impl FormErrors {
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.daemon.is_empty() && self.general.is_none()
    }

    pub fn field(&self, field: Field) -> Option<&str> {
        self.fields.get(&field).map(String::as_str)
    }

    pub fn count(&self) -> usize {
        self.fields.len()
            + self.daemon.rows.iter().flatten().count()
            + usize::from(self.daemon.table.is_some())
            + usize::from(self.general.is_some())
    }

    fn set(&mut self, field: Field, message: impl Into<String>) {
        self.fields.entry(field).or_insert_with(|| message.into());
    }

    fn attribute(&mut self, error: &ConfigError, config: &Config, rows: &[DaemonRow]) {
        match error {
            ConfigError::Resources(resources) => {
                self.set(resources_field(resources), resources.to_string());
            }
            ConfigError::Daemon(daemon) => daemon::attribute(rows, daemon, &mut self.daemon),
            other if engine_only(config).validate().is_err() => {
                self.set(Field::StartTimeout, other.to_string());
            }
            other => self.general = Some(other.to_string()),
        }
    }
}

/// The defaults with this `[engine]`: when that fails, `[engine]` is what is wrong, and
/// `start_timeout` is its only checked value.
fn engine_only(config: &Config) -> Config {
    Config {
        engine: config.engine.clone(),
        ..Config::default()
    }
}

fn resources_field(error: &ResourcesError) -> Field {
    match error {
        ResourcesError::MemoryMaxBelowFloor { .. } => Field::MemoryMax,
        ResourcesError::MemoryHighAboveMax { .. } | ResourcesError::MemoryHighWithoutSwap => {
            Field::MemoryHigh
        }
        ResourcesError::InvalidCpus(_) | ResourcesError::CpusBelowFloor(_) => Field::Cpus,
    }
}

fn optional<T>(
    text: &str,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let text = text.trim();
    if text.is_empty() {
        Ok(None)
    } else {
        parse(text).map(Some)
    }
}

fn size_limit(text: &str) -> Result<Option<SizeLimit>, String> {
    optional(text, |text| {
        text.parse()
            .map_err(|e: wisp_core::size::ParseSizeError| e.to_string())
    })
}

fn size(text: &str) -> Result<Option<ByteSize>, String> {
    optional(text, |text| {
        text.parse()
            .map_err(|e: wisp_core::size::ParseSizeError| e.to_string())
    })
}

fn cpus(text: &str) -> Result<Option<f32>, String> {
    optional(text, |text| {
        text.parse()
            .map_err(|_| format!("invalid number of CPUs {text:?}: use a number such as 2 or 1.5"))
    })
}

fn limit_text(limit: Option<SizeLimit>) -> String {
    limit.map(SizeLimit::exact).unwrap_or_default()
}

impl Draft {
    pub fn from_config(config: &Config) -> Self {
        let resources = &config.resources;
        Self {
            start_at_login: config.general.start_at_login,
            theme: config.ui.theme,
            telemetry: config.general.telemetry,
            notifications: config.general.notifications,
            tray: config.ui.tray,
            notify_idle_stop: config.ui.notify_idle_stop,
            update_check: config.updates.check,
            update_channel: config.updates.channel,
            lazy_start: config.engine.lazy_start,
            engine_at_login: config.engine.start_at_login,
            keep_running: config.engine.keep_running_with_restart_policies,
            idle_timeout: duration::format(config.engine.idle_timeout),
            start_timeout: duration::format(config.engine.start_timeout),
            transport: config.engine.transport,
            memory_max: limit_text(resources.memory_max),
            memory_high: resources
                .memory_high
                .map(ByteSize::exact)
                .unwrap_or_default(),
            swap_max: limit_text(resources.swap_max),
            cpus: resources
                .cpus
                .map(|cpus| cpus.to_string())
                .unwrap_or_default(),
            reclaim: resources.reclaim,
            manage_context: config.docker.manage_context,
            default_pipe: config.docker.serve_default_pipe,
            host_internal: config.docker.inject_host_docker_internal,
            file_events: config.mounts.file_events == FileEvents::Auto,
            daemon: daemon::rows(&config.docker.daemon),
            saved_firewall: config.docker.daemon.firewall_backend,
        }
    }

    pub fn firewall_backend(&self) -> FirewallBackend {
        daemon::firewall_backend(&self.daemon)
    }

    /// The default backend drops the key, so switching back leaves no override behind.
    fn choose_firewall(&mut self, backend: FirewallBackend) {
        let saved = self.saved_firewall;
        let target = if backend == saved.unwrap_or(DEFAULT_FIREWALL_BACKEND) {
            saved
        } else if backend == DEFAULT_FIREWALL_BACKEND {
            None
        } else {
            Some(backend)
        };
        daemon::set_firewall_backend(&mut self.daemon, target);
    }

    /// The values edited since `since`, on top of `onto`; every other value comes from `onto`.
    pub fn rebase(&self, since: &Self, onto: &Self) -> Self {
        let mut draft = onto.clone();
        macro_rules! keep_edited {
            ($($name:ident),+ $(,)?) => {
                let Self { $($name: _),+ } = self;
                $(
                    if self.$name != since.$name {
                        draft.$name = self.$name.clone();
                    }
                )+
            };
        }
        keep_edited!(
            start_at_login,
            theme,
            telemetry,
            notifications,
            tray,
            notify_idle_stop,
            update_check,
            update_channel,
            lazy_start,
            engine_at_login,
            keep_running,
            idle_timeout,
            start_timeout,
            transport,
            memory_max,
            memory_high,
            swap_max,
            cpus,
            reclaim,
            manage_context,
            default_pipe,
            host_internal,
            file_events,
            daemon,
            saved_firewall,
        );
        draft
    }

    /// Applies one edit; `false` when the edit does not fit the field.
    pub fn edit(&mut self, edit: Edit) -> bool {
        match edit {
            Edit::Toggle(field, on) => match self.flag(field) {
                Some(flag) => {
                    *flag = on;
                    true
                }
                None => false,
            },
            Edit::Text(field, text) => match self.text(field) {
                Some(slot) => {
                    *slot = text;
                    true
                }
                None => false,
            },
            Edit::Choice(field, index) => self.choose(field, index),
        }
    }

    fn flag(&mut self, field: Field) -> Option<&mut bool> {
        Some(match field {
            Field::StartAtLogin => &mut self.start_at_login,
            Field::Telemetry => &mut self.telemetry,
            Field::Notifications => &mut self.notifications,
            Field::Tray => &mut self.tray,
            Field::NotifyIdleStop => &mut self.notify_idle_stop,
            Field::UpdateCheck => &mut self.update_check,
            Field::LazyStart => &mut self.lazy_start,
            Field::EngineAtLogin => &mut self.engine_at_login,
            Field::KeepRunning => &mut self.keep_running,
            Field::ManageContext => &mut self.manage_context,
            Field::DefaultPipe => &mut self.default_pipe,
            Field::HostInternal => &mut self.host_internal,
            Field::FileEvents => &mut self.file_events,
            _ => return None,
        })
    }

    fn text(&mut self, field: Field) -> Option<&mut String> {
        Some(match field {
            Field::IdleTimeout => &mut self.idle_timeout,
            Field::StartTimeout => &mut self.start_timeout,
            Field::MemoryMax => &mut self.memory_max,
            Field::MemoryHigh => &mut self.memory_high,
            Field::SwapMax => &mut self.swap_max,
            Field::Cpus => &mut self.cpus,
            _ => return None,
        })
    }

    fn choose(&mut self, field: Field, index: usize) -> bool {
        fn set<T: Choices>(slot: &mut T, index: usize) -> bool {
            T::from_index(index).map(|value| *slot = value).is_some()
        }
        match field {
            Field::Theme => set(&mut self.theme, index),
            Field::UpdateChannel => set(&mut self.update_channel, index),
            Field::Transport => set(&mut self.transport, index),
            Field::Reclaim => set(&mut self.reclaim, index),
            Field::FirewallBackend => FirewallBackend::from_index(index)
                .map(|backend| self.choose_firewall(backend))
                .is_some(),
            _ => false,
        }
    }

    /// The config to save: `base` with every edited value, or what is wrong with them.
    pub fn build(&self, base: &Config) -> Result<Config, FormErrors> {
        let (config, errors) = self.assemble(base);
        if errors.is_empty() {
            Ok(config)
        } else {
            Err(errors)
        }
    }

    /// `base` with every edited value that parses, validated as a whole, and the errors.
    pub fn assemble(&self, base: &Config) -> (Config, FormErrors) {
        let mut errors = FormErrors::default();
        let mut config = base.clone();
        config.general.start_at_login = self.start_at_login;
        config.general.telemetry = self.telemetry;
        config.general.notifications = self.notifications;
        config.ui.theme = self.theme;
        config.ui.tray = self.tray;
        config.ui.notify_idle_stop = self.notify_idle_stop;
        config.updates.check = self.update_check;
        config.updates.channel = self.update_channel;
        config.engine.lazy_start = self.lazy_start;
        config.engine.start_at_login = self.engine_at_login;
        config.engine.keep_running_with_restart_policies = self.keep_running;
        config.engine.transport = self.transport;
        config.resources.reclaim = self.reclaim;
        config.docker.manage_context = self.manage_context;
        config.docker.serve_default_pipe = self.default_pipe;
        config.docker.inject_host_docker_internal = self.host_internal;
        config.mounts.file_events = if self.file_events {
            FileEvents::Auto
        } else {
            FileEvents::Off
        };

        let mut parsed = |field: Field, result: Result<(), String>| {
            if let Err(message) = result {
                errors.set(field, message);
            }
        };
        let text_duration = |text: &str| duration::parse(text).map_err(|e| e.to_string());
        parsed(
            Field::IdleTimeout,
            text_duration(&self.idle_timeout).map(|d| config.engine.idle_timeout = d),
        );
        parsed(
            Field::StartTimeout,
            text_duration(&self.start_timeout).map(|d| config.engine.start_timeout = d),
        );
        parsed(
            Field::MemoryMax,
            size_limit(&self.memory_max).map(|v| config.resources.memory_max = v),
        );
        parsed(
            Field::MemoryHigh,
            size(&self.memory_high).map(|v| config.resources.memory_high = v),
        );
        parsed(
            Field::SwapMax,
            size_limit(&self.swap_max).map(|v| config.resources.swap_max = v),
        );
        parsed(
            Field::Cpus,
            cpus(&self.cpus).map(|v| config.resources.cpus = v),
        );
        match daemon::settings(&self.daemon) {
            Ok(settings) => config.docker.daemon = settings,
            Err(daemon) => errors.daemon = daemon,
        }

        if let Err(error) = config.validate() {
            errors.attribute(&error, &config, &self.daemon);
        }
        (config, errors)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn text(field: Field, value: &str) -> Edit {
        Edit::Text(field, value.to_owned())
    }

    #[test]
    fn defaults_round_trip_unchanged() {
        let config = Config::default();
        let draft = Draft::from_config(&config);
        assert_eq!(draft.idle_timeout, "5m");
        assert_eq!(draft.memory_max, "");
        assert_eq!(draft.build(&config), Ok(config));
    }

    #[test]
    fn edits_reach_the_config() {
        let base = Config::default();
        let mut draft = Draft::from_config(&base);
        assert!(draft.edit(Edit::Toggle(Field::LazyStart, false)));
        assert!(draft.edit(text(Field::IdleTimeout, "1h 30m")));
        assert!(draft.edit(text(Field::MemoryMax, "4G")));
        assert!(draft.edit(text(Field::Cpus, "1.5")));
        assert!(draft.edit(Edit::Choice(Field::Theme, 2)));
        assert!(!draft.edit(Edit::Choice(Field::Theme, 7)));
        assert!(!draft.edit(Edit::Toggle(Field::Cpus, true)));
        let config = draft.build(&base).unwrap();
        assert!(!config.engine.lazy_start);
        assert_eq!(config.engine.idle_timeout, Duration::from_secs(5400));
        assert_eq!(
            config.resources.memory_max,
            Some(SizeLimit::Bytes(ByteSize::gib(4))),
        );
        assert_eq!(config.resources.cpus, Some(1.5));
        assert_eq!(config.ui.theme, Theme::Dark);
    }

    #[test]
    fn the_file_events_switch_turns_the_bridge_off_and_on() {
        let base = Config::default();
        let mut draft = Draft::from_config(&base);
        assert!(draft.file_events);
        assert!(draft.edit(Edit::Toggle(Field::FileEvents, false)));
        let off = draft.build(&base).unwrap();
        assert_eq!(off.mounts.file_events, FileEvents::Off);
        assert!(!Draft::from_config(&off).file_events);
        draft.edit(Edit::Toggle(Field::FileEvents, true));
        assert_eq!(
            draft.build(&off).unwrap().mounts.file_events,
            FileEvents::Auto,
        );
    }

    #[test]
    fn the_firewall_choice_writes_and_removes_the_override() {
        let base = Config::default();
        let mut draft = Draft::from_config(&base);
        assert_eq!(draft.firewall_backend(), FirewallBackend::Iptables);
        assert!(draft.edit(Edit::Choice(Field::FirewallBackend, 1)));
        assert!(!draft.edit(Edit::Choice(Field::FirewallBackend, 2)));
        let nftables = draft.build(&base).unwrap();
        assert_eq!(
            nftables.docker.daemon.firewall_backend,
            Some(FirewallBackend::Nftables),
        );

        let mut back = Draft::from_config(&nftables);
        assert_eq!(back.firewall_backend(), FirewallBackend::Nftables);
        back.edit(Edit::Choice(Field::FirewallBackend, 0));
        assert_eq!(back.build(&nftables).unwrap(), base);
        assert!(back.daemon.is_empty());
    }

    #[test]
    fn a_hand_written_backend_survives_switching_back_and_forth() {
        let mut base = Config::default();
        base.docker.daemon.firewall_backend = Some(FirewallBackend::Iptables);
        base.docker.daemon.debug = Some(true);
        let mut draft = Draft::from_config(&base);
        draft.edit(Edit::Choice(Field::FirewallBackend, 1));
        draft.edit(Edit::Choice(Field::FirewallBackend, 0));
        assert_eq!(draft.build(&base).unwrap(), base);

        let mut set = base.clone();
        set.docker.daemon.firewall_backend = Some(FirewallBackend::Nftables);
        let mut draft = Draft::from_config(&set);
        draft.edit(Edit::Choice(Field::FirewallBackend, 0));
        let config = draft.build(&set).unwrap();
        assert_eq!(config.docker.daemon.firewall_backend, None);
        assert_eq!(config.docker.daemon.debug, Some(true));
    }

    #[test]
    fn the_window_geometry_survives_a_save() {
        let mut base = Config::default();
        base.ui.window = Some(wisp_core::config::WindowGeometry {
            x: 1,
            y: 2,
            width: 900,
            height: 600,
        });
        let mut draft = Draft::from_config(&base);
        draft.edit(Edit::Toggle(Field::Tray, false));
        assert_eq!(draft.build(&base).unwrap().ui.window, base.ui.window);
    }

    #[test]
    fn parse_errors_and_core_checks_land_on_their_fields() {
        let base = Config::default();
        let mut draft = Draft::from_config(&base);
        draft.edit(text(Field::IdleTimeout, "soon"));
        draft.edit(text(Field::MemoryMax, "100MiB"));
        draft.edit(text(Field::Cpus, "two"));
        let errors = draft.build(&base).unwrap_err();
        assert!(
            errors
                .field(Field::IdleTimeout)
                .unwrap()
                .contains("invalid duration"),
        );
        assert!(
            errors
                .field(Field::Cpus)
                .unwrap()
                .contains("invalid number of CPUs"),
        );
        assert!(
            errors
                .field(Field::MemoryMax)
                .unwrap()
                .contains("at least 512MiB"),
        );
        assert_eq!(errors.count(), 3);

        let mut draft = Draft::from_config(&base);
        draft.edit(text(Field::MemoryHigh, "1GiB"));
        let errors = draft.build(&base).unwrap_err();
        assert!(
            errors
                .field(Field::MemoryHigh)
                .unwrap()
                .contains("swap_max"),
        );
        draft.edit(text(Field::SwapMax, "1GiB"));
        assert!(draft.build(&base).is_ok());

        let mut draft = Draft::from_config(&base);
        draft.edit(text(Field::Cpus, "0.25"));
        assert!(draft.build(&base).unwrap_err().field(Field::Cpus).is_some());

        let mut draft = Draft::from_config(&base);
        draft.edit(text(Field::StartTimeout, "2s"));
        let errors = draft.build(&base).unwrap_err();
        assert!(
            errors
                .field(Field::StartTimeout)
                .unwrap()
                .contains("at least 5s"),
        );
    }

    #[test]
    fn owned_daemon_keys_are_rejected_on_their_row() {
        let base = Config::default();
        let mut draft = Draft::from_config(&base);
        draft.daemon.push(DaemonRow {
            key: "data-root".to_owned(),
            value: "/mnt/c/docker".to_owned(),
        });
        let errors = draft.build(&base).unwrap_err();
        assert!(
            errors
                .daemon
                .row(0)
                .unwrap()
                .contains("`data-root` is set by Wisp"),
        );
        assert!(errors.fields.is_empty());
    }

    #[test]
    fn empty_optional_limits_mean_the_defaults() {
        let mut base = Config::default();
        base.resources.memory_max = Some(SizeLimit::Unlimited);
        base.resources.cpus = Some(2.0);
        let mut draft = Draft::from_config(&base);
        assert_eq!(draft.memory_max, "unlimited");
        draft.edit(text(Field::MemoryMax, " "));
        draft.edit(text(Field::Cpus, ""));
        let config = draft.build(&base).unwrap();
        assert_eq!(config.resources.memory_max, None);
        assert_eq!(config.resources.cpus, None);
    }
}

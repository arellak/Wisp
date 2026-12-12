use wisp_agent_proto::daemon::{DaemonSettings, FirewallBackend};
use wisp_core::{
    Config,
    config::{EngineTransport, Theme, UpdateChannel},
    resources::ReclaimMode,
};

/// One setting of the Settings page, in page order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    StartAtLogin,
    Theme,
    Telemetry,
    Notifications,
    Tray,
    NotifyIdleStop,
    UpdateCheck,
    UpdateChannel,
    LazyStart,
    EngineAtLogin,
    KeepRunning,
    IdleTimeout,
    StartTimeout,
    Transport,
    MemoryMax,
    MemoryHigh,
    SwapMax,
    Cpus,
    Reclaim,
    ManageContext,
    DefaultPipe,
    HostInternal,
    FileEvents,
    FirewallBackend,
    Daemon,
}

/// How a saved change reaches the running system, from docs/config.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Apply {
    Live,
    /// dockerd re-reads `daemon.json` on SIGHUP; containers keep running.
    Reload,
    /// Sent to the engine when it starts.
    EngineStart,
    /// Read by wispd when it starts.
    DaemonStart,
}

impl Field {
    pub const ALL: [Self; 25] = [
        Self::StartAtLogin,
        Self::Theme,
        Self::Telemetry,
        Self::Notifications,
        Self::Tray,
        Self::NotifyIdleStop,
        Self::UpdateCheck,
        Self::UpdateChannel,
        Self::LazyStart,
        Self::EngineAtLogin,
        Self::KeepRunning,
        Self::IdleTimeout,
        Self::StartTimeout,
        Self::Transport,
        Self::MemoryMax,
        Self::MemoryHigh,
        Self::SwapMax,
        Self::Cpus,
        Self::Reclaim,
        Self::ManageContext,
        Self::DefaultPipe,
        Self::HostInternal,
        Self::FileEvents,
        Self::FirewallBackend,
        Self::Daemon,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::StartAtLogin => "Start at login",
            Self::Theme => "Theme",
            Self::Telemetry => "Performance telemetry",
            Self::Notifications => "Notifications",
            Self::Tray => "Tray icon",
            Self::NotifyIdleStop => "Idle stop notice",
            Self::UpdateCheck => "Check for updates",
            Self::UpdateChannel => "Update channel",
            Self::LazyStart => "Start on demand",
            Self::EngineAtLogin => "Start the engine at login",
            Self::KeepRunning => "Bring back restart-policy containers",
            Self::IdleTimeout => "Idle shutdown",
            Self::StartTimeout => "Start timeout",
            Self::Transport => "Transport",
            Self::MemoryMax => "Memory limit",
            Self::MemoryHigh => "Soft memory limit",
            Self::SwapMax => "Swap",
            Self::Cpus => "CPU limit",
            Self::Reclaim => "Memory reclaim",
            Self::ManageContext => "Docker context",
            Self::DefaultPipe => "Default Docker pipe",
            Self::HostInternal => "host.docker.internal",
            Self::FileEvents => "File change events",
            Self::FirewallBackend => "Firewall backend",
            Self::Daemon => "daemon.json",
        }
    }

    /// The fixed apply mode. `Daemon` depends on the keys that change; see
    /// [`super::verdict`].
    pub fn apply(self) -> Apply {
        match self {
            Self::Tray | Self::EngineAtLogin | Self::KeepRunning => Apply::DaemonStart,
            Self::ManageContext | Self::DefaultPipe => Apply::DaemonStart,
            Self::Transport | Self::FirewallBackend | Self::Daemon => Apply::EngineStart,
            Self::StartAtLogin
            | Self::Theme
            | Self::Telemetry
            | Self::Notifications
            | Self::NotifyIdleStop
            | Self::UpdateCheck
            | Self::UpdateChannel
            | Self::LazyStart
            | Self::IdleTimeout
            | Self::StartTimeout
            | Self::MemoryMax
            | Self::MemoryHigh
            | Self::SwapMax
            | Self::Cpus
            | Self::Reclaim
            | Self::HostInternal
            | Self::FileEvents => Apply::Live,
        }
    }

    pub fn differs(self, a: &Config, b: &Config) -> bool {
        match self {
            Self::StartAtLogin => a.general.start_at_login != b.general.start_at_login,
            Self::Theme => a.ui.theme != b.ui.theme,
            Self::Telemetry => a.general.telemetry != b.general.telemetry,
            Self::Notifications => a.general.notifications != b.general.notifications,
            Self::Tray => a.ui.tray != b.ui.tray,
            Self::NotifyIdleStop => a.ui.notify_idle_stop != b.ui.notify_idle_stop,
            Self::UpdateCheck => a.updates.check != b.updates.check,
            Self::UpdateChannel => a.updates.channel != b.updates.channel,
            Self::LazyStart => a.engine.lazy_start != b.engine.lazy_start,
            Self::EngineAtLogin => a.engine.start_at_login != b.engine.start_at_login,
            Self::KeepRunning => {
                a.engine.keep_running_with_restart_policies
                    != b.engine.keep_running_with_restart_policies
            }
            Self::IdleTimeout => a.engine.idle_timeout != b.engine.idle_timeout,
            Self::StartTimeout => a.engine.start_timeout != b.engine.start_timeout,
            Self::Transport => a.engine.transport != b.engine.transport,
            Self::MemoryMax => a.resources.memory_max != b.resources.memory_max,
            Self::MemoryHigh => a.resources.memory_high != b.resources.memory_high,
            Self::SwapMax => a.resources.swap_max != b.resources.swap_max,
            Self::Cpus => a.resources.cpus != b.resources.cpus,
            Self::Reclaim => a.resources.reclaim != b.resources.reclaim,
            Self::ManageContext => a.docker.manage_context != b.docker.manage_context,
            Self::DefaultPipe => a.docker.serve_default_pipe != b.docker.serve_default_pipe,
            Self::HostInternal => {
                a.docker.inject_host_docker_internal != b.docker.inject_host_docker_internal
            }
            Self::FileEvents => a.mounts.file_events != b.mounts.file_events,
            Self::FirewallBackend => {
                a.docker.daemon.firewall_backend() != b.docker.daemon.firewall_backend()
            }
            Self::Daemon => {
                without_firewall(&a.docker.daemon) != without_firewall(&b.docker.daemon)
            }
        }
    }

    /// Sets this setting in `to` to its value in `from`.
    pub fn copy(self, from: &Config, to: &mut Config) {
        match self {
            Self::StartAtLogin => to.general.start_at_login = from.general.start_at_login,
            Self::Theme => to.ui.theme = from.ui.theme,
            Self::Telemetry => to.general.telemetry = from.general.telemetry,
            Self::Notifications => to.general.notifications = from.general.notifications,
            Self::Tray => to.ui.tray = from.ui.tray,
            Self::NotifyIdleStop => to.ui.notify_idle_stop = from.ui.notify_idle_stop,
            Self::UpdateCheck => to.updates.check = from.updates.check,
            Self::UpdateChannel => to.updates.channel = from.updates.channel,
            Self::LazyStart => to.engine.lazy_start = from.engine.lazy_start,
            Self::EngineAtLogin => to.engine.start_at_login = from.engine.start_at_login,
            Self::KeepRunning => {
                to.engine.keep_running_with_restart_policies =
                    from.engine.keep_running_with_restart_policies;
            }
            Self::IdleTimeout => to.engine.idle_timeout = from.engine.idle_timeout,
            Self::StartTimeout => to.engine.start_timeout = from.engine.start_timeout,
            Self::Transport => to.engine.transport = from.engine.transport,
            Self::MemoryMax => to.resources.memory_max = from.resources.memory_max,
            Self::MemoryHigh => to.resources.memory_high = from.resources.memory_high,
            Self::SwapMax => to.resources.swap_max = from.resources.swap_max,
            Self::Cpus => to.resources.cpus = from.resources.cpus,
            Self::Reclaim => to.resources.reclaim = from.resources.reclaim,
            Self::ManageContext => to.docker.manage_context = from.docker.manage_context,
            Self::DefaultPipe => to.docker.serve_default_pipe = from.docker.serve_default_pipe,
            Self::HostInternal => {
                to.docker.inject_host_docker_internal = from.docker.inject_host_docker_internal;
            }
            Self::FileEvents => to.mounts.file_events = from.mounts.file_events,
            Self::FirewallBackend => {
                to.docker.daemon.firewall_backend = from.docker.daemon.firewall_backend;
            }
            Self::Daemon => {
                to.docker.daemon = DaemonSettings {
                    firewall_backend: to.docker.daemon.firewall_backend,
                    ..from.docker.daemon.clone()
                };
            }
        }
    }
}

/// `edited`, made from `base`, replayed onto `current`: the settings edited since `base` take
/// their edited values, every other one keeps what `current` has.
pub fn rebase(base: &Config, edited: &Config, current: &Config) -> Config {
    let mut config = current.clone();
    for field in Field::ALL {
        if field.differs(base, edited) {
            field.copy(edited, &mut config);
        }
    }
    config
}

/// The firewall backend has its own setting; the daemon.json field covers the other keys.
fn without_firewall(daemon: &DaemonSettings) -> DaemonSettings {
    DaemonSettings {
        firewall_backend: None,
        ..daemon.clone()
    }
}

/// The options of a choice setting, in the order the page shows them.
pub trait Choices: Copy + PartialEq + 'static {
    const OPTIONS: &'static [Self];

    fn index(self) -> usize {
        Self::OPTIONS
            .iter()
            .position(|option| *option == self)
            .unwrap_or_default()
    }

    fn from_index(index: usize) -> Option<Self> {
        Self::OPTIONS.get(index).copied()
    }
}

impl Choices for Theme {
    const OPTIONS: &'static [Self] = &[Self::System, Self::Light, Self::Dark];
}

impl Choices for UpdateChannel {
    const OPTIONS: &'static [Self] = &[Self::Stable, Self::Beta];
}

impl Choices for EngineTransport {
    const OPTIONS: &'static [Self] = &[Self::Auto, Self::Hvsocket, Self::Stdio];
}

impl Choices for ReclaimMode {
    const OPTIONS: &'static [Self] = &[Self::Off, Self::Gentle, Self::Aggressive];
}

impl Choices for FirewallBackend {
    const OPTIONS: &'static [Self] = &[Self::Iptables, Self::Nftables];
}

#[cfg(test)]
mod tests {
    use wisp_core::config::FileEvents;

    use super::*;

    #[test]
    fn every_field_detects_its_own_change() {
        let base = Config::default();
        let mut changed = base.clone();
        changed.general.start_at_login = true;
        changed.ui.theme = Theme::Dark;
        changed.general.telemetry = false;
        changed.general.notifications = false;
        changed.ui.tray = false;
        changed.ui.notify_idle_stop = true;
        changed.updates.check = false;
        changed.updates.channel = UpdateChannel::Beta;
        changed.engine.lazy_start = false;
        changed.engine.start_at_login = true;
        changed.engine.keep_running_with_restart_policies = false;
        changed.engine.idle_timeout = std::time::Duration::from_secs(1);
        changed.engine.start_timeout = std::time::Duration::from_secs(10);
        changed.engine.transport = EngineTransport::Stdio;
        changed.resources.memory_max = Some("4GiB".parse().unwrap());
        changed.resources.memory_high = Some("1GiB".parse().unwrap());
        changed.resources.swap_max = Some("1GiB".parse().unwrap());
        changed.resources.cpus = Some(2.0);
        changed.resources.reclaim = ReclaimMode::Off;
        changed.docker.manage_context = false;
        changed.docker.serve_default_pipe = true;
        changed.docker.inject_host_docker_internal = false;
        changed.mounts.file_events = FileEvents::Off;
        changed.docker.daemon.debug = Some(true);
        changed.docker.daemon.firewall_backend = Some(FirewallBackend::Nftables);
        for field in Field::ALL {
            assert!(field.differs(&base, &changed), "{field:?}");
            assert!(!field.differs(&base, &base), "{field:?}");
        }
    }

    #[test]
    fn every_field_copies_its_own_value() {
        let base = Config::default();
        let mut changed = base.clone();
        changed.general.start_at_login = true;
        changed.ui.theme = Theme::Dark;
        changed.general.telemetry = false;
        changed.general.notifications = false;
        changed.ui.tray = false;
        changed.ui.notify_idle_stop = true;
        changed.updates.check = false;
        changed.updates.channel = UpdateChannel::Beta;
        changed.engine.lazy_start = false;
        changed.engine.start_at_login = true;
        changed.engine.keep_running_with_restart_policies = false;
        changed.engine.idle_timeout = std::time::Duration::from_secs(1);
        changed.engine.start_timeout = std::time::Duration::from_secs(10);
        changed.engine.transport = EngineTransport::Stdio;
        changed.resources.memory_max = Some("4GiB".parse().unwrap());
        changed.resources.memory_high = Some("1GiB".parse().unwrap());
        changed.resources.swap_max = Some("1GiB".parse().unwrap());
        changed.resources.cpus = Some(2.0);
        changed.resources.reclaim = ReclaimMode::Off;
        changed.docker.manage_context = false;
        changed.docker.serve_default_pipe = true;
        changed.docker.inject_host_docker_internal = false;
        changed.mounts.file_events = FileEvents::Off;
        changed.docker.daemon.debug = Some(true);
        for field in Field::ALL {
            let mut copy = base.clone();
            field.copy(&changed, &mut copy);
            assert!(!field.differs(&copy, &changed), "{field:?}");
            for other in Field::ALL.into_iter().filter(|other| *other != field) {
                assert!(!other.differs(&copy, &base), "{field:?} touched {other:?}");
            }
        }
    }

    #[test]
    fn a_rebase_keeps_settings_another_client_changed() {
        let base = Config::default();
        let mut edited = base.clone();
        edited.general.notifications = false;
        let mut current = base.clone();
        current.engine.idle_timeout = std::time::Duration::from_secs(25 * 60);
        current.ui.window = Some(wisp_core::config::WindowGeometry {
            x: 1,
            y: 2,
            width: 900,
            height: 600,
        });
        let saved = rebase(&base, &edited, &current);
        assert!(!saved.general.notifications);
        assert_eq!(
            saved.engine.idle_timeout,
            std::time::Duration::from_secs(25 * 60),
        );
        assert_eq!(saved.ui.window, current.ui.window);
    }

    #[test]
    fn choice_indexes_round_trip() {
        for theme in Theme::OPTIONS {
            assert_eq!(Theme::from_index(theme.index()), Some(*theme));
        }
        assert_eq!(ReclaimMode::Gentle.index(), 1);
        assert_eq!(EngineTransport::from_index(3), None);
        assert_eq!(FirewallBackend::Nftables.index(), 1);
    }

    #[test]
    fn the_firewall_backend_is_its_own_field() {
        let base = Config::default();
        let mut nftables = base.clone();
        nftables.docker.daemon.firewall_backend = Some(FirewallBackend::Nftables);
        assert!(Field::FirewallBackend.differs(&base, &nftables));
        assert!(!Field::Daemon.differs(&base, &nftables));

        let mut explicit = base.clone();
        explicit.docker.daemon.firewall_backend = Some(FirewallBackend::Iptables);
        assert!(!Field::FirewallBackend.differs(&base, &explicit));
        assert!(!Field::Daemon.differs(&base, &explicit));
    }
}

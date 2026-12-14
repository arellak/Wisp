use std::time::{Duration, Instant};

use wisp_core::{
    ByteSize, Config, EngineState,
    resources::{OomEvent, OomScope},
};
use wisp_ipc::UpdatePhase;
use wisp_platform::tray::{Notice, NoticeLevel};

#[derive(Default)]
pub(super) struct DesktopWarning {
    warned: bool,
}

impl DesktopWarning {
    pub(super) fn observe(
        &mut self,
        processes: &[wisp_platform::probe::ProcessEntry],
    ) -> Option<Notice> {
        let active = processes
            .iter()
            .any(|process| process.name.eq_ignore_ascii_case("com.docker.backend.exe"));
        let previous = std::mem::replace(&mut self.warned, active);
        (active && !previous).then(|| Notice {
            level: NoticeLevel::Warning,
            title: "Docker Desktop is also running".to_owned(),
            body: "Both backends can use memory and compete for ports. Run wisp doctor to check which engine your Docker CLI uses.".to_owned(),
        })
    }
}

#[derive(Default)]
pub(super) struct ContextWarning {
    warned: bool,
}

impl ContextWarning {
    pub(super) fn observe(&mut self, changed: bool) -> Option<Notice> {
        let previous = std::mem::replace(&mut self.warned, changed);
        (changed && !previous).then(|| Notice {
            level: NoticeLevel::Warning,
            title: "Docker context changed".to_owned(),
            body: "Docker no longer selects Wisp. Run wisp context show to check, or wisp context use wisp to switch back.".to_owned(),
        })
    }
}

/// A new offer or a failed update interrupts once; checks and downloads do not.
pub fn update_notice(
    previous: &UpdatePhase,
    next: &UpdatePhase,
    settings: NoticeSettings,
) -> Option<Notice> {
    if !settings.enabled || previous == next {
        return None;
    }
    match next {
        UpdatePhase::Available(offer) => Some(Notice {
            level: NoticeLevel::Info,
            title: format!("Wisp {} is available", offer.version),
            body: "Open Wisp to install it. It is downloaded and verified.".to_owned(),
        }),
        UpdatePhase::RollbackOffered(offer)
            if !matches!(previous, UpdatePhase::RollbackOffered(_)) =>
        {
            Some(Notice {
                level: NoticeLevel::Error,
                title: "The engine failed after the update".to_owned(),
                body: format!(
                    "Open Wisp to go back to version {}. Your images and volumes stay.",
                    offer.version,
                ),
            })
        }
        _ => None,
    }
}

/// msiexec installed `version`, but Windows replaces some files only when it restarts.
pub fn reboot_notice(version: &str, settings: NoticeSettings) -> Option<Notice> {
    settings.enabled.then(|| Notice {
        level: NoticeLevel::Warning,
        title: "Restart Windows to finish the update".to_owned(),
        body: format!(
            "Wisp {version} is installed. Some files were in use and are replaced when Windows restarts.",
        ),
    })
}

pub fn backup_failed_notice(volume: &str) -> Notice {
    Notice {
        level: NoticeLevel::Warning,
        title: "Volume backup failed".to_owned(),
        body: format!(
            "The scheduled backup of {volume} did not finish. Wisp retries in 15 minutes. Open Volumes → Backups to see why.",
        ),
    }
}

/// A start that takes at least this long gets a notification when it completes.
pub const SLOW_START: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeSettings {
    pub enabled: bool,
    pub idle_stop: bool,
}

impl From<&Config> for NoticeSettings {
    fn from(config: &Config) -> Self {
        Self {
            enabled: config.general.notifications,
            idle_stop: config.ui.notify_idle_stop,
        }
    }
}

/// Turns engine state changes into the few notifications worth interrupting for.
#[derive(Debug)]
pub struct Notifier {
    previous: EngineState,
    starting_since: Option<Instant>,
    slow_start: Duration,
}

impl Notifier {
    pub fn new(current: EngineState, now: Instant, slow_start: Duration) -> Self {
        let starting_since = (current == EngineState::Starting).then_some(now);
        Self {
            previous: current,
            starting_since,
            slow_start,
        }
    }

    pub fn on_state(
        &mut self,
        state: &EngineState,
        now: Instant,
        settings: NoticeSettings,
    ) -> Option<Notice> {
        let previous = std::mem::replace(&mut self.previous, state.clone());
        let notice = match state {
            EngineState::Starting => {
                if previous != EngineState::Starting {
                    self.starting_since = Some(now);
                }
                None
            }
            EngineState::Running => self
                .starting_since
                .take()
                .map(|since| now.saturating_duration_since(since))
                .filter(|took| *took >= self.slow_start)
                .map(|took| Notice {
                    level: NoticeLevel::Info,
                    title: "Wisp engine is running".to_owned(),
                    body: format!("Starting took {}.", seconds(took)),
                }),
            EngineState::Failed { message, .. } => {
                self.starting_since = None;
                (!matches!(previous, EngineState::Failed { .. })).then(|| Notice {
                    level: NoticeLevel::Error,
                    title: "Wisp engine failed".to_owned(),
                    body: message.clone(),
                })
            }
            EngineState::NotInstalled | EngineState::Stopped | EngineState::Stopping => {
                self.starting_since = None;
                None
            }
        };
        notice.filter(|_| settings.enabled)
    }

    pub fn on_idle_stop(idle_timeout: Duration, settings: NoticeSettings) -> Option<Notice> {
        (settings.enabled && settings.idle_stop).then(|| Notice {
            level: NoticeLevel::Info,
            title: "Wisp stopped the idle engine".to_owned(),
            body: format!(
                "Nothing used it for {}. The next Docker command starts it again.",
                wisp_core::duration::format(idle_timeout),
            ),
        })
    }
}

impl Notifier {
    pub fn on_oom(event: &OomEvent, settings: NoticeSettings) -> Option<Notice> {
        let processes = match event.kills {
            1 => "a process".to_owned(),
            kills => format!("{kills} processes"),
        };
        let body = match (event.scope, event.memory_max) {
            (OomScope::Engine, Some(max)) => format!(
                "Out of memory: the kernel stopped {processes} at the engine's limit of {} \
                 (resources.memory_max).",
                ByteSize(max),
            ),
            (OomScope::Container, _) => format!(
                "Out of memory: the kernel stopped {processes} at a container's own memory \
                 limit. The engine stayed under its limit.",
            ),
            _ => format!("Out of memory: the kernel stopped {processes} in the engine."),
        };
        settings.enabled.then(|| Notice {
            level: NoticeLevel::Warning,
            title: "A container ran out of memory".to_owned(),
            body,
        })
    }
}

fn seconds(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 120 {
        format!("{secs} s")
    } else {
        format!("{} min {} s", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use wisp_core::ErrorCode;

    use super::*;

    const ON: NoticeSettings = NoticeSettings {
        enabled: true,
        idle_stop: false,
    };

    #[test]
    fn context_warning_rearms_only_after_recovery() {
        let mut warning = ContextWarning::default();
        assert!(warning.observe(false).is_none());
        let first = warning.observe(true).unwrap();
        assert_eq!(first.level, NoticeLevel::Warning);
        assert!(first.body.contains("wisp context use wisp"));
        assert!(warning.observe(true).is_none());
        assert!(warning.observe(false).is_none());
        assert_eq!(warning.observe(true), Some(first));
    }

    #[test]
    fn desktop_warning_follows_backend_lifetime_and_ignores_the_cli() {
        let mut warning = DesktopWarning::default();
        let mut processes = [wisp_platform::probe::ProcessEntry {
            pid: 7,
            name: "docker.exe".to_owned(),
        }];
        assert!(warning.observe(&processes).is_none());
        processes[0].name = "com.docker.Backend.exe".to_owned();
        assert_eq!(
            warning.observe(&processes).unwrap().level,
            NoticeLevel::Warning,
        );
        assert!(warning.observe(&processes).is_none());
        assert!(warning.observe(&[]).is_none());
        assert!(warning.observe(&processes).is_some());
    }

    fn failed(message: &str) -> EngineState {
        EngineState::Failed {
            code: ErrorCode::EngineFailed,
            message: message.to_owned(),
        }
    }

    #[test]
    fn a_failure_is_announced_once() {
        let now = Instant::now();
        let mut notifier = Notifier::new(EngineState::Stopped, now, SLOW_START);
        assert_eq!(notifier.on_state(&EngineState::Starting, now, ON), None);
        let notice = notifier
            .on_state(&failed("dockerd exited"), now, ON)
            .unwrap();
        assert_eq!(notice.level, NoticeLevel::Error);
        assert_eq!(notice.body, "dockerd exited");
        assert_eq!(notifier.on_state(&failed("still broken"), now, ON), None);
        assert_eq!(notifier.on_state(&EngineState::Stopped, now, ON), None);
        assert!(notifier.on_state(&failed("again"), now, ON).is_some());
    }

    #[test]
    fn a_failure_present_at_startup_is_not_announced() {
        let now = Instant::now();
        let mut notifier = Notifier::new(failed("old"), now, SLOW_START);
        assert_eq!(notifier.on_state(&failed("old"), now, ON), None);
    }

    #[test]
    fn only_slow_starts_are_announced() {
        let start = Instant::now();
        let mut notifier = Notifier::new(EngineState::Stopped, start, SLOW_START);
        notifier.on_state(&EngineState::Starting, start, ON);
        assert_eq!(
            notifier.on_state(&EngineState::Running, start + Duration::from_secs(3), ON),
            None,
        );

        notifier.on_state(&EngineState::Stopped, start, ON);
        notifier.on_state(&EngineState::Starting, start, ON);
        let notice = notifier
            .on_state(&EngineState::Running, start + Duration::from_secs(42), ON)
            .unwrap();
        assert_eq!(notice.level, NoticeLevel::Info);
        assert_eq!(notice.body, "Starting took 42 s.");
        assert_eq!(
            notifier.on_state(&EngineState::Running, start + Duration::from_secs(50), ON),
            None,
            "a running engine is announced once",
        );
    }

    #[test]
    fn a_start_under_way_at_startup_counts_from_then() {
        let start = Instant::now();
        let mut notifier = Notifier::new(EngineState::Starting, start, SLOW_START);
        let notice = notifier.on_state(&EngineState::Running, start + Duration::from_secs(150), ON);
        assert_eq!(notice.unwrap().body, "Starting took 2 min 30 s.");
    }

    #[test]
    fn notifications_can_be_turned_off() {
        let now = Instant::now();
        let off = NoticeSettings {
            enabled: false,
            idle_stop: true,
        };
        let mut notifier = Notifier::new(EngineState::Running, now, SLOW_START);
        assert_eq!(notifier.on_state(&failed("x"), now, off), None);
        assert_eq!(Notifier::on_idle_stop(Duration::from_secs(300), off), None);
    }

    #[test]
    fn oom_kills_are_announced_with_the_limit() {
        let event = OomEvent {
            kills: 1,
            total: 3,
            memory_max: Some(512 << 20),
            scope: OomScope::Engine,
        };
        let notice = Notifier::on_oom(&event, ON).unwrap();
        assert_eq!(notice.level, NoticeLevel::Warning);
        assert_eq!(
            notice.body,
            "Out of memory: the kernel stopped a process at the engine's limit of 512MiB \
             (resources.memory_max).",
        );
        let container = OomEvent {
            scope: OomScope::Container,
            ..event
        };
        assert_eq!(
            Notifier::on_oom(&container, ON).unwrap().body,
            "Out of memory: the kernel stopped a process at a container's own memory limit. The \
             engine stayed under its limit.",
            "GH-308: not blamed on resources.memory_max",
        );
        let unknown = OomEvent {
            kills: 2,
            scope: OomScope::Unknown,
            ..event
        };
        assert_eq!(
            Notifier::on_oom(&unknown, ON).unwrap().body,
            "Out of memory: the kernel stopped 2 processes in the engine.",
        );
        let off = NoticeSettings {
            enabled: false,
            idle_stop: true,
        };
        assert_eq!(Notifier::on_oom(&event, off), None);
    }

    #[test]
    fn idle_stops_are_announced_only_when_asked_for() {
        let idle = Duration::from_secs(300);
        assert_eq!(Notifier::on_idle_stop(idle, ON), None);
        let notice = Notifier::on_idle_stop(
            idle,
            NoticeSettings {
                enabled: true,
                idle_stop: true,
            },
        )
        .unwrap();
        assert!(notice.body.contains("5m"), "{}", notice.body);

        let defaults = NoticeSettings::from(&Config::default());
        assert!(defaults.enabled);
        assert!(!defaults.idle_stop);
    }
}

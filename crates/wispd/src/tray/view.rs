use wisp_core::{ByteSize, EngineState, state::ApiClient};
use wisp_ipc::UpdatePhase;
use wisp_platform::tray::{CommandId, MenuEntry};

use crate::resources::EngineMemory;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    Start,
    Stop,
    Restart,
    Troubleshoot,
    Pause,
    Resume,
    Update,
    Quit,
}

impl Action {
    pub const ALL: [Self; 9] = [
        Self::Open,
        Self::Start,
        Self::Stop,
        Self::Restart,
        Self::Troubleshoot,
        Self::Pause,
        Self::Resume,
        Self::Update,
        Self::Quit,
    ];

    pub fn id(self) -> CommandId {
        match self {
            Self::Open => 1,
            Self::Start => 2,
            Self::Stop => 3,
            Self::Restart => 4,
            Self::Troubleshoot => 5,
            Self::Quit => 6,
            Self::Pause => 7,
            Self::Resume => 8,
            Self::Update => 9,
        }
    }

    pub fn from_id(id: CommandId) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open Wisp",
            Self::Start => "Start engine",
            Self::Stop => "Stop engine",
            Self::Restart => "Restart engine",
            Self::Troubleshoot => "Troubleshoot",
            Self::Quit => "Quit Wisp",
            Self::Pause => "Pause idle shutdown for 1 h",
            Self::Resume => "Resume idle shutdown",
            Self::Update => "Update Wisp…",
        }
    }

    pub fn enabled(self, state: &EngineState) -> bool {
        use EngineState as S;
        match self {
            Self::Open | Self::Troubleshoot | Self::Update | Self::Quit => true,
            Self::Pause => matches!(state, S::Running),
            Self::Resume => true,
            Self::Start => matches!(state, S::NotInstalled | S::Stopped | S::Failed { .. }),
            Self::Stop => matches!(state, S::Starting | S::Running | S::Failed { .. }),
            Self::Restart => matches!(state, S::Running | S::Failed { .. }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

impl From<&EngineState> for IconKind {
    fn from(state: &EngineState) -> Self {
        match state {
            EngineState::NotInstalled => Self::NotInstalled,
            EngineState::Stopped => Self::Stopped,
            EngineState::Starting => Self::Starting,
            EngineState::Running => Self::Running,
            EngineState::Stopping => Self::Stopping,
            EngineState::Failed { .. } => Self::Failed,
        }
    }
}

pub fn status(state: &EngineState) -> String {
    match state {
        EngineState::NotInstalled => "Engine not installed".to_owned(),
        EngineState::Stopped => "Engine stopped".to_owned(),
        EngineState::Starting => "Engine starting…".to_owned(),
        EngineState::Running => "Engine running".to_owned(),
        EngineState::Stopping => "Engine stopping…".to_owned(),
        EngineState::Failed { message, .. } => format!("Engine failed: {message}"),
    }
}

pub fn tooltip(
    state: &EngineState,
    memory: Option<EngineMemory>,
    started_by: Option<&ApiClient>,
) -> String {
    let mut text = format!("Wisp: {}", status(state));
    if *state == EngineState::Running {
        if let Some(memory) = memory {
            text.push_str(&format!(", {}", memory_text(memory)));
        }
        if let Some(client) = started_by {
            text.push_str(&format!(", started by {client}"));
        }
    }
    text
}

fn memory_text(memory: EngineMemory) -> String {
    let current = ByteSize(memory.current);
    match memory.max {
        Some(max) => format!("{current} of {} RAM incl. cache", ByteSize(max)),
        None => format!("{current} RAM incl. cache"),
    }
}

const STATUS_MENU_CHARS: usize = 60;

pub fn menu(state: &EngineState, paused: bool) -> Vec<MenuEntry> {
    let item = |action: Action| MenuEntry::Item {
        id: action.id(),
        target: None,
        label: action.label().to_owned(),
        enabled: action.enabled(state),
        default: action == Action::Open,
    };
    vec![
        MenuEntry::Label(shorten(&status(state), STATUS_MENU_CHARS)),
        MenuEntry::Separator,
        item(Action::Open),
        MenuEntry::Separator,
        item(Action::Start),
        item(Action::Stop),
        item(Action::Restart),
        item(if paused {
            Action::Resume
        } else {
            Action::Pause
        }),
        MenuEntry::Separator,
        item(Action::Troubleshoot),
        MenuEntry::Separator,
        item(Action::Quit),
    ]
}

/// The update entry, shown while an update waits for the user; it opens the app.
pub fn update_entry(phase: &UpdatePhase) -> Option<MenuEntry> {
    let label = match phase {
        UpdatePhase::Available(offer) => format!("Install Wisp {}…", offer.version),
        UpdatePhase::RollbackOffered(offer) => {
            format!("Update failed: go back to Wisp {}…", offer.version)
        }
        _ => return None,
    };
    Some(MenuEntry::Item {
        id: Action::Update.id(),
        target: None,
        label,
        enabled: true,
        default: false,
    })
}

fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use wisp_core::ErrorCode;

    use super::*;

    fn failed() -> EngineState {
        EngineState::Failed {
            code: ErrorCode::EngineStartTimeout,
            message: "dockerd did not answer within 60s".to_owned(),
        }
    }

    fn docker() -> ApiClient {
        ApiClient {
            pid: Some(7),
            exe: Some("docker.exe".to_owned()),
            parent: Some("pwsh.exe".to_owned()),
        }
    }

    fn all_states() -> [EngineState; 6] {
        [
            EngineState::NotInstalled,
            EngineState::Stopped,
            EngineState::Starting,
            EngineState::Running,
            EngineState::Stopping,
            failed(),
        ]
    }

    fn enabled(state: &EngineState) -> Vec<Action> {
        menu(state, false)
            .into_iter()
            .filter_map(|entry| match entry {
                MenuEntry::Item {
                    id, enabled: true, ..
                } => Action::from_id(id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_state_has_its_own_icon() {
        let kinds: Vec<IconKind> = all_states().iter().map(IconKind::from).collect();
        for (i, kind) in kinds.iter().enumerate() {
            assert!(!kinds[i + 1..].contains(kind), "{kind:?} is used twice");
        }
    }

    #[test]
    fn engine_actions_follow_the_state() {
        use Action::*;
        assert_eq!(
            enabled(&EngineState::NotInstalled),
            [Open, Start, Troubleshoot, Quit],
        );
        assert_eq!(
            enabled(&EngineState::Stopped),
            [Open, Start, Troubleshoot, Quit],
        );
        assert_eq!(
            enabled(&EngineState::Starting),
            [Open, Stop, Troubleshoot, Quit],
        );
        assert_eq!(
            enabled(&EngineState::Running),
            [Open, Stop, Restart, Pause, Troubleshoot, Quit],
        );
        assert_eq!(enabled(&EngineState::Stopping), [Open, Troubleshoot, Quit],);
        assert_eq!(
            enabled(&failed()),
            [Open, Start, Stop, Restart, Troubleshoot, Quit],
        );
    }

    #[test]
    fn the_menu_starts_with_the_status_and_opens_wisp_by_default() {
        for state in all_states() {
            let entries = menu(&state, false);
            assert_eq!(entries[0], MenuEntry::Label(status(&state)));
            let defaults: Vec<_> = entries
                .iter()
                .filter_map(|entry| match entry {
                    MenuEntry::Item {
                        id, default: true, ..
                    } => Action::from_id(*id),
                    _ => None,
                })
                .collect();
            assert_eq!(defaults, [Action::Open]);
        }
        assert_eq!(
            tooltip(&EngineState::Running, None, None),
            "Wisp: Engine running",
        );
        let memory = EngineMemory {
            current: 412 << 20,
            max: Some(4 << 30),
        };
        assert_eq!(
            tooltip(&EngineState::Running, Some(memory), None),
            "Wisp: Engine running, 412MiB of 4GiB RAM incl. cache",
        );
        assert_eq!(
            tooltip(
                &EngineState::Running,
                Some(EngineMemory {
                    max: None,
                    ..memory
                }),
                None,
            ),
            "Wisp: Engine running, 412MiB RAM incl. cache",
        );
        assert_eq!(
            tooltip(&EngineState::Stopping, Some(memory), Some(&docker())),
            "Wisp: Engine stopping…",
            "memory and the client are shown only while the engine runs",
        );
        assert_eq!(
            tooltip(&EngineState::Running, Some(memory), Some(&docker())),
            "Wisp: Engine running, 412MiB of 4GiB RAM incl. cache, \
             started by docker.exe (pwsh.exe)",
        );
        assert_eq!(
            tooltip(&EngineState::Running, None, Some(&ApiClient::default())),
            "Wisp: Engine running, started by unknown client",
        );
        assert_eq!(
            status(&failed()),
            "Engine failed: dockerd did not answer within 60s",
        );
    }

    #[test]
    fn paused_menu_offers_resume_even_when_the_engine_has_stopped() {
        let entries = menu(&EngineState::Stopped, true);
        assert!(entries.iter().any(|entry| matches!(entry,
            MenuEntry::Item { id, enabled: true, .. } if *id == Action::Resume.id(),
        )));
    }

    #[test]
    fn long_failures_are_shortened_in_the_menu() {
        let state = EngineState::Failed {
            code: ErrorCode::EngineFailed,
            message: "x".repeat(200),
        };
        let MenuEntry::Label(label) = &menu(&state, false)[0] else {
            panic!("the first entry is the status");
        };
        assert_eq!(label.chars().count(), STATUS_MENU_CHARS + 1);
        assert!(label.ends_with('…'));
    }

    #[test]
    fn command_ids_are_unique_and_round_trip() {
        for action in Action::ALL {
            assert_ne!(action.id(), 0, "0 is the id of the status label");
            assert_eq!(Action::from_id(action.id()), Some(action));
        }
        assert_eq!(Action::from_id(99), None);
    }
}

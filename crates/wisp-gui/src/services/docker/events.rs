use crate::state::resources::{Change, ContainerState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    Container,
    Image,
    Volume,
    Network,
}

impl EventType {
    pub const ALL: [Self; 4] = [Self::Container, Self::Image, Self::Volume, Self::Network];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Image => "image",
            Self::Volume => "volume",
            Self::Network => "network",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAction {
    Created,
    Started,
    Paused,
    Died,
    Destroyed,
    Changed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectAction {
    Created,
    Destroyed,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerEvent {
    Container { id: String, action: ContainerAction },
    Image,
    Volume { name: String, action: ObjectAction },
    Network { id: String, action: ObjectAction },
}

impl DockerEvent {
    /// Maps an `/events` message to the change it makes to the lists, or `None` when it changes
    /// nothing the GUI shows (exec, attach, mount, connect and similar).
    pub fn parse(kind: EventType, action: &str, id: &str) -> Option<Self> {
        let verb = action.split(':').next().unwrap_or_default().trim();
        match kind {
            EventType::Container => {
                let action = match verb {
                    "create" => ContainerAction::Created,
                    "start" | "restart" | "unpause" => ContainerAction::Started,
                    "pause" => ContainerAction::Paused,
                    "die" => ContainerAction::Died,
                    "destroy" => ContainerAction::Destroyed,
                    "rename" | "update" | "health_status" | "oom" => ContainerAction::Changed,
                    _ => return None,
                };
                Some(Self::Container {
                    id: id.to_owned(),
                    action,
                })
            }
            EventType::Image => matches!(
                verb,
                "pull" | "tag" | "untag" | "delete" | "import" | "load" | "create" | "prune",
            )
            .then_some(Self::Image),
            EventType::Volume => object_action(verb, &["destroy"]).map(|action| Self::Volume {
                name: id.to_owned(),
                action,
            }),
            EventType::Network => {
                object_action(verb, &["destroy", "remove"]).map(|action| Self::Network {
                    id: id.to_owned(),
                    action,
                })
            }
        }
    }
}

fn object_action(verb: &str, destroyed: &[&str]) -> Option<ObjectAction> {
    match verb {
        "create" => Some(ObjectAction::Created),
        "prune" => Some(ObjectAction::Changed),
        verb if destroyed.contains(&verb) => Some(ObjectAction::Destroyed),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    Container(String),
    Images,
    Volumes,
    Networks,
}

/// What one event does: a change applied at once, and a list to re-read for data the event lacks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    pub change: Option<Change>,
    pub refresh: Option<Refresh>,
}

pub fn plan(event: DockerEvent) -> Plan {
    match event {
        DockerEvent::Container { id, action } => {
            let state = match action {
                ContainerAction::Started => Some(ContainerState::Running),
                ContainerAction::Paused => Some(ContainerState::Paused),
                ContainerAction::Died => Some(ContainerState::Exited),
                ContainerAction::Destroyed => {
                    return Plan {
                        change: Some(Change::ContainerRemoved(id)),
                        refresh: None,
                    };
                }
                ContainerAction::Created | ContainerAction::Changed => None,
            };
            Plan {
                change: state.map(|state| Change::ContainerState {
                    id: id.clone(),
                    state,
                }),
                refresh: Some(Refresh::Container(id)),
            }
        }
        DockerEvent::Image => Plan {
            change: None,
            refresh: Some(Refresh::Images),
        },
        DockerEvent::Volume { name, action } => {
            object_plan(action, Change::VolumeRemoved(name), Refresh::Volumes)
        }
        DockerEvent::Network { id, action } => {
            object_plan(action, Change::NetworkRemoved(id), Refresh::Networks)
        }
    }
}

fn object_plan(action: ObjectAction, removed: Change, refresh: Refresh) -> Plan {
    match action {
        ObjectAction::Destroyed => Plan {
            change: Some(removed),
            refresh: None,
        },
        ObjectAction::Created | ObjectAction::Changed => Plan {
            change: None,
            refresh: Some(refresh),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_events_that_change_no_list() {
        for (kind, action) in [
            (EventType::Container, "exec_start: sh -c true"),
            (EventType::Container, "exec_die"),
            (EventType::Container, "attach"),
            (EventType::Container, "kill"),
            (EventType::Container, "stop"),
            (EventType::Image, "push"),
            (EventType::Volume, "mount"),
            (EventType::Network, "connect"),
        ] {
            assert_eq!(DockerEvent::parse(kind, action, "x"), None, "{action}");
        }
    }

    #[test]
    fn health_status_carries_a_suffix() {
        assert_eq!(
            DockerEvent::parse(EventType::Container, "health_status: healthy", "c1"),
            Some(DockerEvent::Container {
                id: "c1".to_owned(),
                action: ContainerAction::Changed,
            }),
        );
    }

    #[test]
    fn state_events_apply_at_once_and_refresh_details() {
        let event = DockerEvent::parse(EventType::Container, "die", "c1").unwrap();
        assert_eq!(
            plan(event),
            Plan {
                change: Some(Change::ContainerState {
                    id: "c1".to_owned(),
                    state: ContainerState::Exited,
                }),
                refresh: Some(Refresh::Container("c1".to_owned())),
            },
        );
    }

    #[test]
    fn an_oom_kill_rereads_the_container() {
        let event = DockerEvent::parse(EventType::Container, "oom", "c1").unwrap();
        assert_eq!(
            plan(event),
            Plan {
                change: None,
                refresh: Some(Refresh::Container("c1".to_owned())),
            },
        );
    }

    #[test]
    fn removals_need_no_refresh() {
        let event = DockerEvent::parse(EventType::Network, "destroy", "n1").unwrap();
        assert_eq!(
            plan(event),
            Plan {
                change: Some(Change::NetworkRemoved("n1".to_owned())),
                refresh: None,
            },
        );
    }
}

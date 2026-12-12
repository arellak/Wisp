//! What a saved change does to the running system: live, at the next engine or wispd start,
//! or after an engine restart. `[docker.daemon]` uses the same reload/restart classification
//! as wispd and wisp-agent.

use wisp_agent_proto::daemon::{self, ApplyMode};
use wisp_core::Config;

use super::{
    daemon::FIREWALL_BACKEND,
    field::{Apply, Field},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Outcome {
    Now,
    NextEngineStart,
    NeedsEngineRestart,
    NextDaemonStart,
}

impl Outcome {
    pub fn note(self) -> &'static str {
        match self {
            Self::Now => "Applies at once",
            Self::NextEngineStart => "Applies at the next engine start",
            Self::NeedsEngineRestart => "Needs an engine restart",
            Self::NextDaemonStart => "Applies when wispd starts again",
        }
    }
}

/// What the engine does with changes right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineContext {
    /// Running or starting: it already read its settings.
    pub active: bool,
    /// A change that needs a restart was saved and the engine has not restarted since. dockerd
    /// is not reloaded until then (wisp-agent compares with what it runs).
    pub restart_pending: bool,
}

pub fn outcome(apply: Apply, engine: EngineContext) -> Outcome {
    match apply {
        Apply::Live => Outcome::Now,
        Apply::DaemonStart => Outcome::NextDaemonStart,
        _ if !engine.active => Outcome::NextEngineStart,
        Apply::Reload if !engine.restart_pending => Outcome::Now,
        Apply::Reload | Apply::EngineStart => Outcome::NeedsEngineRestart,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub field: Field,
    pub apply: Apply,
    /// For `daemon.json`: the top-level keys whose rendered value changes.
    pub keys: Vec<String>,
}

impl Change {
    pub fn label(&self) -> String {
        if self.keys.is_empty() {
            self.field.label().to_owned()
        } else {
            format!("{} ({})", self.field.label(), self.keys.join(", "))
        }
    }
}

/// The changes from `old` to `new`, in page order.
pub fn changes(old: &Config, new: &Config) -> Vec<Change> {
    Field::ALL
        .iter()
        .filter(|field| field.differs(old, new))
        .map(|&field| {
            if field != Field::Daemon {
                return Change {
                    field,
                    apply: field.apply(),
                    keys: Vec::new(),
                };
            }
            let classified = daemon::classify(&old.docker.daemon, &new.docker.daemon);
            let (apply, keys) = match classified {
                Ok(mut change) => {
                    change.changed.retain(|key| key != FIREWALL_BACKEND);
                    match change.mode {
                        ApplyMode::Unchanged => (Apply::Live, Vec::new()),
                        ApplyMode::Reload => (Apply::Reload, change.changed),
                        ApplyMode::Restart => (Apply::EngineStart, change.changed),
                    }
                }
                Err(_) => (Apply::EngineStart, Vec::new()),
            };
            Change { field, apply, keys }
        })
        .collect()
}

/// The changes grouped by what happens to them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    pub now: Vec<String>,
    pub next_engine_start: Vec<String>,
    pub engine_restart: Vec<String>,
    pub next_daemon_start: Vec<String>,
}

impl Verdict {
    pub fn of(changes: &[Change], engine: EngineContext) -> Self {
        let mut verdict = Self::default();
        for change in changes {
            let list = match outcome(change.apply, engine) {
                Outcome::Now => &mut verdict.now,
                Outcome::NextEngineStart => &mut verdict.next_engine_start,
                Outcome::NeedsEngineRestart => &mut verdict.engine_restart,
                Outcome::NextDaemonStart => &mut verdict.next_daemon_start,
            };
            list.push(change.label());
        }
        verdict
    }

    pub fn needs_engine_restart(&self) -> bool {
        !self.engine_restart.is_empty()
    }

    /// What is still outstanding after `next` was saved on top of this verdict: the changes
    /// that wait for a restart stay listed until it happens.
    pub fn then(&self, next: &Self) -> Self {
        fn union(old: &[String], new: &[String]) -> Vec<String> {
            let mut all = old.to_vec();
            all.extend(new.iter().filter(|label| !old.contains(label)).cloned());
            all
        }
        Self {
            now: next.now.clone(),
            next_engine_start: union(&self.next_engine_start, &next.next_engine_start),
            engine_restart: union(&self.engine_restart, &next.engine_restart),
            next_daemon_start: union(&self.next_daemon_start, &next.next_daemon_start),
        }
    }

    /// One line per outcome other than "at once", for the apply bar and the banners.
    pub fn lines(&self) -> Vec<String> {
        [
            (Outcome::NeedsEngineRestart, &self.engine_restart),
            (Outcome::NextEngineStart, &self.next_engine_start),
            (Outcome::NextDaemonStart, &self.next_daemon_start),
        ]
        .into_iter()
        .filter(|(_, labels)| !labels.is_empty())
        .map(|(outcome, labels)| format!("{}: {}", outcome.note(), labels.join(", ")))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use wisp_core::config::EngineTransport;

    use super::*;

    const RUNNING: EngineContext = EngineContext {
        active: true,
        restart_pending: false,
    };
    const STOPPED: EngineContext = EngineContext {
        active: false,
        restart_pending: false,
    };

    #[test]
    fn outcomes_follow_the_engine_state() {
        assert_eq!(outcome(Apply::Live, STOPPED), Outcome::Now);
        assert_eq!(outcome(Apply::Reload, RUNNING), Outcome::Now);
        assert_eq!(outcome(Apply::Reload, STOPPED), Outcome::NextEngineStart);
        assert_eq!(
            outcome(Apply::EngineStart, RUNNING),
            Outcome::NeedsEngineRestart,
        );
        assert_eq!(
            outcome(Apply::EngineStart, STOPPED),
            Outcome::NextEngineStart,
        );
        assert_eq!(
            outcome(Apply::DaemonStart, RUNNING),
            Outcome::NextDaemonStart,
        );
        let pending = EngineContext {
            active: true,
            restart_pending: true,
        };
        assert_eq!(outcome(Apply::Reload, pending), Outcome::NeedsEngineRestart);
    }

    #[test]
    fn daemon_changes_use_the_reload_and_restart_classification() {
        let old = Config::default();
        let mut mirrors = old.clone();
        mirrors.docker.daemon.registry_mirrors = Some(vec!["https://mirror.gcr.io".to_owned()]);
        let reload = changes(&old, &mirrors);
        assert_eq!(reload.len(), 1);
        assert_eq!(reload[0].apply, Apply::Reload);
        assert_eq!(reload[0].label(), "daemon.json (registry-mirrors)");

        let mut driver = mirrors.clone();
        driver.docker.daemon.log_driver = Some("json-file".to_owned());
        let restart = changes(&mirrors, &driver);
        assert_eq!(restart[0].apply, Apply::EngineStart);
        assert_eq!(restart[0].keys, ["log-driver", "log-opts"]);
    }

    #[test]
    fn verdicts_group_changes_by_outcome() {
        let old = Config::default();
        let mut new = old.clone();
        new.engine.idle_timeout = std::time::Duration::from_secs(60);
        new.engine.transport = EngineTransport::Stdio;
        new.ui.tray = false;
        new.docker.daemon.debug = Some(true);
        let changes = changes(&old, &new);

        let running = Verdict::of(&changes, RUNNING);
        assert_eq!(running.now, ["Idle shutdown", "daemon.json (debug)"]);
        assert_eq!(running.engine_restart, ["Transport"]);
        assert_eq!(running.next_daemon_start, ["Tray icon"]);
        assert!(running.needs_engine_restart());
        assert_eq!(
            running.lines(),
            [
                "Needs an engine restart: Transport",
                "Applies when wispd starts again: Tray icon",
            ],
        );

        let stopped = Verdict::of(&changes, STOPPED);
        assert!(!stopped.needs_engine_restart());
        assert_eq!(
            stopped.next_engine_start,
            ["Transport", "daemon.json (debug)"],
        );
    }

    #[test]
    fn the_firewall_backend_needs_a_restart_and_holds_back_reloads() {
        use wisp_agent_proto::daemon::FirewallBackend;

        let old = Config::default();
        let mut new = old.clone();
        new.docker.daemon.firewall_backend = Some(FirewallBackend::Nftables);
        let alone = changes(&old, &new);
        assert_eq!(alone.len(), 1);
        assert_eq!(alone[0].field, Field::FirewallBackend);
        assert_eq!(alone[0].label(), "Firewall backend");
        assert_eq!(
            Verdict::of(&alone, RUNNING).engine_restart,
            ["Firewall backend"],
        );
        assert_eq!(
            Verdict::of(&alone, STOPPED).next_engine_start,
            ["Firewall backend"],
        );

        new.docker.daemon.debug = Some(true);
        let both = Verdict::of(&changes(&old, &new), RUNNING);
        assert_eq!(
            both.engine_restart,
            ["Firewall backend", "daemon.json (debug)"],
            "dockerd reloads nothing until it restarts with the new backend",
        );
    }

    #[test]
    fn a_later_save_keeps_what_still_waits_for_a_restart() {
        let first = Verdict {
            engine_restart: vec!["Transport".to_owned()],
            next_daemon_start: vec!["Tray icon".to_owned()],
            ..Verdict::default()
        };
        let second = Verdict {
            now: vec!["Notifications".to_owned()],
            engine_restart: vec!["Transport".to_owned(), "daemon.json (debug)".to_owned()],
            ..Verdict::default()
        };
        let outstanding = first.then(&second);
        assert_eq!(outstanding.now, ["Notifications"]);
        assert_eq!(
            outstanding.engine_restart,
            ["Transport", "daemon.json (debug)"],
        );
        assert_eq!(outstanding.next_daemon_start, ["Tray icon"]);
    }

    #[test]
    fn a_daemon_edit_that_renders_the_same_file_applies_at_once() {
        let old = Config::default();
        let mut new = old.clone();
        new.docker.daemon.storage_driver = Some("overlay2".to_owned());
        let changes = changes(&old, &new);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].apply, Apply::Live);
        assert_eq!(changes[0].label(), "daemon.json");
    }
}

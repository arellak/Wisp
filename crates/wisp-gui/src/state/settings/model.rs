//! The Settings page without Slint: the saved config, the edits, the checks and what an
//! apply did.

use wisp_core::{Config, policy::Policy};

use crate::services::ConfigChange;

use super::{
    daemon::DaemonRow,
    field::Field,
    form::{Draft, Edit, FormErrors},
    verdict::{self, Change, EngineContext, Outcome, Verdict},
};

#[derive(Debug, Clone, PartialEq)]
struct Pending {
    old: Config,
    new: Config,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsModel {
    policy: Policy,
    saved: Config,
    draft: Draft,
    engine: EngineContext,
    pending: Option<Pending>,
    rejected: Option<String>,
    applied: Verdict,
}

/// What the apply bar shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub dirty: bool,
    pub summary: String,
    pub detail: String,
    pub error: String,
    pub can_apply: bool,
    pub busy: bool,
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

impl SettingsModel {
    pub fn new(config: Config) -> Self {
        Self::with_policy(config, wisp_core::policy::current())
    }

    fn with_policy(mut config: Config, policy: Policy) -> Self {
        policy.apply(&mut config);
        Self {
            policy,
            draft: Draft::from_config(&config),
            saved: config,
            engine: EngineContext::default(),
            pending: None,
            rejected: None,
            applied: Verdict::default(),
        }
    }

    pub fn saved(&self) -> &Config {
        &self.saved
    }

    pub fn draft(&self) -> &Draft {
        &self.draft
    }

    pub fn engine(&self) -> EngineContext {
        self.engine
    }

    /// A config read from wispd. Unsaved edits stay; without any, the page shows it.
    pub fn load(&mut self, mut config: Config) {
        self.policy.apply(&mut config);
        let dirty = self.is_dirty();
        if self.draft.telemetry == self.saved.general.telemetry {
            self.draft.telemetry = config.general.telemetry;
        }
        self.saved = config;
        if !dirty {
            self.draft = Draft::from_config(&self.saved);
        }
    }

    pub fn edit(&mut self, edit: Edit) -> bool {
        match &edit {
            Edit::Toggle(Field::Telemetry, _) if self.policy.disable_telemetry => return false,
            Edit::Toggle(Field::DefaultPipe, _) if self.policy.disable_default_pipe => {
                return false;
            }
            Edit::Toggle(Field::UpdateCheck, _) if self.policy.disable_update_checks => {
                return false;
            }
            _ => {}
        }
        self.rejected = None;
        self.draft.edit(edit)
    }

    pub fn daemon_rows(&self) -> &[DaemonRow] {
        &self.draft.daemon
    }

    pub fn edit_daemon_key(&mut self, index: usize, key: String) -> bool {
        self.rejected = None;
        self.draft
            .daemon
            .get_mut(index)
            .map(|row| row.key = key)
            .is_some()
    }

    pub fn edit_daemon_value(&mut self, index: usize, value: String) -> bool {
        self.rejected = None;
        self.draft
            .daemon
            .get_mut(index)
            .map(|row| row.value = value)
            .is_some()
    }

    pub fn add_daemon_row(&mut self) {
        self.draft.daemon.push(DaemonRow::default());
    }

    pub fn remove_daemon_row(&mut self, index: usize) -> bool {
        self.rejected = None;
        (index < self.draft.daemon.len())
            .then(|| self.draft.daemon.remove(index))
            .is_some()
    }

    /// The edited config with every value that parses, and the errors.
    pub fn check(&self) -> (Config, FormErrors) {
        self.draft.assemble(&self.saved)
    }

    pub fn is_dirty(&self) -> bool {
        let (config, errors) = self.check();
        !errors.is_empty() || config != self.saved
    }

    pub fn changes(&self) -> Vec<Change> {
        verdict::changes(&self.saved, &self.check().0)
    }

    /// The note next to an edited field: what saving it would do.
    pub fn note(&self, field: Field) -> Option<Outcome> {
        self.changes()
            .iter()
            .find(|change| change.field == field)
            .map(|change| verdict::outcome(change.apply, self.engine))
    }

    pub fn summary(&self) -> ApplySummary {
        let (_, errors) = self.check();
        let changes = self.changes();
        let busy = self.pending.is_some();
        let dirty = !errors.is_empty() || !changes.is_empty();
        let summary = if !errors.is_empty() {
            format!(
                "{} to fix before applying",
                plural(errors.count(), "value", "values"),
            )
        } else {
            plural(changes.len(), "unsaved change", "unsaved changes")
        };
        let detail = Verdict::of(&changes, self.engine).lines().join("\n");
        ApplySummary {
            dirty,
            summary,
            detail,
            error: self
                .rejected
                .clone()
                .or(errors.general.clone())
                .unwrap_or_default(),
            can_apply: errors.is_empty() && !changes.is_empty() && !busy,
            busy,
        }
    }

    pub fn discard(&mut self) {
        self.rejected = None;
        self.draft = Draft::from_config(&self.saved);
    }

    fn submit(&mut self, new: Config, rebase: bool) -> Option<ConfigChange> {
        if self.pending.is_some() {
            return None;
        }
        self.rejected = None;
        self.pending = Some(Pending {
            old: self.saved.clone(),
            new: new.clone(),
        });
        Some(ConfigChange {
            base: rebase.then(|| self.saved.clone()),
            edited: new,
        })
    }

    /// What to send to wispd, when the edits are valid and change something. wispd's config
    /// may have changed since it was read, so only the edited settings are written over it.
    pub fn apply(&mut self) -> Option<ConfigChange> {
        let (config, errors) = self.check();
        if !errors.is_empty() || config == self.saved {
            return None;
        }
        self.submit(config, true)
    }

    /// Keep window geometry and the saved telemetry preference across resets.
    pub fn reset(&mut self) -> Option<ConfigChange> {
        let mut defaults = Config::default();
        defaults.ui.window = self.saved.ui.window;
        defaults.general.telemetry = self.saved.general.telemetry;
        self.policy.apply(&mut defaults);
        self.submit(defaults, false)
    }

    /// wispd saved `config`; returns what this save did. Edits made while it was saving stay.
    pub fn applied(&mut self, mut config: Config) -> Verdict {
        self.policy.apply(&mut config);
        let (changes, draft) = match self.pending.take() {
            Some(pending) => {
                let submitted = Draft::from_config(&pending.new);
                let draft = self.draft.rebase(&submitted, &Draft::from_config(&config));
                (verdict::changes(&pending.old, &pending.new), draft)
            }
            None => (
                verdict::changes(&self.saved, &config),
                Draft::from_config(&config),
            ),
        };
        let verdict = Verdict::of(&changes, self.engine);
        if verdict.needs_engine_restart() {
            self.engine.restart_pending = true;
        }
        self.applied = self.applied.then(&verdict);
        self.saved = config;
        self.draft = draft;
        verdict
    }

    pub fn rejected(&mut self, message: String) {
        self.pending = None;
        self.rejected = Some(message);
    }

    pub fn is_applying(&self) -> bool {
        self.pending.is_some()
    }

    /// What the applies since the last engine restart still wait for.
    pub fn last_verdict(&self) -> &Verdict {
        &self.applied
    }

    pub fn restart_pending(&self) -> bool {
        self.engine.restart_pending
    }

    /// The engine started, stopped or failed: it reads every setting at its next start.
    pub fn engine_active(&mut self, active: bool) {
        if !active {
            self.engine.restart_pending = false;
            self.applied.engine_restart.clear();
            self.applied.next_engine_start.clear();
        }
        self.engine.active = active;
    }
}

#[cfg(test)]
mod tests {
    use wisp_core::config::EngineTransport;

    use super::*;

    fn text(field: Field, value: &str) -> Edit {
        Edit::Text(field, value.to_owned())
    }

    #[test]
    fn managed_switches_stay_off_across_edits_reload_apply_and_reset() {
        let mut input = Config::default();
        input.general.telemetry = true;
        input.docker.serve_default_pipe = true;
        let policy = Policy {
            disable_telemetry: true,
            disable_default_pipe: true,
            ..Policy::default()
        };
        let mut model = SettingsModel::with_policy(input.clone(), policy);
        assert!(!model.draft().telemetry && !model.draft().default_pipe);
        assert!(!model.edit(Edit::Toggle(Field::Telemetry, true)));
        assert!(!model.edit(Edit::Toggle(Field::DefaultPipe, true)));
        assert!(!model.is_dirty());
        assert!(model.edit(text(Field::IdleTimeout, "10m")));
        model.load(input.clone());
        let change = model.apply().unwrap();
        assert!(!change.telemetry_changed());
        policy.check(&change.edited).unwrap();
        model.applied(input);
        assert!(!model.draft().telemetry && !model.draft().default_pipe);
        policy.check(model.saved()).unwrap();
        policy.check(&model.reset().unwrap().edited).unwrap();
    }

    #[test]
    fn managed_update_checks_stay_off() {
        let mut model = SettingsModel::with_policy(Config::default(), Policy::default());
        assert!(model.draft().update_check);
        assert!(model.edit(Edit::Toggle(Field::UpdateCheck, false)));
        let mut locked = SettingsModel::with_policy(
            Config::default(),
            Policy {
                disable_update_checks: true,
                ..Policy::default()
            },
        );
        assert!(!locked.draft().update_check);
        assert!(!locked.edit(Edit::Toggle(Field::UpdateCheck, true)));
        assert!(!locked.is_dirty());
    }

    #[test]
    fn each_restriction_leaves_the_other_switch_available() {
        for telemetry in [true, false] {
            let policy = Policy {
                disable_telemetry: telemetry,
                disable_default_pipe: !telemetry,
                ..Policy::default()
            };
            let mut model = SettingsModel::with_policy(Config::default(), policy);
            assert_eq!(model.edit(Edit::Toggle(Field::Telemetry, true)), !telemetry);
            assert_eq!(
                model.edit(Edit::Toggle(Field::DefaultPipe, true)),
                telemetry,
            );
        }
    }

    #[test]
    fn edits_make_the_model_dirty_until_applied_or_discarded() {
        let mut model = SettingsModel::new(Config::default());
        assert!(!model.is_dirty());
        assert!(!model.summary().dirty);

        model.edit(text(Field::IdleTimeout, "10m"));
        assert!(model.is_dirty());
        assert_eq!(model.summary().summary, "1 unsaved change");
        assert_eq!(model.note(Field::IdleTimeout), Some(Outcome::Now));
        assert_eq!(model.note(Field::Cpus), None);

        model.edit(text(Field::IdleTimeout, "5m"));
        assert!(!model.is_dirty(), "back at the saved value");

        model.edit(text(Field::IdleTimeout, "300s"));
        assert!(!model.is_dirty(), "the same duration, written differently");

        model.edit(Edit::Toggle(Field::Tray, false));
        model.discard();
        assert!(!model.is_dirty());
        assert!(model.draft().tray);
    }

    #[test]
    fn invalid_values_block_apply() {
        let mut model = SettingsModel::new(Config::default());
        model.edit(text(Field::MemoryMax, "lots"));
        let summary = model.summary();
        assert!(summary.dirty && !summary.can_apply);
        assert_eq!(summary.summary, "1 value to fix before applying");
        assert_eq!(model.apply(), None);
    }

    #[test]
    fn a_load_keeps_unsaved_edits() {
        let mut model = SettingsModel::new(Config::default());
        let mut remote = Config::default();
        remote.resources.cpus = Some(2.0);
        model.load(remote.clone());
        assert_eq!(model.draft().cpus, "2");

        model.edit(Edit::Toggle(Field::Notifications, false));
        let mut newer = remote.clone();
        newer.resources.cpus = Some(3.0);
        model.load(newer.clone());
        assert_eq!(model.draft().cpus, "2");
        assert!(!model.draft().notifications);
        assert_eq!(model.saved(), &newer);
    }

    #[test]
    fn a_refresh_picks_up_remote_opt_out_without_discarding_an_unrelated_edit() {
        let mut model = SettingsModel::new(Config::default());
        model.edit(Edit::Toggle(Field::Notifications, false));
        let mut remote = Config::default();
        remote.general.telemetry = false;
        model.load(remote);
        assert!(!model.draft().telemetry);
        assert_eq!(model.note(Field::Telemetry), None);
        let change = model.apply().unwrap();
        assert!(!change.telemetry_changed());
        assert!(!change.edited.general.telemetry);
        assert!(!change.edited.general.notifications);
    }

    #[test]
    fn an_explicit_opt_out_survives_rebasing_onto_another_clients_edits() {
        let mut model = SettingsModel::new(Config::default());
        model.edit(Edit::Toggle(Field::Telemetry, false));
        let change = model.apply().unwrap();
        let mut remote = Config::default();
        remote.general.notifications = false;
        let saved = change.onto(&remote);
        assert!(change.telemetry_changed());
        assert!(!saved.general.telemetry);
        assert!(!saved.general.notifications);
        model.applied(saved);
        assert!(!model.is_dirty());
    }

    #[test]
    fn apply_maps_the_verdict_and_tracks_a_pending_restart() {
        let mut model = SettingsModel::new(Config::default());
        model.engine_active(true);
        model.edit(Edit::Choice(Field::Transport, 2));
        model.edit(text(Field::Cpus, "2"));
        assert_eq!(
            model.note(Field::Transport),
            Some(Outcome::NeedsEngineRestart),
        );
        let summary = model.summary();
        assert!(summary.can_apply);
        assert_eq!(summary.detail, "Needs an engine restart: Transport");

        let sent = model.apply().unwrap().edited;
        assert_eq!(sent.engine.transport, EngineTransport::Stdio);
        assert!(model.summary().busy);
        assert_eq!(model.apply(), None, "one apply at a time");

        let verdict = model.applied(sent.clone());
        assert_eq!(verdict.now, ["CPU limit"]);
        assert_eq!(verdict.engine_restart, ["Transport"]);
        assert!(model.restart_pending());
        assert!(!model.is_dirty());

        model.edits_debug_reload();
        assert_eq!(
            model.note(Field::Daemon),
            Some(Outcome::NeedsEngineRestart),
            "a reload waits for the pending restart",
        );

        model.engine_active(false);
        assert!(!model.restart_pending());
        assert!(model.last_verdict().engine_restart.is_empty());
        assert_eq!(model.note(Field::Daemon), Some(Outcome::NextEngineStart));
    }

    #[test]
    fn a_live_save_keeps_the_pending_restart_listed() {
        let mut model = SettingsModel::new(Config::default());
        model.engine_active(true);
        model.edit(Edit::Choice(Field::Transport, 2));
        let sent = model.apply().unwrap().edited;
        model.applied(sent);
        assert_eq!(model.last_verdict().engine_restart, ["Transport"]);

        model.edit(Edit::Toggle(Field::Notifications, false));
        let sent = model.apply().unwrap().edited;
        let verdict = model.applied(sent);
        assert_eq!(verdict.now, ["Notifications"]);
        assert!(!verdict.needs_engine_restart());
        assert!(model.restart_pending());
        assert_eq!(model.last_verdict().engine_restart, ["Transport"]);

        model.engine_active(false);
        model.engine_active(true);
        assert!(!model.restart_pending());
        assert!(model.last_verdict().engine_restart.is_empty());
    }

    #[test]
    fn an_apply_writes_only_the_edited_settings_over_a_newer_config() {
        let mut model = SettingsModel::new(Config::default());
        model.edit(Edit::Toggle(Field::Notifications, false));
        let change = model.apply().unwrap();
        assert_eq!(change.base.as_ref(), Some(&Config::default()));

        let mut cli = Config::default();
        cli.engine.idle_timeout = std::time::Duration::from_secs(25 * 60);
        cli.general.telemetry = false;
        let saved = change.onto(&cli);
        assert!(!change.telemetry_changed());
        assert!(!saved.general.telemetry);
        assert!(!saved.general.notifications);
        assert_eq!(
            saved.engine.idle_timeout,
            std::time::Duration::from_secs(25 * 60),
        );

        model.edit(text(Field::Cpus, "2"));
        model.applied(saved.clone());
        assert_eq!(model.saved(), &saved);
        assert_eq!(model.draft().idle_timeout, "25m");
        assert!(!model.draft().telemetry);
        assert_eq!(model.draft().cpus, "2", "an edit made while saving stays");
        assert_eq!(model.changes().len(), 1);
        assert_eq!(model.changes()[0].field, Field::Cpus);
    }

    #[test]
    fn a_rejected_apply_keeps_the_edits_and_shows_why() {
        let mut model = SettingsModel::new(Config::default());
        model.edit(Edit::Toggle(Field::LazyStart, false));
        model.apply().unwrap();
        model.rejected("config_invalid: nope".to_owned());
        let summary = model.summary();
        assert_eq!(summary.error, "config_invalid: nope");
        assert!(summary.can_apply);
        assert!(!model.draft().lazy_start);
    }

    #[test]
    fn reset_sends_the_defaults_but_keeps_the_window_and_telemetry_preference() {
        let mut saved = Config::default();
        saved.general.telemetry = false;
        saved.resources.cpus = Some(4.0);
        saved.ui.window = Some(wisp_core::config::WindowGeometry {
            x: 0,
            y: 0,
            width: 1000,
            height: 700,
        });
        let mut model = SettingsModel::new(saved.clone());
        let reset = model.reset().unwrap();
        assert_eq!(reset.base, None, "a reset writes every setting");
        assert!(!reset.telemetry_changed());
        let defaults = reset.edited;
        assert_eq!(defaults.resources.cpus, None);
        assert!(!defaults.general.telemetry);
        assert_eq!(defaults.ui.window, saved.ui.window);
        model.applied(defaults);
        assert_eq!(model.last_verdict().now, ["CPU limit"]);
    }

    impl SettingsModel {
        fn edits_debug_reload(&mut self) {
            self.add_daemon_row();
            let last = self.daemon_rows().len() - 1;
            self.edit_daemon_key(last, "debug".to_owned());
            self.edit_daemon_value(last, "true".to_owned());
        }
    }
}

use std::path::{Path, PathBuf};

use slint::{ComponentHandle, ModelRc, SharedString};
use wisp_core::backups::{self, Locked, Schedule};

use crate::{
    services::backups::destination,
    state::{forms, timestamp::Timestamp},
    ui::{AppWindow, VolumeState},
};

const BUSY: &str = "The schedule is busy or unavailable. Wait for any running export, then retry.";
const INVALID: &str = "Choose 1–8760 hours, 1–100 local copies and 1–4096 GiB per export.";

fn utc(seconds: u64) -> String {
    Timestamp {
        secs: i64::try_from(seconds).unwrap_or_default(),
        nanos: 0,
    }
    .display_millis()
}

fn select(app: &AppWindow, name: &str, plan: Option<&Schedule>) {
    let state = app.global::<VolumeState>();
    state.set_backup_name(name.into());
    state.set_backup_enabled(plan.is_some());
    state.set_backup_folder(
        plan.and_then(|s| s.folder.to_str())
            .unwrap_or_default()
            .into(),
    );
    state.set_backup_hours(plan.map_or(24, |s| s.hours).to_string().into());
    state.set_backup_keep(plan.map_or(3, |s| s.keep).to_string().into());
    state.set_backup_limit(plan.map_or(8, |s| s.max_gib).to_string().into());
    let note = match plan {
        None if name.is_empty() => "Select one volume before scheduling a backup.".into(),
        None => "Off. Backups stay in the chosen folder when you disable a schedule.".into(),
        Some(s) => {
            let last = s.last.map(utc).unwrap_or_else(|| "none yet".into());
            let next = if let Some(retry) = s.retry {
                let reason = s.error.as_deref().map_or_else(
                    || "Check free space, folder permissions and volume identity.".to_owned(),
                    |error| format!("{error}."),
                );
                format!("Export failed: {reason} Retry from {}.", utc(retry))
            } else {
                format!("Next run from {}.", utc(s.next))
            };
            let cleanup = if s.skipped_cleanup {
                " Some old files were left untouched."
            } else {
                ""
            };
            format!("Last success {last}. {next}{cleanup}")
        }
    };
    state.set_backup_note(note.into());
}

fn update(app: &AppWindow, dir: &Path, approval: Option<bool>) -> Result<(), &'static str> {
    let state = app.global::<VolumeState>();
    let name = state.get_backup_name();
    if forms::volume_name(&name).ok() != Some(name.as_str()) {
        return Err("Select a named volume.");
    }
    let mut store = Locked::open(dir).map_err(|_| BUSY)?;
    if let Some(approval) = approval {
        let folder = PathBuf::from(state.get_backup_folder().trim());
        let remote = destination(&folder, approval)?;
        if remote && wisp_core::policy::current().disable_remote_backups {
            return Err(crate::services::backups::MANAGED);
        }
        let mut plan = Schedule {
            folder,
            remote,
            hours: state
                .get_backup_hours()
                .trim()
                .parse()
                .map_err(|_| INVALID)?,
            keep: state
                .get_backup_keep()
                .trim()
                .parse()
                .map_err(|_| INVALID)?,
            max_gib: state
                .get_backup_limit()
                .trim()
                .parse()
                .map_err(|_| INVALID)?,
            next: backups::now(),
            retry: None,
            last: None,
            created: None,
            archives: vec![],
            skipped_cleanup: false,
            error: None,
        };
        if !plan.valid() {
            return Err(INVALID);
        }
        if let Some(old) = store.plans.remove(name.as_str()) {
            plan.created = old.created;
            if old.folder == plan.folder {
                plan.archives = old.archives;
                plan.last = old.last;
            }
        }
        store.plans.insert(name.to_string(), plan);
    } else {
        store.plans.remove(name.as_str());
    }
    store.save().map_err(|_| BUSY)?;
    select(app, &name, store.plans.get(name.as_str()));
    Ok(())
}

pub(crate) fn bind(app: &AppWindow, dir: PathBuf, standard: bool) {
    let state = app.global::<VolumeState>();
    if !standard {
        state.set_backup_note("Scheduled backups require the standard Wisp instance.".into());
        return;
    }
    let (weak, folder) = (app.as_weak(), dir.clone());
    state.on_manage_backups(move || {
        let Some(app) = weak.upgrade() else { return };
        let state = app.global::<VolumeState>();
        let Ok(plans) = backups::load(&folder) else {
            select(&app, "", None);
            state.set_backup_names(ModelRc::default());
            state.set_backup_note(BUSY.into());
            return;
        };
        let selected = state.get_selection().name;
        let mut names = Vec::new();
        if !selected.is_empty() {
            names.push(selected.clone());
        }
        names.extend(
            plans
                .keys()
                .filter(|n| n.as_str() != selected.as_str())
                .map(|n| SharedString::from(n.as_str())),
        );
        state.set_backup_names(ModelRc::from(names.as_slice()));
        let first = names.first().map_or("", |n| n.as_str());
        select(&app, first, plans.get(first));
    });
    let (weak, folder) = (app.as_weak(), dir.clone());
    state.on_select_backup(move |name| {
        let Some(app) = weak.upgrade() else { return };
        if let Ok(plans) = backups::load(&folder) {
            select(&app, &name, plans.get(name.as_str()));
        } else {
            select(&app, "", None);
            app.global::<VolumeState>().set_backup_note(BUSY.into());
        }
    });
    let (weak, folder) = (app.as_weak(), dir.clone());
    state.on_save_backup(move |approved| {
        if let Some(app) = weak.upgrade()
            && let Err(note) = update(&app, &folder, Some(approved))
        {
            app.global::<VolumeState>().set_backup_note(note.into());
        }
    });
    let weak = app.as_weak();
    state.on_disable_backup(move || {
        if let Some(app) = weak.upgrade()
            && let Err(note) = update(&app, &dir, None)
        {
            app.global::<VolumeState>().set_backup_note(note.into());
        }
    });
}

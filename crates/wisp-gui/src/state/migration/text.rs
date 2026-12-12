//! The wizard's wording. wisp-migrate's own messages name CLI flags, so the window says what
//! a click does instead.

use wisp_engine::context::{ContextError, CredentialSwitch, SaveOutcome};
use wisp_migrate::{
    MigrateError, Plan, Report, Space,
    containers::{ContainerSkip, ContainerWarning},
    desktop::Installation,
    notes::Note,
    plan::{ImageSkip, PlanWarning, VolumeSkip},
    run::{Outcome, SkipReason},
    settings::{SettingOutcome, SettingsPlan},
};

use crate::{
    services::migration::{Finish, RunError, SettingsResult, Unavailable},
    state::resources::format,
    ui::{
        KeyValue, MigrationBlock, MigrationNote, MigrationNoteAction, MigrationSetting,
        MigrationSummary, StatusTone,
    },
};

const OVERWRITE_HINT: &str = "`wisp migrate --overwrite` in a terminal replaces it";

fn size(bytes: u64) -> String {
    format::size(i64::try_from(bytes).unwrap_or(i64::MAX))
}

fn summary(
    title: impl Into<String>,
    detail: impl Into<String>,
    tone: StatusTone,
) -> MigrationSummary {
    let (title, detail): (String, String) = (title.into(), detail.into());
    MigrationSummary {
        title: title.into(),
        detail: detail.into(),
        tone,
    }
}

pub fn image_skip(reason: &ImageSkip) -> String {
    match reason {
        ImageSkip::NotSelected => String::new(),
        ImageSkip::Dangling => "Untagged. Tick it to copy it anyway.".to_owned(),
        ImageSkip::DesktopSystem => "Belongs to Docker Desktop itself.".to_owned(),
        ImageSkip::OnTarget => "Already on Wisp.".to_owned(),
        ImageSkip::TagTaken { tags } => format!(
            "Wisp has {} on another image; {OVERWRITE_HINT}.",
            tags.join(", "),
        ),
    }
}

pub fn image_skip_tone(reason: &ImageSkip) -> StatusTone {
    match reason {
        ImageSkip::OnTarget => StatusTone::Success,
        ImageSkip::TagTaken { .. } => StatusTone::Warning,
        _ => StatusTone::Neutral,
    }
}

pub fn volume_skip(reason: &VolumeSkip) -> String {
    match reason {
        VolumeSkip::NotSelected => String::new(),
        VolumeSkip::Anonymous => "Anonymous volume. Tick it to copy it anyway.".to_owned(),
        VolumeSkip::Driver { driver } => {
            format!("Driver {driver} keeps its data outside the engine.")
        }
        VolumeSkip::MountBacked { device } => {
            format!("Mounts {device} instead of holding data; create it on Wisp by hand.")
        }
        VolumeSkip::InUse { containers } => format!(
            "In use by running container {}. Stop it and check again, or tick it to copy it \
             now; the copy may be inconsistent.",
            containers.join(", "),
        ),
        VolumeSkip::NoSourceImage => "Docker Desktop has no image to read it through, and the \
                                      migration never adds one there. Pull a small image in \
                                      Docker Desktop (docker pull busybox) and check again."
            .to_owned(),
        VolumeSkip::ExistsOnTarget => {
            format!("A volume of this name exists on Wisp; {OVERWRITE_HINT}.")
        }
        VolumeSkip::AlreadyMigrated => "Already migrated.".to_owned(),
    }
}

/// An anonymous volume the review copies only for the containers that keep data in it.
pub fn volume_used_by(containers: &[String]) -> String {
    format!(
        "Anonymous volume of container {}. It is copied with the container when you tick it; \
         tick the volume to copy it alone.",
        containers.join(", "),
    )
}

pub fn volume_skip_tone(reason: &VolumeSkip) -> StatusTone {
    match reason {
        VolumeSkip::AlreadyMigrated => StatusTone::Success,
        VolumeSkip::InUse { .. } | VolumeSkip::NoSourceImage | VolumeSkip::ExistsOnTarget => {
            StatusTone::Warning
        }
        _ => StatusTone::Neutral,
    }
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub fn container_recreate(name: &str, target: &str, warnings: &[ContainerWarning]) -> String {
    let mut text = if name == target {
        "Can be created on Wisp, stopped.".to_owned()
    } else {
        format!("Can be created on Wisp, stopped, as {target}: Wisp already has a {name}.")
    };
    for warning in warnings {
        text.push(' ');
        text.push_str(&sentence(&warning.to_string()));
    }
    text
}

pub fn container_skip(reason: &ContainerSkip) -> String {
    match reason {
        ContainerSkip::NotSelected => "Not selected.".to_owned(),
        ContainerSkip::VolumeNotCopied {
            volume,
            reason: VolumeSkip::NotSelected,
        } => format!("It keeps data in volume {volume}. Tick that volume as well."),
        ContainerSkip::VolumeNotCopied {
            volume,
            reason: VolumeSkip::InUse { containers },
        } => format!(
            "It keeps data in volume {volume}, which running container {} uses. Tick the volume \
             as well to copy it now (the copy may be inconsistent), or stop the container in \
             Docker Desktop and check again.",
            containers.join(", "),
        ),
        ContainerSkip::VolumeNotCopied { volume, reason } => format!(
            "It keeps data in volume {volume}, which is not copied: {}",
            volume_skip(reason),
        ),
        ContainerSkip::RecreatedWithoutData { name, volumes, .. } => format!(
            "An earlier run created {name} on Wisp without its data in volume {}. Remove \
             {name} on Wisp (its volumes stay) and check again.",
            volumes.join(", "),
        ),
        ContainerSkip::ImageConflict { image, id } => format!(
            "Wisp's {image} is another image than the one it was created from ({id}). Copy \
             that image to Wisp first.",
        ),
        ContainerSkip::VolumeNotReady { volume } => {
            format!("Its volume {volume} did not reach Wisp. Start the migration again.")
        }
        other => sentence(&other.to_string()),
    }
}

pub fn container_skip_tone(reason: &ContainerSkip) -> StatusTone {
    match reason {
        ContainerSkip::Recreated { .. } => StatusTone::Success,
        ContainerSkip::NotSelected => StatusTone::Neutral,
        _ => StatusTone::Warning,
    }
}

/// The state label, detail and tone of a finished item.
pub fn outcome(outcome: &Outcome) -> (&'static str, String, StatusTone) {
    match outcome {
        Outcome::Copied { bytes, elapsed } => (
            "Copied",
            format!("{} in {:.1} s", size(*bytes), elapsed.as_secs_f64()),
            StatusTone::Success,
        ),
        Outcome::Tagged { tags } => (
            "Tagged",
            format!("Added {}", tags.join(", ")),
            StatusTone::Success,
        ),
        Outcome::Created { name } => (
            "Created",
            format!("Stopped, as {name}"),
            StatusTone::Success,
        ),
        Outcome::Skipped { reason } => (
            "Skipped",
            match reason {
                SkipReason::Image(reason) => image_skip(reason),
                SkipReason::Volume(reason) => volume_skip(reason),
                SkipReason::Container(reason) => container_skip(reason),
            },
            if reason.is_on_target() {
                StatusTone::Neutral
            } else {
                StatusTone::Warning
            },
        ),
        Outcome::Failed { error } => ("Failed", error.clone(), StatusTone::Danger),
    }
}

pub fn space(space: Space, has_work: bool) -> MigrationSummary {
    if !has_work {
        return summary(
            "Nothing selected",
            "Tick the images and volumes to copy.",
            StatusTone::Neutral,
        );
    }
    let needed = size(space.needed_bytes);
    match space.free_bytes {
        Some(free) if !space.is_enough() => summary(
            "Not enough disk space",
            format!(
                "The migration writes up to {needed} plus headroom, but the drive that holds \
                 the engine disk has only {} free. Free some space or pick fewer items.",
                size(free),
            ),
            StatusTone::Danger,
        ),
        Some(free) => summary(
            format!("Writes up to {needed}"),
            format!(
                "{} free on the drive that holds the engine disk.",
                size(free),
            ),
            StatusTone::Info,
        ),
        None => summary(
            format!("Writes up to {needed}"),
            "The free space of the drive that holds the engine disk is unknown.",
            StatusTone::Info,
        ),
    }
}

fn installation_rows(installation: Option<&Installation>) -> Vec<KeyValue> {
    let Some(installation) = installation else {
        return Vec::new();
    };
    let row = |key: &str, value: String| KeyValue {
        key: key.into(),
        value: value.into(),
    };
    let mut rows = Vec::new();
    if let Some(disk) = &installation.data_disk {
        rows.push(row(
            "Data disk",
            format!(
                "{} ({}, {})",
                disk.path.display(),
                size(disk.bytes),
                disk.layout.label(),
            ),
        ));
    }
    if let Some(file) = &installation.settings_file {
        rows.push(row("Settings", file.display().to_string()));
    }
    if let Some(dir) = &installation.app_dir {
        rows.push(row("Installed in", dir.display().to_string()));
    }
    rows
}

pub fn found(plan: &Plan, installation: Option<&Installation>) -> Vec<KeyValue> {
    let source = &plan.source;
    let engine = if source.is_docker_desktop() {
        format!(
            "Docker Desktop, engine {} (API {})",
            source.server_version, source.api_version,
        )
    } else {
        format!(
            "{}, engine {} (API {})",
            source.operating_system, source.server_version, source.api_version,
        )
    };
    let mut rows = vec![KeyValue {
        key: "Engine".into(),
        value: engine.into(),
    }];
    if source.containerd_store {
        rows.push(KeyValue {
            key: "Image store".into(),
            value: "containerd".into(),
        });
    }
    rows.extend(installation_rows(installation));
    rows.push(KeyValue {
        key: "Copies to".into(),
        value: format!("Wisp, engine {}", plan.target.server_version).into(),
    });
    rows
}

fn warning(warning: &PlanWarning) -> MigrationSummary {
    let title = match warning {
        PlanWarning::NotDockerDesktop { .. } => "Not Docker Desktop",
        PlanWarning::ContainerdStore => "containerd image store",
        PlanWarning::NoPlatformSelection { .. } => "Old Docker API",
        PlanWarning::VolumeInUse { .. } => "Volume in use",
    };
    summary(title, warning.to_string(), StatusTone::Warning)
}

pub fn warnings(
    plan: &Plan,
    settings: Result<&SettingsPlan, &MigrateError>,
) -> Vec<MigrationSummary> {
    let mut rows = vec![summary(
        "Do not update Docker Desktop before migrating",
        "Newer versions convert its data on their first start and can hide existing images.",
        StatusTone::Info,
    )];
    rows.extend(plan.warnings.iter().map(warning));
    if let Err(error) = settings {
        rows.push(summary(
            "Docker Desktop's settings cannot be read",
            format!("{error}. Images and volumes migrate all the same."),
            StatusTone::Warning,
        ));
    }
    rows
}

pub fn settings(settings: &SettingsPlan) -> Vec<MigrationSetting> {
    settings
        .entries
        .iter()
        .map(|entry| {
            let (outcome, detail, tone) = match &entry.outcome {
                SettingOutcome::Mapped { target } => {
                    ("Copied", format!("becomes {target}"), StatusTone::Success)
                }
                SettingOutcome::Suggested {
                    target,
                    value,
                    reason,
                } => (
                    "Suggested",
                    format!("{reason}; `wisp config set {target} {value}` applies it"),
                    StatusTone::Info,
                ),
                SettingOutcome::Unmapped { reason } => {
                    ("Not copied", reason.clone(), StatusTone::Neutral)
                }
            };
            MigrationSetting {
                key: entry.key.as_str().into(),
                source: entry.source.to_string().into(),
                outcome: outcome.into(),
                detail: detail.into(),
                tone,
            }
        })
        .collect()
}

pub fn credentials_result(
    result: &Result<CredentialSwitch, ContextError>,
) -> Option<MigrationSetting> {
    let row = |outcome: &str, detail: String, tone| MigrationSetting {
        key: "credsStore".into(),
        source: "config.json".into(),
        outcome: outcome.into(),
        detail: detail.into(),
        tone,
    };
    match result {
        Ok(switched) if !switched.changed() => None,
        Ok(switched) => Some(row(
            "Set",
            match &switched.saved {
                SaveOutcome::Written {
                    backup: Some(backup),
                } => format!(
                    "wincred instead of desktop; the old file is {}",
                    backup.display(),
                ),
                _ => "wincred instead of desktop".to_owned(),
            },
            StatusTone::Success,
        )),
        Err(error) => Some(row(
            "Failed",
            format!("{error}; config.json is unchanged"),
            StatusTone::Danger,
        )),
    }
}

pub fn settings_result(result: &SettingsResult) -> Vec<MigrationSetting> {
    let row = |key: String, outcome: &str, detail: String, tone| MigrationSetting {
        key: key.into(),
        source: "Wisp's config".into(),
        outcome: outcome.into(),
        detail: detail.into(),
        tone,
    };
    match result {
        SettingsResult::Applied {
            changed,
            kept,
            restart,
        } => {
            let set_detail = if *restart {
                "applies at the engine's next restart"
            } else {
                "applied"
            };
            changed
                .iter()
                .map(|key| {
                    row(
                        key.to_string(),
                        "Set",
                        set_detail.to_owned(),
                        StatusTone::Success,
                    )
                })
                .chain(kept.iter().map(|key| {
                    row(
                        key.to_string(),
                        "Kept",
                        "Wisp already had another value and keeps it".to_owned(),
                        StatusTone::Neutral,
                    )
                }))
                .collect()
        }
        SettingsResult::Failed(error) => vec![row(
            "settings".to_owned(),
            "Failed",
            error.to_string(),
            StatusTone::Danger,
        )],
    }
}

fn note(note: &Note) -> MigrationNote {
    let plain = |title: &str| MigrationNote {
        title: title.into(),
        text: note.to_string().into(),
        command: "".into(),
        action: MigrationNoteAction::None,
        action_label: "".into(),
    };
    match note {
        Note::Credentials { .. }
        | Note::CredentialsInConfig { .. }
        | Note::CredentialsSwitched { .. } => plain("Registry logins"),
        Note::SwitchContext { current } => MigrationNote {
            title: "docker context".into(),
            text: format!(
                "docker still uses the `{current}` context. Switch it to Wisp so docker and \
                 your tools reach Wisp's engine.",
            )
            .into(),
            command: "wisp context use".into(),
            action: MigrationNoteAction::UseContext,
            action_label: "Use wisp context".into(),
        },
        Note::RecreateContainers { .. } | Note::StartContainers { .. } => plain("Containers"),
        Note::ComposeUp {
            project,
            working_dir,
            command,
        } => MigrationNote {
            title: format!("Compose project {project}").into(),
            text: match working_dir {
                Some(dir) => format!("Run this in {dir} to start it on Wisp."),
                None => "Run this in the project's folder to start it on Wisp.".to_owned(),
            }
            .into(),
            command: command.as_str().into(),
            action: MigrationNoteAction::None,
            action_label: "".into(),
        },
        Note::UninstallDockerDesktop => plain("Docker Desktop"),
    }
}

/// Before the run only what stays behind matters; afterwards every next step.
pub fn notes(notes: &[Note], finished: bool) -> Vec<MigrationNote> {
    notes
        .iter()
        .filter(|n| {
            finished || matches!(n, Note::RecreateContainers { .. } | Note::ComposeUp { .. })
        })
        .map(note)
        .collect()
}

pub fn context_switched(notes: &mut [MigrationNote], result: Result<(), String>) {
    for note in notes
        .iter_mut()
        .filter(|n| n.action == MigrationNoteAction::UseContext)
    {
        match &result {
            Ok(()) => {
                note.text = "docker uses the wisp context now.".into();
                note.command = "".into();
                note.action = MigrationNoteAction::None;
                note.action_label = "".into();
            }
            Err(error) => {
                note.text = format!(
                    "Could not switch the context: {error}. Run the command \
                                     in a terminal instead.",
                )
                .into();
            }
        }
    }
}

pub fn blocked(unavailable: &Unavailable) -> (MigrationBlock, MigrationSummary) {
    match unavailable {
        Unavailable::Desktop {
            installation,
            error,
        } => {
            let detail = match installation {
                Some(_) => format!(
                    "Start Docker Desktop without updating it, wait until its engine runs, then \
                     check again. ({error})",
                ),
                None => format!(
                    "Docker Desktop was not found on this computer. If it is installed, start it \
                     and check again. ({error})",
                ),
            };
            (
                MigrationBlock::Desktop,
                summary(
                    "Docker Desktop's engine does not answer",
                    detail,
                    StatusTone::Warning,
                ),
            )
        }
        Unavailable::Wisp { error } => (
            MigrationBlock::Wisp,
            summary(
                "Wisp's engine does not answer",
                format!("Start the engine, then check again. ({error})"),
                StatusTone::Warning,
            ),
        ),
        Unavailable::State { error } => {
            let detail = match error {
                MigrateError::StateMismatch { .. } => "It belongs to another Docker Desktop or \
                                                       to Wisp before a reset. Start over to \
                                                       forget it; neither engine loses data."
                    .to_owned(),
                MigrateError::StateParse { reason, .. } => {
                    format!(
                        "It is damaged ({reason}). Start over to forget it; neither engine loses data.",
                    )
                }
                other => other.to_string(),
            };
            (
                MigrationBlock::State,
                summary(
                    "The record of an earlier migration does not fit",
                    detail,
                    StatusTone::Warning,
                ),
            )
        }
        Unavailable::Refused { error } => {
            let (title, detail) = match error {
                MigrateError::SameEngine { .. } => (
                    "Docker Desktop's pipe leads to Wisp",
                    "The source and the target are the same engine, so there is nothing to \
                     copy."
                        .to_owned(),
                ),
                MigrateError::NotLinux { os_type } => (
                    "Docker Desktop runs Windows containers",
                    format!(
                        "Its engine runs {os_type} containers. Switch Docker Desktop to Linux \
                         containers, then check again.",
                    ),
                ),
                other => ("Cannot migrate", other.to_string()),
            };
            (
                MigrationBlock::Refused,
                summary(title, detail, StatusTone::Danger),
            )
        }
    }
}

pub fn found_without_engine(unavailable: &Unavailable) -> Vec<KeyValue> {
    match unavailable {
        Unavailable::Desktop { installation, .. } => installation_rows(installation.as_ref()),
        _ => Vec::new(),
    }
}

fn count(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// What reached Wisp, as one sentence without its full stop; `None` when nothing did.
fn copied(report: &Report) -> Option<String> {
    let (images, volumes) = (report.images, report.volumes);
    let created = report
        .items
        .iter()
        .filter(|item| matches!(item.outcome, Outcome::Created { .. }))
        .count();
    let tagged = report
        .items
        .iter()
        .any(|item| matches!(item.outcome, Outcome::Tagged { .. }));
    if images.items + volumes.items + created == 0 && !tagged {
        return None;
    }
    Some(format!(
        "Copied {} ({}) and {} ({}){}",
        count(images.items, "image"),
        size(images.bytes),
        count(volumes.items, "volume"),
        size(volumes.bytes),
        if created > 0 {
            format!(", and created {}, stopped", count(created, "container"))
        } else {
            String::new()
        },
    ))
}

/// Every selected operation counts: items, settings and the credential helper (GH-188).
pub fn finished(finish: &Finish) -> MigrationSummary {
    let report = &finish.report;
    let mut problems = Vec::new();
    if finish.settings_failed() {
        problems.push("Docker Desktop's settings did not reach Wisp; the settings list says why.");
    }
    if finish.credentials_failed() {
        problems.push("config.json still names Docker Desktop's credential helper.");
    }
    let failed = report.failed();
    if failed > 0 {
        let mut detail = "Docker Desktop's data is unchanged. Make sure Docker Desktop still \
                          runs, then retry: finished items are skipped and the failed ones \
                          copied again."
            .to_owned();
        for problem in &problems {
            detail.push(' ');
            detail.push_str(problem);
        }
        return summary(
            format!("{} failed", count(failed, "item")),
            detail,
            StatusTone::Danger,
        );
    }
    let done = copied(report).map_or_else(
        || "Nothing was copied.".to_owned(),
        |copied| format!("{copied}."),
    );
    if !problems.is_empty() {
        let title = match (finish.settings_failed(), finish.credentials_failed()) {
            (true, true) => "Settings and logins were not migrated",
            (true, false) => "Settings were not applied",
            _ => "Logins were not switched",
        };
        return summary(
            title,
            format!(
                "{done} {} Retry tries again; copied items are not copied twice.",
                problems.join(" "),
            ),
            StatusTone::Danger,
        );
    }
    let skipped = report.skipped();
    if skipped > 0 {
        return summary(
            format!("{} skipped", count(skipped, "item")),
            format!(
                "{done} Wisp did not take the skipped ones; their rows say why. Retry once that \
                 is fixed.",
            ),
            StatusTone::Warning,
        );
    }
    match copied(report) {
        Some(copied) => summary(
            "Migration complete",
            format!("{copied}. Docker Desktop still holds all its data."),
            StatusTone::Success,
        ),
        None if finish.settings.is_some() || finish.credentials.is_some() => summary(
            "Migration complete",
            "The settings you picked are on Wisp; no image or volume needed copying.",
            StatusTone::Success,
        ),
        None => summary(
            "Migration complete",
            "Nothing needed copying; Wisp has everything you picked.",
            StatusTone::Success,
        ),
    }
}

pub fn run_failed(error: &RunError) -> MigrationSummary {
    let detail = match error {
        RunError::NoSpace { needed } => format!(
            "The migration writes up to {} plus headroom, more than the drive has free. Free \
             some space or pick fewer items.",
            size(*needed),
        ),
        RunError::Migrate(MigrateError::Locked { .. }) => {
            "Another migration is running, in a terminal or another window. Wait until it ends."
                .to_owned()
        }
        RunError::Migrate(error) => format!("{error}. Finished items stay; retry resumes."),
    };
    summary("The migration stopped", detail, StatusTone::Danger)
}

pub fn cancelled() -> MigrationSummary {
    summary(
        "Migration cancelled",
        "Helper containers were removed. Retry picks up where it stopped.",
        StatusTone::Warning,
    )
}

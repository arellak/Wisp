//! Human output of `wisp migrate`: the plan before, progress during and the report after.

use std::{fmt::Write as _, time::Duration};

use wisp_migrate::{
    Plan, Report, Space,
    containers::ContainerSkip,
    notes::Note,
    plan::{ContainerAction, ImageAction, VolumeAction},
    run::{ItemKind, Outcome},
    settings::{Applied, ConfigKey, SettingOutcome, SettingsPlan},
};

use crate::output::{Painter, Tone};

/// One decimal in the largest binary unit, so free space does not print as an exact KiB count.
pub fn size(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("TiB", 1 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ];
    UNITS
        .into_iter()
        .find(|(_, scale)| bytes >= *scale)
        .map_or_else(
            || format!("{bytes}B"),
            |(unit, scale)| format!("{:.1}{unit}", bytes as f64 / scale as f64),
        )
}

pub fn rate(bytes: u64, elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return "-".to_owned();
    }
    format!("{}/s", size((bytes as f64 / seconds) as u64))
}

fn section(out: &mut String, painter: Painter, title: &str) {
    let _ = writeln!(out, "\n{}", painter.paint(Tone::Bold, title));
}

pub fn plan(
    plan: &Plan,
    settings: Option<&SettingsPlan>,
    switch_credentials: bool,
    space: Space,
    source_host: &str,
    painter: Painter,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "From {} {} ({source_host}) to Wisp {}.",
        if plan.source.is_docker_desktop() {
            "Docker Desktop, engine"
        } else {
            "engine"
        },
        plan.source.server_version,
        plan.target.server_version,
    );
    images(&mut out, plan, painter);
    volumes(&mut out, plan, painter);
    if let Some(settings) = settings {
        settings_plan(&mut out, settings, painter);
    }
    if switch_credentials {
        section(&mut out, painter, "Docker config");
        let _ = writeln!(
            out,
            "  {}  config.json desktop credential helper -> wincred (backed up first; \
             --keep-creds-store leaves it)",
            painter.paint(Tone::Good, "move"),
        );
    }
    if !plan.containers.is_empty() || !plan.compose_projects.is_empty() {
        containers(&mut out, plan, painter);
    }
    if !plan.warnings.is_empty() {
        section(&mut out, painter, "Warnings");
        for warning in &plan.warnings {
            let _ = writeln!(out, "  {} {warning}", painter.paint(Tone::Warn, "!"));
        }
    }
    let _ = writeln!(out);
    let needed = size(space.needed_bytes);
    match space.free_bytes {
        Some(free) if !space.is_enough() => {
            let _ = writeln!(
                out,
                "{} Needs up to {needed} plus headroom, but the drive has only {} free.",
                painter.paint(Tone::Bad, "!"),
                size(free),
            );
        }
        Some(free) => {
            let _ = writeln!(
                out,
                "Copies up to {needed}; the drive has {} free.",
                size(free),
            );
        }
        None => {
            let _ = writeln!(out, "Copies up to {needed}.");
        }
    }
    out
}

fn images(out: &mut String, plan: &Plan, painter: Painter) {
    let copy = plan.images_to_copy().count();
    let bytes: u64 = plan.images_to_copy().map(|p| p.image.size).sum();
    let tag = plan
        .images
        .iter()
        .filter(|p| matches!(p.action, ImageAction::Tag { .. }))
        .count();
    section(
        out,
        painter,
        &format!(
            "Images: {copy} to copy ({}), {tag} to tag, {} skipped",
            size(bytes),
            plan.images.len() - copy - tag,
        ),
    );
    let width = plan
        .images
        .iter()
        .map(|p| p.image.display_name().len())
        .max()
        .unwrap_or(0);
    for item in &plan.images {
        let image = &item.image;
        let name = image.display_name();
        let (verb, detail) = match &item.action {
            ImageAction::Copy => (
                painter.paint(Tone::Good, "copy"),
                format!("{}  {}", image.short_id(), size(image.size)),
            ),
            ImageAction::Tag { tags } => (
                painter.paint(Tone::Good, "tag "),
                format!("adds {}", tags.join(", ")),
            ),
            ImageAction::Skip { reason } => (painter.paint(Tone::Dim, "skip"), reason.to_string()),
        };
        let _ = writeln!(out, "  {verb}  {name:width$}  {detail}");
        for extra in image.tags().skip(1) {
            let _ = writeln!(out, "        {}", painter.paint(Tone::Dim, extra));
        }
    }
}

fn volumes(out: &mut String, plan: &Plan, painter: Painter) {
    let copy = plan.volumes_to_copy().count();
    let bytes: u64 = plan.volumes_to_copy().filter_map(|p| p.volume.size).sum();
    section(
        out,
        painter,
        &format!(
            "Volumes: {copy} to copy ({}), {} skipped",
            size(bytes),
            plan.volumes.len() - copy,
        ),
    );
    let width = plan
        .volumes
        .iter()
        .map(|p| p.volume.name.len())
        .max()
        .unwrap_or(0);
    for item in &plan.volumes {
        let volume = &item.volume;
        let shown_size = volume.size.map_or_else(|| "size unknown".to_owned(), size);
        let (verb, detail) = match &item.action {
            VolumeAction::Copy => (painter.paint(Tone::Good, "copy"), shown_size),
            VolumeAction::Replace { resume: true } => (
                painter.paint(Tone::Good, "redo"),
                format!("{shown_size}, the last run did not finish it"),
            ),
            VolumeAction::Replace { resume: false } => (
                painter.paint(Tone::Warn, "replace"),
                format!("{shown_size}, overwrites the volume on Wisp"),
            ),
            VolumeAction::Skip { reason } => (painter.paint(Tone::Dim, "skip"), reason.to_string()),
        };
        let used_by = if item.used_by.is_empty() {
            String::new()
        } else {
            format!(", used by {}", item.used_by.join(", "))
        };
        let _ = writeln!(out, "  {verb}  {:width$}  {detail}{used_by}", volume.name);
    }
}

fn containers(out: &mut String, plan: &Plan, painter: Painter) {
    let recreate = plan.containers_to_recreate().count();
    section(
        out,
        painter,
        &format!(
            "Containers: {recreate} to recreate stopped, {} skipped",
            plan.containers.len() - recreate,
        ),
    );
    let width = plan
        .containers
        .iter()
        .map(|p| p.container.name.len())
        .max()
        .unwrap_or(0);
    for item in &plan.containers {
        let container = &item.container;
        let state = if container.running {
            "running"
        } else {
            "stopped"
        };
        let (verb, detail) = match &item.action {
            ContainerAction::Recreate {
                name,
                warnings,
                replaces,
            } => {
                let mut detail = format!("{} ({state})", container.image);
                if *name != container.name {
                    let _ = write!(detail, " as {name}");
                }
                if replaces.is_some() {
                    let _ = write!(
                        detail,
                        "; replaces the copy an earlier run created without its data (that \
                         copy's volumes stay on Wisp)",
                    );
                }
                for warning in warnings {
                    let _ = write!(detail, "; {warning}");
                }
                (painter.paint(Tone::Good, "create"), detail)
            }
            ContainerAction::Skip { reason } => (
                painter.paint(Tone::Dim, "skip  "),
                format!("{} ({state}): {reason}", container.image),
            ),
        };
        let _ = writeln!(out, "  {verb}  {:width$}  {detail}", container.name);
    }
    if plan.containers.iter().any(|p| {
        matches!(
            p.action,
            ContainerAction::Skip {
                reason: ContainerSkip::NotSelected,
            },
        )
    }) {
        let _ = writeln!(
            out,
            "  {}",
            painter.paint(
                Tone::Dim,
                "--containers or --container NAME recreates them on Wisp, stopped",
            ),
        );
    }
    for project in &plan.compose_projects {
        let _ = writeln!(
            out,
            "  compose project {}: {} (run it again with docker compose)",
            project.name,
            project.containers.join(", "),
        );
    }
}

fn settings_plan(out: &mut String, settings: &SettingsPlan, painter: Painter) {
    section(out, painter, "Settings");
    if settings.is_empty() {
        let _ = writeln!(out, "  nothing to move");
        return;
    }
    for entry in &settings.entries {
        let line = match &entry.outcome {
            SettingOutcome::Mapped { target } => format!(
                "{}  {} {} -> {target}",
                painter.paint(Tone::Good, "move"),
                entry.source,
                entry.key,
            ),
            SettingOutcome::Suggested {
                target,
                value,
                reason,
            } => format!(
                "{}  {} {} -> {target} = {value}: {reason}; `wisp config set {target} {value}` applies it",
                painter.paint(Tone::Warn, "offer"),
                entry.source,
                entry.key,
            ),
            SettingOutcome::Unmapped { reason } => format!(
                "{}  {} {}: {reason}",
                painter.paint(Tone::Dim, "skip"),
                entry.source,
                entry.key,
            ),
        };
        let _ = writeln!(out, "  {line}");
    }
}

pub fn finished(kind: ItemKind, name: &str, outcome: &Outcome, painter: Painter) -> String {
    let kind = match kind {
        ItemKind::Image => "image",
        ItemKind::Volume => "volume",
        ItemKind::Container => "container",
    };
    match outcome {
        Outcome::Copied { bytes, elapsed } => format!(
            "{} {kind} {name}: {} in {:.1}s ({})\n",
            painter.paint(Tone::Good, "copied"),
            size(*bytes),
            elapsed.as_secs_f64(),
            rate(*bytes, *elapsed),
        ),
        Outcome::Tagged { tags } => format!(
            "{} {kind} {name}: {}\n",
            painter.paint(Tone::Good, "tagged"),
            tags.join(", "),
        ),
        Outcome::Created { name: created } => format!(
            "{} {kind} {name}: stopped, as {created}\n",
            painter.paint(Tone::Good, "created"),
        ),
        Outcome::Skipped { reason } => format!(
            "{} {kind} {name}: {reason}\n",
            painter.paint(Tone::Warn, "skipped"),
        ),
        Outcome::Failed { error } => format!(
            "{} {kind} {name}: {error}\n",
            painter.paint(Tone::Bad, "failed"),
        ),
    }
}

pub fn progress(name: &str, bytes: u64, expected: Option<u64>) -> String {
    match expected {
        Some(expected) if expected > 0 => {
            format!("  {name}: {} of about {}", size(bytes), size(expected))
        }
        _ => format!("  {name}: {}", size(bytes)),
    }
}

fn keys(keys: &[ConfigKey]) -> String {
    keys.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn report(
    report: &Report,
    applied: Option<&Applied>,
    restart_hint: bool,
    notes: &[Note],
    painter: Painter,
) -> String {
    let mut out = String::new();
    section(&mut out, painter, "Done");
    for (label, totals) in [("images", &report.images), ("volumes", &report.volumes)] {
        if totals.items > 0 {
            let _ = writeln!(
                out,
                "  {} {label}, {} in {:.1}s ({})",
                totals.items,
                size(totals.bytes),
                totals.elapsed.as_secs_f64(),
                rate(totals.bytes, totals.elapsed),
            );
        }
    }
    if report.removed_leftovers > 0 {
        let _ = writeln!(
            out,
            "  removed {} helper objects an earlier run left behind",
            report.removed_leftovers,
        );
    }
    if let Some(applied) = applied {
        if applied.changed.is_empty() {
            let _ = writeln!(out, "  settings: nothing changed");
        } else {
            let _ = writeln!(out, "  settings: set {}", keys(&applied.changed));
        }
        if !applied.kept.is_empty() {
            let _ = writeln!(
                out,
                "  settings: kept Wisp's value of {}",
                keys(&applied.kept),
            );
        }
        if restart_hint {
            let _ = writeln!(
                out,
                "  run `wisp restart` to apply the new daemon settings to the running engine",
            );
        }
    }
    let failed = report.failed();
    if failed > 0 {
        let _ = writeln!(
            out,
            "  {} {failed} items failed; run `wisp migrate` again to retry them",
            painter.paint(Tone::Bad, "!"),
        );
    }
    if !notes.is_empty() {
        section(&mut out, painter, "Next steps");
        for note in notes {
            let _ = writeln!(out, "  - {note}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use wisp_migrate::{
        MigrationState, Selection,
        containers::Recreation,
        inventory::{Container, EngineInfo, Image, Inventory, Volume},
        plan::Scope,
    };

    use super::*;

    #[test]
    fn outcomes_render_with_their_rate() {
        let copied = Outcome::Copied {
            bytes: 64 * 1024 * 1024,
            elapsed: Duration::from_secs(2),
        };
        assert_eq!(
            finished(ItemKind::Image, "alpine:latest", &copied, Painter::plain()),
            "copied image alpine:latest: 64.0MiB in 2.0s (32.0MiB/s)\n",
        );
        let failed = Outcome::Failed {
            error: "boom".to_owned(),
        };
        assert_eq!(
            finished(ItemKind::Volume, "pgdata", &failed, Painter::plain()),
            "failed volume pgdata: boom\n",
        );
        assert_eq!(
            progress("pgdata", 1024, Some(2048)),
            "  pgdata: 1.0KiB of about 2.0KiB",
        );
        let skipped = Outcome::Skipped {
            reason: wisp_migrate::run::SkipReason::Volume(
                wisp_migrate::plan::VolumeSkip::ExistsOnTarget,
            ),
        };
        assert!(
            finished(ItemKind::Volume, "pgdata", &skipped, Painter::plain())
                .starts_with("skipped volume pgdata: a volume of this name exists on Wisp"),
        );
        assert_eq!(rate(1, Duration::ZERO), "-");
        assert_eq!(size(132_193_832_960), "123.1GiB");
        assert_eq!(size(25), "25B");
    }

    fn engine(id: &str) -> EngineInfo {
        EngineInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            operating_system: "Docker Desktop".to_owned(),
            os_type: "linux".to_owned(),
            server_version: "24.0.7".to_owned(),
            api_version: "1.43".to_owned(),
            arch: "amd64".to_owned(),
            containerd_store: false,
        }
    }

    #[test]
    fn the_anonymous_volume_of_a_recreated_container_is_copied_and_says_by_whom() {
        let data = "a".repeat(64);
        let volume = Volume {
            name: data.clone(),
            driver: "local".to_owned(),
            labels: BTreeMap::new(),
            options: BTreeMap::new(),
            size: Some(25),
            created_at: None,
        };
        let source = Inventory {
            info: engine("DD"),
            images: vec![Image {
                id: format!("sha256:{}", "1".repeat(64)),
                repo_tags: vec!["postgres:18".to_owned()],
                repo_digests: Vec::new(),
                size: 8,
                labels: BTreeMap::new(),
            }],
            volumes: vec![volume],
            containers: vec![Container {
                id: "pg-id".to_owned(),
                name: "pg".to_owned(),
                image: "postgres:18".to_owned(),
                running: false,
                volumes: vec![data.clone()],
                labels: BTreeMap::new(),
                recreation: Some(Recreation::Possible {
                    warnings: Vec::new(),
                }),
            }],
        };
        let target = Inventory {
            info: engine("WISP"),
            images: Vec::new(),
            volumes: Vec::new(),
            containers: Vec::new(),
        };
        let selection = Selection {
            images: Scope::Nothing,
            containers: Scope::Only(BTreeSet::from(["pg".to_owned()])),
            ..Selection::default()
        };
        let state = MigrationState::new("DD", "WISP");
        let plan = Plan::compute(&source, &target, &state, &selection).unwrap();
        let space = Space {
            needed_bytes: 25,
            free_bytes: None,
        };
        let text = super::plan(&plan, None, false, space, "npipe", Painter::plain());
        assert!(
            text.contains(&format!("  copy  {data}  25B, used by pg\n")),
            "{text}",
        );
        assert!(
            text.contains("  create  pg  postgres:18 (stopped)\n"),
            "{text}",
        );
    }
}

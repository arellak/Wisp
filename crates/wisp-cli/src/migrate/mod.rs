//! `wisp migrate`: copies images, volumes and settings from Docker Desktop (GH-57). It shows
//! the plan first and only reads from Docker Desktop's engine and files. One run at a time:
//! a run holds the lock in Wisp's migration directory from the plan to the report.

pub mod render;

use std::{
    collections::BTreeSet,
    io::{BufRead, IsTerminal, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context as _, bail};
use clap::Args;
use serde::Serialize;
use serde_json::{Map, Value};
use wisp_agent_proto::daemon::ApplyMode;
use wisp_core::EngineState;
use wisp_migrate::{
    Engine, Host, Migration, Plan, Progress, Report, Selection, StateFile,
    endpoint::DESKTOP_LINUX_ENGINE,
    notes::{self, ClientConfig, Note},
    plan::Scope,
    run::new_run_id,
    settings::{Applied, ConfigKey, SettingsPlan, parse_object},
};

use crate::{
    output::{Painter, Tone, eprint, print, print_json},
    session::Session,
};
use render::Space;

#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// The engine to copy from: Docker Desktop's Linux engine, or any Docker host
    #[arg(long, value_name = "HOST", default_value = DESKTOP_LINUX_ENGINE)]
    pub from: String,
    /// Show what would be migrated and stop
    #[arg(long)]
    pub dry_run: bool,
    /// Do not ask before migrating
    #[arg(short, long)]
    pub yes: bool,
    /// Print machine-readable JSON instead of text
    #[arg(long)]
    pub json: bool,
    /// Only this image (repo:tag or ID); repeat for more
    #[arg(long = "image", value_name = "REF", conflicts_with = "no_images")]
    pub images: Vec<String>,
    /// Only this volume; repeat for more
    #[arg(long = "volume", value_name = "NAME", conflicts_with = "no_volumes")]
    pub volumes: Vec<String>,
    /// Leave all images out
    #[arg(long)]
    pub no_images: bool,
    /// Leave all volumes out
    #[arg(long)]
    pub no_volumes: bool,
    /// Leave the settings out
    #[arg(long)]
    pub no_settings: bool,
    /// Also copy untagged images
    #[arg(long)]
    pub include_dangling: bool,
    /// Also copy anonymous volumes
    #[arg(long)]
    pub include_anonymous: bool,
    /// Also copy volumes that running containers use; the copy may be inconsistent
    #[arg(long)]
    pub include_in_use: bool,
    /// Replace volumes that already exist on Wisp, and move tags Wisp gives to other images
    #[arg(long)]
    pub overwrite: bool,
    /// Forget what earlier runs recorded, even a damaged record, and start over
    #[arg(long)]
    pub fresh: bool,
    /// Docker Desktop's settings file [default: %APPDATA%\Docker\settings-store.json, else settings.json]
    #[arg(long, value_name = "PATH")]
    pub desktop_settings: Option<PathBuf>,
    /// Docker Desktop's daemon.json [default: %USERPROFILE%\.docker\daemon.json]
    #[arg(long, value_name = "PATH")]
    pub daemon_json: Option<PathBuf>,
}

impl MigrateArgs {
    fn selection(&self) -> Selection {
        let scope = |none: bool, names: &[String]| match (none, names.is_empty()) {
            (true, _) => Scope::Nothing,
            (false, true) => Scope::All,
            (false, false) => Scope::Only(names.iter().cloned().collect::<BTreeSet<_>>()),
        };
        Selection {
            images: scope(self.no_images, &self.images),
            volumes: scope(self.no_volumes, &self.volumes),
            include_dangling: self.include_dangling,
            include_anonymous: self.include_anonymous,
            include_in_use: self.include_in_use,
            overwrite: self.overwrite,
        }
    }
}

#[derive(Debug, Serialize)]
struct PlanOutput<'a> {
    source: &'a str,
    plan: &'a Plan,
    settings: Option<&'a SettingsPlan>,
    space: Space,
    notes: &'a [Note],
}

#[derive(Debug, Serialize)]
struct RunOutput<'a> {
    report: &'a Report,
    settings_changed: Vec<ConfigKey>,
    settings_kept: Vec<ConfigKey>,
    notes: &'a [Note],
}

pub async fn run(session: &Session, args: MigrateArgs) -> anyhow::Result<u8> {
    let painter = Painter::ansi();
    let source_host: Host = args.from.parse()?;
    let source = Engine::connect(&source_host)?;
    let source_inventory = source.inventory().await.with_context(|| {
        format!("cannot read the engine at {source_host}; start Docker Desktop (without updating it) and try again")
    })?;

    let client = session.connect_or_launch().await?;
    if client.get_state().await? != EngineState::Running {
        if !args.json {
            eprint(&format!(
                "{}\n",
                painter.paint(Tone::Dim, "Starting Wisp's engine..."),
            ));
        }
        client.start_engine().await?;
    }
    let target = Engine::connect(&Host::named_pipe(&session.docker_pipe))?;
    let target_inventory = target.inventory().await?;

    let state_file = StateFile::in_data_dir(&session.paths.data_dir);
    let _lock = if args.dry_run {
        None
    } else {
        Some(state_file.lock()?)
    };
    let state = state_file.open(
        &source_inventory.info.id,
        &target_inventory.info.id,
        args.fresh,
    )?;
    let plan = Plan::compute(
        &source_inventory,
        &target_inventory,
        &state,
        &args.selection(),
    )?;
    let settings = if args.no_settings {
        None
    } else {
        Some(settings_plan(&args)?)
    };
    let notes = notes::notes(&plan, &client_config());
    let space = Space {
        needed_bytes: plan.bytes_to_copy(),
        free_bytes: free_space(&session.paths.data_dir),
    };

    if args.json && args.dry_run {
        print_json(&PlanOutput {
            source: &args.from,
            plan: &plan,
            settings: settings.as_ref(),
            space,
            notes: &notes,
        })?;
        return Ok(0);
    }
    if !args.json {
        print(&render::plan(
            &plan,
            settings.as_ref(),
            space,
            &args.from,
            painter,
        ));
    }
    if args.dry_run {
        return Ok(0);
    }
    if !space.is_enough() {
        bail!("not enough free disk space; free some space or migrate fewer images and volumes");
    }
    let settings_work = settings
        .as_ref()
        .is_some_and(|s| !s.daemon.is_empty() || s.resources.apply);
    if !plan.has_work() && !settings_work {
        if !args.json {
            print("\nNothing to migrate.\n");
        }
        return finish(&args, &Report::default(), None, false, &notes, painter);
    }
    if !args.yes && !confirm()? {
        print("Cancelled.\n");
        return Ok(1);
    }

    let mut migration = Migration {
        source: &source,
        target: &target,
        state_file: &state_file,
        state,
        run_id: new_run_id(),
    };
    let expected = AtomicU64::new(0);
    let interactive = !args.json && std::io::stderr().is_terminal();
    let observer = |progress: Progress<'_>| {
        if args.json {
            return;
        }
        match progress {
            Progress::Started { expected_bytes, .. } => {
                expected.store(expected_bytes.unwrap_or(0), Ordering::Relaxed)
            }
            Progress::Bytes { name, bytes, .. } if interactive => {
                let expected = Some(expected.load(Ordering::Relaxed));
                eprint(&format!(
                    "\r\x1b[K{}",
                    render::progress(name, bytes, expected),
                ));
            }
            Progress::Bytes { .. } => {}
            Progress::Finished {
                kind,
                name,
                outcome,
            } => {
                if interactive {
                    eprint("\r\x1b[K");
                }
                print(&render::finished(kind, name, outcome, painter));
            }
        }
    };
    if !args.json {
        print("\n");
    }
    let report = tokio::select! {
        report = migration.execute(&plan, &observer) => report?,
        _ = tokio::signal::ctrl_c() => {
            eprint("\nInterrupted; removing helper containers...\n");
            let _ = migration.remove_leftovers().await;
            bail!("interrupted; run `wisp migrate` again to resume");
        }
    };

    let mut restart_hint = false;
    let applied = match settings.as_ref().filter(|_| settings_work) {
        Some(settings) => {
            let current = client.get_config().await?;
            let applied = settings
                .apply(&current)
                .context("cannot merge Docker Desktop's settings into Wisp's")?;
            if !applied.changed.is_empty() {
                client.set_config(applied.config.clone()).await?;
                restart_hint = applied.mode == ApplyMode::Restart;
            }
            Some(applied)
        }
        None => None,
    };
    finish(
        &args,
        &report,
        applied.as_ref(),
        restart_hint,
        &notes,
        painter,
    )
}

fn finish(
    args: &MigrateArgs,
    report: &Report,
    applied: Option<&Applied>,
    restart_hint: bool,
    notes: &[Note],
    painter: Painter,
) -> anyhow::Result<u8> {
    if args.json {
        print_json(&RunOutput {
            report,
            settings_changed: applied.map(|a| a.changed.clone()).unwrap_or_default(),
            settings_kept: applied.map(|a| a.kept.clone()).unwrap_or_default(),
            notes,
        })?;
    } else {
        print(&render::report(
            report,
            applied,
            restart_hint,
            notes,
            painter,
        ));
    }
    Ok(if report.failed() > 0 { 1 } else { 0 })
}

fn confirm() -> anyhow::Result<bool> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        bail!("pass --yes to migrate without a prompt, or --dry-run to only see the plan");
    }
    eprint("\nMigrate now? Docker Desktop's data is only read. [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

fn settings_plan(args: &MigrateArgs) -> anyhow::Result<SettingsPlan> {
    let desktop = match &args.desktop_settings {
        Some(path) => {
            Some(read_object(path)?.with_context(|| format!("{} does not exist", path.display()))?)
        }
        None => default_desktop_settings()?,
    };
    let daemon_path = args.daemon_json.clone().or_else(default_daemon_json);
    let daemon_json = match daemon_path {
        Some(path) => read_object(&path)?,
        None => None,
    };
    Ok(SettingsPlan::compute(
        desktop.as_ref(),
        daemon_json.as_ref(),
    ))
}

fn read_object(path: &Path) -> anyhow::Result<Option<Map<String, Value>>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            Ok(Some(parse_object(&text).with_context(|| {
                format!("{} is not a JSON object", path.display())
            })?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// `settings-store.json` replaced `settings.json` in Docker Desktop 4.35.
fn default_desktop_settings() -> anyhow::Result<Option<Map<String, Value>>> {
    let Some(appdata) = std::env::var_os("APPDATA").filter(|dir| !dir.is_empty()) else {
        return Ok(None);
    };
    let dir = PathBuf::from(appdata).join("Docker");
    for name in ["settings-store.json", "settings.json"] {
        if let Some(settings) = read_object(&dir.join(name))? {
            return Ok(Some(settings));
        }
    }
    Ok(None)
}

/// Docker Desktop's Linux engine reads `daemon.json` from `.docker` in the profile, whatever
/// `DOCKER_CONFIG` says.
fn default_daemon_json() -> Option<PathBuf> {
    std::env::home_dir()
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join(".docker").join("daemon.json"))
}

fn client_config() -> ClientConfig {
    let Ok(dir) = wisp_engine::context::docker_config_dir() else {
        return ClientConfig::default();
    };
    let Ok(file) = wisp_engine::context::ConfigFile::load(&dir) else {
        return ClientConfig::default();
    };
    let config = file.config;
    let strings = |key: &str| -> Vec<(String, String)> {
        config
            .other
            .get(key)
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    };
    ClientConfig {
        creds_store: config.creds_store.clone(),
        cred_helpers: strings("credHelpers").into_iter().collect(),
        registries: strings("auths")
            .into_iter()
            .map(|(registry, _)| registry)
            .collect(),
        current_context: config.current_context().map(str::to_owned),
    }
}

fn free_space(data_dir: &Path) -> Option<u64> {
    let existing = data_dir.ancestors().find(|dir| dir.exists())?;
    wisp_platform::disk::drive_space(existing)
        .ok()
        .map(|space| space.free_bytes)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};

    fn args(argv: &[&str]) -> MigrateArgs {
        let mut full = vec!["wisp", "migrate"];
        full.extend_from_slice(argv);
        match Cli::try_parse_from(full).unwrap().command {
            Command::Migrate(args) => *args,
            other => panic!("not migrate: {other:?}"),
        }
    }

    #[test]
    fn flags_build_the_selection() {
        let default = args(&[]);
        assert_eq!(default.from, DESKTOP_LINUX_ENGINE);
        assert_eq!(default.selection(), Selection::default());
        let picked = args(&[
            "--image",
            "alpine",
            "--image",
            "busybox:1",
            "--no-volumes",
            "--overwrite",
        ]);
        assert_eq!(
            picked.selection().images,
            Scope::Only(BTreeSet::from([
                "alpine".to_owned(),
                "busybox:1".to_owned()
            ])),
        );
        assert_eq!(picked.selection().volumes, Scope::Nothing);
        assert!(picked.selection().overwrite);
        assert!(Cli::try_parse_from(["wisp", "migrate", "--no-images", "--image", "x"]).is_err());
    }

    #[test]
    fn json_objects_are_read_with_a_bom_and_missing_files_are_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings-store.json");
        std::fs::write(&path, "\u{feff}{\"Cpus\": 2}").unwrap();
        assert_eq!(read_object(&path).unwrap().unwrap()["Cpus"], 2);
        assert!(
            read_object(&dir.path().join("missing.json"))
                .unwrap()
                .is_none(),
        );
        std::fs::write(&path, "[]").unwrap();
        assert!(read_object(&path).is_err());
    }
}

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
use wisp_agent_proto::daemon::ApplyMode;
use wisp_core::{EngineState, Paths};
use wisp_engine::context::{
    ConfigFile, DockerConfig, SaveOutcome, docker_config_dir, switch_desktop_helper,
    uses_desktop_helper,
};
use wisp_migrate::{
    Engine, Host, Migration, Plan, Progress, Report, Selection, Space, StateFile,
    desktop::{self, DesktopDirs},
    endpoint::DESKTOP_LINUX_ENGINE,
    notes::{self, ClientConfig, Note},
    plan::Scope,
    run::new_run_id,
    settings::{Applied, ConfigKey, SettingsPlan},
    stall::STALL_TIMEOUT,
};
use wisp_platform::wsl::{self, DistroName};

use crate::{
    output::{Painter, Tone, eprint, print, print_json},
    session::Session,
};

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
    /// Recreate Docker Desktop's standalone containers on Wisp, stopped
    #[arg(long, conflicts_with = "container")]
    pub containers: bool,
    /// Recreate only this standalone container, stopped; repeat for more
    #[arg(long = "container", value_name = "NAME")]
    pub container: Vec<String>,
    /// Leave credsStore and credHelpers in config.json as they are
    #[arg(long)]
    pub keep_creds_store: bool,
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
        let containers = match (self.containers, self.container.is_empty()) {
            (true, _) => Scope::All,
            (false, true) => Scope::Nothing,
            (false, false) => Scope::Only(self.container.iter().cloned().collect()),
        };
        Selection {
            images: scope(self.no_images, &self.images),
            volumes: scope(self.no_volumes, &self.volumes),
            containers,
            include_dangling: self.include_dangling,
            include_anonymous: self.include_anonymous,
            in_use: if self.include_in_use {
                Scope::All
            } else {
                Scope::Nothing
            },
            overwrite: self.overwrite,
        }
    }
}

#[derive(Debug, Serialize)]
struct PlanOutput<'a> {
    source: &'a str,
    plan: &'a Plan,
    settings: Option<&'a SettingsPlan>,
    switch_credentials: bool,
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
    let docker_config = docker_config();
    let switch_credentials = !args.keep_creds_store
        && docker_config
            .as_ref()
            .is_some_and(|(_, config)| uses_desktop_helper(config));
    let mut notes = notes::notes(
        &plan,
        &docker_config
            .as_ref()
            .map(|(_, config)| client_config(config))
            .unwrap_or_default(),
    );
    let space = space(
        plan.bytes_to_copy(),
        &session.paths,
        &session.distro,
        wisp_platform::disk::free_bytes,
    );

    if args.json && args.dry_run {
        print_json(&PlanOutput {
            source: &args.from,
            plan: &plan,
            settings: settings.as_ref(),
            switch_credentials,
            space,
            notes: &notes,
        })?;
        return Ok(0);
    }
    if !args.json {
        print(&render::plan(
            &plan,
            settings.as_ref(),
            switch_credentials,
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
    if !plan.has_work() && !settings_work && !switch_credentials {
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
        stall_timeout: STALL_TIMEOUT,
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

    if let Some((dir, _)) = docker_config.as_ref().filter(|_| switch_credentials) {
        match switch_desktop_helper(dir) {
            Ok(switched) if switched.changed() => {
                let backup = match switched.saved {
                    SaveOutcome::Written { backup } => backup,
                    SaveOutcome::Unchanged => None,
                };
                notes::credentials_switched(&mut notes, switched.registries, backup);
            }
            Ok(_) => {}
            Err(error) => eprint(&format!(
                "{} config.json keeps the desktop credential helper: {:#}\n",
                painter.paint(Tone::Warn, "!"),
                anyhow::Error::from(error),
            )),
        }
    }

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
    let dirs = DesktopDirs::from_env();
    let desktop = match &args.desktop_settings {
        Some(path) => Some(
            desktop::read_object(path)?
                .with_context(|| format!("{} does not exist", path.display()))?,
        ),
        None => dirs.desktop_settings()?.map(|found| found.settings),
    };
    let daemon_json = match args.daemon_json.clone().or_else(|| dirs.daemon_json()) {
        Some(path) => desktop::read_object(&path)?,
        None => None,
    };
    Ok(SettingsPlan::compute(
        desktop.as_ref(),
        daemon_json.as_ref(),
    ))
}

/// The docker CLI's config directory and `config.json`, if it can be read.
fn docker_config() -> Option<(PathBuf, DockerConfig)> {
    let dir = docker_config_dir().ok()?;
    let config = ConfigFile::load(&dir).ok()?.config;
    Some((dir, config))
}

fn client_config(config: &DockerConfig) -> ClientConfig {
    ClientConfig::from_parts(
        config.creds_store.clone(),
        config.current_context().map(str::to_owned),
        &config.other,
    )
}

/// Checked on the drive of Wisp's disk, which grows by what the migration writes.
fn space(
    needed_bytes: u64,
    paths: &Paths,
    distro: &DistroName,
    free_bytes: impl Fn(&Path) -> Option<u64>,
) -> Space {
    Space {
        needed_bytes,
        free_bytes: free_bytes(&wsl::disk_dir(paths, distro)),
    }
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
    fn containers_are_recreated_only_on_request() {
        assert_eq!(args(&[]).selection().containers, Scope::Nothing);
        assert_eq!(args(&["--containers"]).selection().containers, Scope::All);
        assert_eq!(
            args(&["--container", "web"]).selection().containers,
            Scope::Only(BTreeSet::from(["web".to_owned()])),
        );
        assert!(!args(&[]).keep_creds_store);
        assert!(
            Cli::try_parse_from(["wisp", "migrate", "--containers", "--container", "x"]).is_err(),
        );
    }

    const GIB: u64 = 1 << 30;

    /// GH-187: the data directory on C:, the disk moved to D:.
    #[test]
    fn the_space_check_follows_the_moved_disk() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path().join("C").join("wisp"), PathBuf::new());
        let distro = DistroName::new("wisp-test-migrate-space").unwrap();
        let disk = root.path().join("D").join("wisp-disk");
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        std::fs::write(
            paths.state_dir().join(format!("{distro}.location")),
            disk.to_str().unwrap(),
        )
        .unwrap();
        let drive = |path: &Path| {
            if path.starts_with(root.path().join("D")) {
                "D"
            } else {
                "C"
            }
        };

        let small_d = |path: &Path| Some(if drive(path) == "D" { GIB } else { 10 * GIB });
        let checked = space(2 * GIB, &paths, &distro, small_d);
        assert_eq!(checked.free_bytes, Some(GIB));
        assert!(!checked.is_enough());

        let large_d = |path: &Path| Some(if drive(path) == "D" { 10 * GIB } else { GIB });
        let checked = space(2 * GIB, &paths, &distro, large_d);
        assert_eq!(checked.free_bytes, Some(10 * GIB));
        assert!(checked.is_enough());
    }
}

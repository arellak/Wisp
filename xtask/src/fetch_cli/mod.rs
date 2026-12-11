pub mod versions;

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, ensure};

use crate::{
    download::{Artifact, fetch},
    util::{output, workspace_root},
};
use versions::CliVersions;

#[derive(clap::Args)]
pub struct FetchCliArgs {
    /// Release architecture. ARM64 outputs default to dist/arm64.
    #[arg(long, value_enum, default_value = "x64")]
    arch: crate::arch::Arch,
    /// Output directory [default: <workspace>/dist]
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// Do not run the placed binaries to check their versions
    #[arg(long)]
    no_verify: bool,
}

impl FetchCliArgs {
    pub fn into_dir(out: PathBuf, arch: crate::arch::Arch) -> Self {
        Self {
            arch,
            out: Some(out),
            no_verify: false,
        }
    }
}

struct Placed {
    name: &'static str,
    version: String,
    path: PathBuf,
}

pub fn run(args: FetchCliArgs) -> anyhow::Result<()> {
    let root = workspace_root();
    let versions = CliVersions::for_arch(&root, args.arch)?;
    let out_dir = match args.out {
        Some(dir) => std::path::absolute(dir)?,
        None => args.arch.dir(root.join("dist")),
    };
    let downloads = args.arch.dir(root.join(".cache")).join("downloads");
    let bin = out_dir.join("bin");
    let plugins = out_dir.join("cli-plugins");
    for dir in [&bin, &plugins] {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }

    println!("==> fetch pinned docker CLI bundle");
    let docker_zip = fetch(&versions.docker.archive, &downloads)?;
    let docker = bin.join("docker.exe");
    extract_member(&docker_zip, &versions.docker.member, &docker)?;

    let mut placed = vec![Placed {
        name: "docker",
        version: versions.docker.version.clone(),
        path: docker,
    }];
    for (name, tool, dest) in [
        (
            "compose",
            &versions.compose,
            plugins.join("docker-compose.exe"),
        ),
        (
            "buildx",
            &versions.buildx,
            plugins.join("docker-buildx.exe"),
        ),
        (
            "credential-wincred",
            &versions.credential_helpers,
            bin.join("docker-credential-wincred.exe"),
        ),
    ] {
        install(&tool.binary, &downloads, &dest)?;
        placed.push(Placed {
            name,
            version: tool.version.clone(),
            path: dest,
        });
    }

    println!();
    for item in &placed {
        args.arch.check_exe(&item.path)?;
        println!(
            "{:<20} {:<10} {}",
            item.name,
            item.version,
            item.path.display(),
        );
    }

    if args.no_verify {
        return Ok(());
    }
    if !args.arch.native() {
        println!("skipping execution of non-native CLI binaries");
        return Ok(());
    }
    if !cfg!(windows) {
        println!("not on Windows, skipping the version check of the .exe files");
        return Ok(());
    }
    verify(&root, &bin, &plugins, &versions)
}

fn install(artifact: &Artifact, downloads: &Path, dest: &Path) -> anyhow::Result<()> {
    let source = fetch(artifact, downloads)?;
    let partial = partial_path(dest);
    fs::copy(&source, &partial)
        .with_context(|| format!("cannot copy {} to {}", source.display(), partial.display()))?;
    replace(&partial, dest)
}

fn extract_member(archive: &Path, member: &str, dest: &Path) -> anyhow::Result<()> {
    let file = File::open(archive).with_context(|| format!("cannot open {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("{} is not a zip archive", archive.display()))?;
    let mut entry = zip
        .by_name(member)
        .with_context(|| format!("{} has no {member}", archive.display()))?;
    let partial = partial_path(dest);
    let mut out =
        File::create(&partial).with_context(|| format!("cannot create {}", partial.display()))?;
    io::copy(&mut entry, &mut out)
        .with_context(|| format!("cannot extract {member} from {}", archive.display()))?;
    drop(out);
    replace(&partial, dest)
}

fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

fn replace(partial: &Path, dest: &Path) -> anyhow::Result<()> {
    fs::rename(partial, dest).with_context(|| {
        fs::remove_file(partial).ok();
        format!(
            "cannot move {} to {} (is it running?)",
            partial.display(),
            dest.display(),
        )
    })
}

/// Runs each binary with a throwaway DOCKER_CONFIG, so the user's own ~/.docker is never read.
fn verify(root: &Path, bin: &Path, plugins: &Path, versions: &CliVersions) -> anyhow::Result<()> {
    println!();
    println!("==> check versions");
    let config_dir = root.join(".cache").join("fetch-cli").join("docker-config");
    if config_dir.exists() {
        fs::remove_dir_all(&config_dir)
            .with_context(|| format!("cannot clear {}", config_dir.display()))?;
    }
    fs::create_dir_all(&config_dir)
        .with_context(|| format!("cannot create {}", config_dir.display()))?;
    let config = serde_json::json!({ "cliPluginsExtraDirs": [plugins] });
    fs::write(
        config_dir.join("config.json"),
        serde_json::to_vec_pretty(&config)?,
    )
    .context("cannot write the test config.json")?;

    let docker = bin.join("docker.exe");
    let checks: [(PathBuf, &[&str], &str); 4] = [
        (docker.clone(), &["--version"], &versions.docker.version),
        (
            docker.clone(),
            &["compose", "version"],
            &versions.compose.version,
        ),
        (docker, &["buildx", "version"], &versions.buildx.version),
        (
            bin.join("docker-credential-wincred.exe"),
            &["version"],
            &versions.credential_helpers.version,
        ),
    ];
    for (program, args, expected) in checks {
        let mut cmd = Command::new(&program);
        cmd.args(args)
            .env("DOCKER_CONFIG", &config_dir)
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_CLI_PLUGIN_EXTRA_DIRS");
        let stdout = output(cmd)?;
        let line = stdout.trim();
        println!("    {line}");
        ensure!(
            line.contains(expected),
            "{} {} does not report version {expected}",
            program.display(),
            args.join(" "),
        );
    }
    Ok(())
}

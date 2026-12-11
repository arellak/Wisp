mod agent;
mod fetch;
mod manifest;
mod stage;
mod versions;
mod wsl_builder;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, bail, ensure};

use crate::{util::workspace_root, wsl};
use fetch::{fetch, sha256_file};
use manifest::Manifest;
use stage::Inputs;
use versions::Versions;

const MAX_TARBALL_BYTES: u64 = 120 * 1000 * 1000;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[derive(clap::Args)]
pub struct BuildDistroArgs {
    /// Use this prebuilt x86_64-unknown-linux-musl wisp-agent instead of cross-building it
    #[arg(long, value_name = "PATH")]
    agent: Option<PathBuf>,
    /// Output directory [default: <workspace>/dist]
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// Fail unless the file list and hashes match the previous build's manifest in the output directory
    #[arg(long)]
    verify_reproducible: bool,
}

pub fn run(args: BuildDistroArgs) -> anyhow::Result<()> {
    ctrlc::set_handler(|| {
        if !INTERRUPTED.swap(true, Ordering::SeqCst) {
            eprintln!("\ninterrupted, cleaning up the build distro");
        }
    })
    .context("cannot install the Ctrl+C handler")?;

    let root = workspace_root();
    let versions = Versions::load(&root.join("distro").join("versions.toml"))?;
    let version = &versions.distro.version;
    let out_dir = match args.out {
        Some(dir) => std::path::absolute(dir)?,
        None => root.join("dist"),
    };
    let cache = root.join(".cache");
    println!(
        "wisp distro {version}: Alpine {}, Moby {}",
        versions.alpine.version, versions.moby.version,
    );
    warn_about_stale_build_distros();

    step("fetch pinned inputs");
    let downloads = cache.join("downloads");
    let minirootfs = fetch(&versions.alpine.minirootfs, &downloads)?;
    check_interrupted()?;
    let moby_bundle = fetch(&versions.moby.bundle, &downloads)?;
    check_interrupted()?;

    let agent = match args.agent {
        Some(path) => {
            let path = std::path::absolute(path)?;
            let mut magic = [0u8; 4];
            fs::File::open(&path)
                .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic))
                .with_context(|| format!("cannot read --agent {}", path.display()))?;
            ensure!(
                magic == *b"\x7fELF",
                "--agent {} is not a Linux ELF binary",
                path.display(),
            );
            step(&format!("use prebuilt wisp-agent {}", path.display()));
            path
        }
        None => {
            step("cross-build wisp-agent");
            agent::cross_build()?
        }
    };
    check_interrupted()?;
    let inputs = Inputs {
        minirootfs,
        moby_bundle,
        agent,
    };

    fs::create_dir_all(&out_dir).with_context(|| format!("cannot create {}", out_dir.display()))?;
    let stem = format!("wisp-distro-{version}");
    let tarball = out_dir.join(format!("{stem}.tar.gz"));
    let partial = out_dir.join(format!("{stem}.tar.gz.part"));
    let manifest = out_dir.join(format!("{stem}.manifest.txt"));
    fs::remove_file(&partial).ok();

    let name = format!("wisp-build-{}", wsl::random_suffix());
    let work = cache.join("build").join(&name);
    let built = wsl_builder::build(&name, &work, &versions, &inputs, &partial);
    if work.exists() {
        fs::remove_dir_all(&work).ok();
    }
    if let Err(err) = built {
        fs::remove_file(&partial).ok();
        return Err(err);
    }
    fs::rename(&partial, &tarball)
        .with_context(|| format!("cannot move the export to {}", tarball.display()))?;

    report(&tarball, &manifest, args.verify_reproducible)
}

fn report(tarball: &Path, manifest_path: &Path, verify_reproducible: bool) -> anyhow::Result<()> {
    step("write manifest");
    let manifest = Manifest::from_tarball(tarball)?;
    let previous = fs::read_to_string(manifest_path)
        .ok()
        .map(|text| Manifest::parse(&text));
    fs::write(manifest_path, manifest.to_text())
        .with_context(|| format!("cannot write {}", manifest_path.display()))?;
    let size = fs::metadata(tarball)?.len();

    println!();
    println!("tarball   {}", tarball.display());
    println!("size      {:.1} MB ({size} bytes)", size as f64 / 1e6);
    println!("sha256    {}", sha256_file(tarball)?);
    println!(
        "manifest  {} ({} entries)",
        manifest_path.display(),
        manifest.len(),
    );

    match previous {
        Some(previous) => {
            let differences = previous.diff(&manifest);
            if differences.is_empty() {
                println!("reproducible: file list and hashes match the previous manifest");
            } else {
                println!(
                    "{} entries differ from the previous manifest:",
                    differences.len(),
                );
                for difference in differences.iter().take(40) {
                    println!(
                        "  {}\n    before: {}\n    after:  {}",
                        difference.path,
                        difference.before.as_deref().unwrap_or("(missing)"),
                        difference.after.as_deref().unwrap_or("(missing)"),
                    );
                }
                if verify_reproducible {
                    bail!("the build is not reproducible");
                }
            }
        }
        None if verify_reproducible => bail!(
            "--verify-reproducible needs a previous manifest; run the build again to compare against this one"
        ),
        None => {}
    }

    if size > MAX_TARBALL_BYTES {
        bail!("the tarball is {size} bytes, over the {MAX_TARBALL_BYTES}-byte budget of GH-22");
    }
    Ok(())
}

fn warn_about_stale_build_distros() {
    let Ok(names) = wsl::list_distros() else {
        return;
    };
    let stale: Vec<String> = names
        .into_iter()
        .filter(|name| name.starts_with("wisp-build-"))
        .collect();
    if !stale.is_empty() {
        eprintln!(
            "warning: build distros from earlier runs are still registered: {}\n         \
             if no other build is running, remove them with `wsl --unregister <name>`",
            stale.join(", "),
        );
    }
}

fn step(message: &str) {
    println!("==> {message}");
}

fn check_interrupted() -> anyhow::Result<()> {
    if INTERRUPTED.load(Ordering::SeqCst) {
        bail!("interrupted");
    }
    Ok(())
}

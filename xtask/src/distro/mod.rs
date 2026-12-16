mod agent;
mod fast_disk;
mod fast_nft;
mod manifest;
mod normalize;
mod stage;
pub mod versions;
mod wsl_builder;

pub(crate) use agent::check_fast_nft;
pub(crate) use agent::check_static as check_agent;
#[cfg(test)]
pub(crate) use agent::tests::agent_fixture;
#[cfg(test)]
pub(crate) use agent::tests::fast_nft_fixture;

use std::{
    fmt, fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, bail};

use crate::{
    download::{fetch, sha256_file},
    util::workspace_root,
    wsl,
};
use manifest::Manifest;
use stage::Inputs;
use versions::Versions;

const MAX_TARBALL_BYTES: u64 = 120 * 1000 * 1000;
const RUNTIME_BIN: &str = "containerd-shim-wisp-v2";

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[derive(clap::Args)]
pub struct BuildDistroArgs {
    /// Release architecture. ARM64 outputs default to dist/arm64.
    #[arg(long, value_enum, default_value = "x64")]
    arch: crate::arch::Arch,
    /// Use a prebuilt static musl wisp-agent and the containerd-shim-wisp-v2 next to it
    #[arg(long, value_name = "PATH")]
    agent: Option<PathBuf>,
    /// Output directory [default: <workspace>/dist]
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// Optimize the guest agent and shim for speed and place the bundle in dist/fast
    #[arg(long)]
    fast_profile: bool,
    /// Also build an ext4 Fast Commit VHDX for the offline x64 Fast profile
    #[arg(long, requires = "fast_profile", conflicts_with = "fast_egress")]
    fast_disk: bool,
    /// Use the fast build with a userspace network helper in dist/fast-egress
    #[arg(long)]
    fast_egress: bool,
    /// Fail unless the file list and hashes match the previous build's manifest in the output directory
    #[arg(long)]
    verify_reproducible: bool,
}

pub fn default_tarball(arch: crate::arch::Arch) -> anyhow::Result<PathBuf> {
    let root = workspace_root();
    let versions = Versions::load(&root.join("distro").join("versions.toml"))?;
    Ok(arch
        .dir(root.join("dist"))
        .join(format!("wisp-distro-{}.tar.gz", versions.distro.version)))
}

pub fn run(args: BuildDistroArgs) -> anyhow::Result<()> {
    if args.fast_disk && args.arch != crate::arch::Arch::X64 {
        bail!("--fast-disk requires --arch x64");
    }
    ctrlc::set_handler(|| {
        if !INTERRUPTED.swap(true, Ordering::SeqCst) {
            eprintln!("\ninterrupted, cleaning up the build distro");
        }
    })
    .context("cannot install the Ctrl+C handler")?;

    let root = workspace_root();
    args.arch.require_native()?;
    let versions = Versions::for_arch(&root, args.arch)?;
    let version = &versions.distro.version;
    let out_dir = match args.out {
        Some(dir) => std::path::absolute(dir)?,
        None if args.fast_egress => args.arch.dir(root.join("dist")).join("fast-egress"),
        None if args.fast_profile => args.arch.dir(root.join("dist")).join("fast"),
        None => args.arch.dir(root.join("dist")),
    };
    let cache = args.arch.dir(root.join(".cache"));
    println!(
        "wisp distro {version}: Alpine {}, Moby {}, crun {}",
        versions.alpine.version, versions.moby.version, versions.crun.version,
    );
    warn_about_stale_build_distros();

    step("fetch pinned inputs");
    let downloads = cache.join("downloads");
    let stem = format!("wisp-distro-{version}");
    let disk = args
        .fast_disk
        .then(|| fast_disk::Builder::prepare(&downloads.join("fast-disk"), &out_dir, &stem))
        .transpose()?;
    let minirootfs = fetch(&versions.alpine.minirootfs, &downloads)?;
    check_interrupted()?;
    let moby_bundle = fetch(&versions.moby.bundle, &downloads)?;
    check_interrupted()?;
    let crun = fetch(&versions.crun.binary, &downloads)?;
    agent::check_static(args.arch, &fs::read(&crun)?)
        .with_context(|| format!("{} cannot be used", crun.display()))?;
    check_interrupted()?;
    let slirp4netns = if args.fast_egress {
        let version = &versions.slirp4netns.version;
        step(&format!("fetch slirp4netns {version}"));
        let binary = fetch(&versions.slirp4netns.binary, &downloads)?;
        agent::check_static(args.arch, &fs::read(&binary)?)
            .with_context(|| format!("{} cannot be used", binary.display()))?;
        check_interrupted()?;
        Some(binary)
    } else {
        None
    };

    let agent = match args.agent {
        Some(path) => {
            let path = std::path::absolute(path)?;
            let binary = fs::read(&path)
                .with_context(|| format!("cannot read --agent {}", path.display()))?;
            agent::check_static(args.arch, &binary)
                .with_context(|| format!("--agent {} cannot be used", path.display()))?;
            step(&format!("use prebuilt wisp-agent {}", path.display()));
            path
        }
        None => {
            step("cross-build wisp-agent and containerd-shim-wisp-v2");
            agent::cross_build(args.arch, args.fast_profile || args.fast_egress)?
        }
    };
    let runtime = agent.with_file_name(RUNTIME_BIN);
    let binary = fs::read(&runtime)
        .with_context(|| format!("cannot read Wisp runtime {}", runtime.display()))?;
    agent::check_static(args.arch, &binary)
        .with_context(|| format!("{} cannot be used", runtime.display()))?;
    check_interrupted()?;
    let fast_nft = if args.fast_profile && !args.fast_egress && args.arch == crate::arch::Arch::X64
    {
        step("build the offline Fast nftables helper against the guest's musl");
        Some(fast_nft::build(&minirootfs, &cache)?)
    } else {
        None
    };
    let inputs = Inputs {
        minirootfs,
        moby_bundle,
        crun,
        slirp4netns,
        fast_nft,
        agent,
        runtime,
    };

    fs::create_dir_all(&out_dir).with_context(|| format!("cannot create {}", out_dir.display()))?;
    let tarball = Output::new(&out_dir, &stem, "tar.gz");
    let manifest = Output::new(&out_dir, &stem, "manifest.txt");
    tarball.discard_new();
    manifest.discard_new();

    let name = format!("wisp-test-build-{}", wsl::random_suffix());
    let work = cache.join("build").join(&name);
    let built =
        wsl_builder::build(&name, &work, &versions, &inputs, &tarball.new).and_then(|guest| {
            // Only a disk build needs the disposable guest after normalization.
            let disk = disk.map(|builder| (builder, guest));
            finish(&tarball, &manifest, args.verify_reproducible, disk)
        });
    if work.exists() {
        fs::remove_dir_all(&work).ok();
    }
    if built.is_err() {
        tarball.discard_new();
        manifest.discard_new();
    }
    built
}

struct Output {
    path: PathBuf,
    new: PathBuf,
    rejected: PathBuf,
}

impl Output {
    fn new(dir: &Path, stem: &str, extension: &str) -> Self {
        Self {
            path: dir.join(format!("{stem}.{extension}")),
            new: dir.join(format!("{stem}.{extension}.new")),
            rejected: dir.join(format!("{stem}.rejected.{extension}")),
        }
    }

    fn discard_new(&self) {
        fs::remove_file(&self.new).ok();
    }

    fn publish(&self) -> anyhow::Result<()> {
        fs::rename(&self.new, &self.path)
            .with_context(|| format!("cannot move the build to {}", self.path.display()))?;
        fs::remove_file(&self.rejected).ok();
        Ok(())
    }

    fn reject(&self) -> anyhow::Result<()> {
        fs::rename(&self.new, &self.rejected)
            .with_context(|| format!("cannot move the build to {}", self.rejected.display()))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    OverBudget { size: u64 },
    NotReproducible { differences: usize },
    BytesDiffer,
    NoBaseline,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OverBudget { size } => write!(
                f,
                "the tarball is {size} bytes, over the {MAX_TARBALL_BYTES}-byte budget of GH-22",
            ),
            Self::NotReproducible { differences } => write!(
                f,
                "the build is not reproducible: {differences} entries differ from the previous manifest",
            ),
            Self::BytesDiffer => write!(
                f,
                "the file list and hashes match the previous build, but the tarball's SHA256 differs",
            ),
            Self::NoBaseline => write!(
                f,
                "--verify-reproducible needs a previous manifest; this build is now the baseline, run the build again to compare against it",
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Publish,
    PublishThenFail(Failure),
    Reject(Failure),
}

/// The previous build's manifest and tarball, compared with this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Comparison {
    differences: usize,
    same_bytes: bool,
}

fn judge(size: u64, previous: Option<Comparison>, verify_reproducible: bool) -> Verdict {
    if size > MAX_TARBALL_BYTES {
        return Verdict::Reject(Failure::OverBudget { size });
    }
    if !verify_reproducible {
        return Verdict::Publish;
    }
    match previous {
        Some(Comparison { differences, .. }) if differences > 0 => {
            Verdict::Reject(Failure::NotReproducible { differences })
        }
        Some(Comparison {
            same_bytes: false, ..
        }) => Verdict::Reject(Failure::BytesDiffer),
        Some(_) => Verdict::Publish,
        None => Verdict::PublishThenFail(Failure::NoBaseline),
    }
}

fn finish(
    tarball: &Output,
    manifest_out: &Output,
    verify_reproducible: bool,
    disk: Option<(fast_disk::Builder, wsl::TempDistro)>,
) -> anyhow::Result<()> {
    step("write manifest");
    let manifest = Manifest::from_tarball(&tarball.new)?;
    fs::write(&manifest_out.new, manifest.to_text())
        .with_context(|| format!("cannot write {}", manifest_out.new.display()))?;
    let previous = fs::read_to_string(&manifest_out.path)
        .ok()
        .map(|text| Manifest::parse(&text));
    let size = fs::metadata(&tarball.new)?.len();
    let sha256 = sha256_file(&tarball.new)?;
    let previous_sha256 = previous
        .as_ref()
        .and_then(|_| sha256_file(&tarball.path).ok());

    println!();
    println!("size      {:.1} MB ({size} bytes)", size as f64 / 1e6);
    println!("sha256    {sha256}");
    println!("entries   {}", manifest.len());

    let differences = previous.map(|previous| previous.diff(&manifest));
    match &differences {
        Some(differences) if differences.is_empty() => {
            println!("reproducible: file list and hashes match the previous manifest");
            match &previous_sha256 {
                Some(previous) if *previous == sha256 => {
                    println!("reproducible: the tarball is byte-identical to the previous build");
                }
                Some(previous) => println!("the tarball differs: previous sha256 {previous}"),
                None => {}
            }
        }
        Some(differences) => {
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
        }
        None => {}
    }

    let comparison = differences.as_ref().map(|differences| Comparison {
        differences: differences.len(),
        same_bytes: previous_sha256.as_deref() == Some(sha256.as_str()),
    });
    let verdict = judge(size, comparison, verify_reproducible);
    match verdict {
        Verdict::Publish | Verdict::PublishThenFail(_) => {
            let image = disk
                .map(|(builder, guest)| builder.build(guest.name(), &tarball.new, &sha256))
                .transpose()?;
            check_interrupted()?;
            tarball.publish()?;
            manifest_out.publish()?;
            println!("tarball   {}", tarball.path.display());
            println!("manifest  {}", manifest_out.path.display());
            if let Some(image) = image {
                image.publish()?;
            }
        }
        Verdict::Reject(_) => {
            tarball.reject()?;
            manifest_out.reject()?;
            println!(
                "rejected  kept as {} for inspection; {} is unchanged",
                tarball.rejected.display(),
                tarball.path.display(),
            );
        }
    }
    match verdict {
        Verdict::Publish => Ok(()),
        Verdict::PublishThenFail(failure) | Verdict::Reject(failure) => bail!("{failure}"),
    }
}

fn warn_about_stale_build_distros() {
    let Ok(names) = wsl::list_distros() else {
        return;
    };
    let stale: Vec<String> = names
        .into_iter()
        .filter(|name| name.starts_with("wisp-test-build-"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_disk_requires_the_offline_fast_profile() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(
                ["xtask", "build-distro"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(parse(&["--fast-disk"]).is_err());
        assert!(parse(&["--fast-profile", "--fast-egress", "--fast-disk"]).is_err());
        assert!(parse(&["--fast-profile", "--fast-disk"]).is_ok());
        assert!(parse(&[]).is_ok());
        assert!(parse(&["--fast-egress"]).is_ok());
    }

    const SMALL: u64 = 60 * 1000 * 1000;

    const SAME: Option<Comparison> = Some(Comparison {
        differences: 0,
        same_bytes: true,
    });

    fn differing(differences: usize, same_bytes: bool) -> Option<Comparison> {
        Some(Comparison {
            differences,
            same_bytes,
        })
    }

    #[test]
    fn matching_build_is_published() {
        assert_eq!(judge(SMALL, SAME, true), Verdict::Publish);
        assert_eq!(judge(SMALL, SAME, false), Verdict::Publish);
        assert_eq!(judge(MAX_TARBALL_BYTES, None, false), Verdict::Publish);
    }

    #[test]
    fn differing_build_keeps_the_baseline_only_when_verifying() {
        assert_eq!(
            judge(SMALL, differing(3, false), true),
            Verdict::Reject(Failure::NotReproducible { differences: 3 }),
        );
        assert_eq!(judge(SMALL, differing(3, false), false), Verdict::Publish);
    }

    #[test]
    fn same_files_with_other_bytes_fail_verification() {
        assert_eq!(
            judge(SMALL, differing(0, false), true),
            Verdict::Reject(Failure::BytesDiffer),
        );
        assert_eq!(judge(SMALL, differing(0, false), false), Verdict::Publish);
    }

    #[test]
    fn over_budget_build_is_never_published() {
        let size = MAX_TARBALL_BYTES + 1;
        for (previous, verify) in [
            (None, false),
            (None, true),
            (SAME, true),
            (differing(2, false), false),
        ] {
            assert_eq!(
                judge(size, previous, verify),
                Verdict::Reject(Failure::OverBudget { size }),
            );
        }
    }

    #[test]
    fn first_verified_build_becomes_the_baseline_but_fails() {
        assert_eq!(
            judge(SMALL, None, true),
            Verdict::PublishThenFail(Failure::NoBaseline),
        );
    }

    #[test]
    fn rejected_outputs_do_not_replace_the_baseline() {
        let dir = std::env::temp_dir().join(format!("wisp-xtask-output-{}", wsl::random_suffix()));
        fs::create_dir_all(&dir).unwrap();
        let output = Output::new(&dir, "wisp-distro-1", "manifest.txt");
        fs::write(&output.path, "baseline").unwrap();
        fs::write(&output.new, "candidate").unwrap();
        output.reject().unwrap();
        assert_eq!(fs::read_to_string(&output.path).unwrap(), "baseline");
        assert_eq!(fs::read_to_string(&output.rejected).unwrap(), "candidate");
        assert!(!output.new.exists());

        fs::write(&output.new, "next").unwrap();
        output.publish().unwrap();
        assert_eq!(fs::read_to_string(&output.path).unwrap(), "next");
        assert!(!output.rejected.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}

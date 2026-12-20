mod alpine;
mod crates;
mod fast;
mod notices;
mod rtf;
mod sbom;
mod stage;
mod third_party;
mod validate;
mod versions;
mod wix;
mod wxs;

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};
use wisp_platform::wsl::MIN_WSL_VERSION;

use crate::{
    distro::{self, versions::Versions as DistroVersions},
    download::sha256_file,
    fetch_cli::{self, FetchCliArgs},
    util::{cargo, run_status, set_jobs, workspace_root},
};
use notices::{NamedText, Notices, Program};
use stage::Sources;
use third_party::{Pins, ThirdParty};
use validate::Difference;
use versions::InstallerVersions;
use wix::WixToolset;
pub use wxs::MsiVersion;
pub(crate) use wxs::UPGRADE_CODE;

#[derive(clap::Args)]
pub struct PackageArgs {
    /// Release architecture. ARM64 outputs default to dist/arm64.
    #[arg(long, value_enum, default_value = "x64")]
    arch: crate::arch::Arch,
    /// Use this distro tarball [default: dist/wisp-distro-<version>.tar.gz from build-distro]
    #[arg(long, value_name = "PATH")]
    distro: Option<PathBuf>,
    /// Also ship the local offline Fast disk build and its PowerShell module (x64 only)
    #[arg(long)]
    with_fast: bool,
    /// Package the binaries already in target/release instead of building them
    #[arg(long)]
    no_build: bool,
    /// Skip the ICE validation, the decompile check and the administrative extraction
    #[arg(long)]
    no_validate: bool,
    /// Output directory [default: <workspace>/dist]
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,
    /// Limit cargo build parallelism (sets CARGO_BUILD_JOBS)
    #[arg(short, long)]
    jobs: Option<u16>,
    /// Build with the placeholder update key: the MSI works but never updates itself (development only)
    #[arg(long)]
    allow_placeholder_key: bool,
}

/// The release binaries the MSI ships.
const PACKAGES: [&str; 3] = ["wispd", "wisp-cli", "wisp-gui"];

pub fn run(args: PackageArgs) -> anyhow::Result<()> {
    if args.with_fast && args.arch != crate::arch::Arch::X64 {
        bail!("--with-fast requires --arch x64");
    }
    if !cfg!(windows) {
        bail!("the MSI is built on Windows");
    }
    args.arch.require_native()?;
    if let Some(jobs) = args.jobs {
        set_jobs(jobs);
    }
    let root = workspace_root();
    if let Err(e) = crate::release::committed_key(&root) {
        if !args.allow_placeholder_key {
            return Err(e.context("refusing to build a release that cannot verify updates; pass --allow-placeholder-key for a development build"));
        }
        println!(
            "building with the placeholder update key (--allow-placeholder-key): this MSI never updates itself",
        );
    }
    let out_dir = match args.out {
        Some(dir) => std::path::absolute(dir)?,
        None => args.arch.dir(root.join("dist")),
    };
    let cache = args.arch.dir(root.join(".cache"));
    let downloads = cache.join("downloads");
    let work = cache.join("package");
    let version = env!("CARGO_PKG_VERSION");
    let msi_version = MsiVersion::from_cargo(version)?;
    let distro_tarball = match args.distro {
        Some(path) => std::path::absolute(path)?,
        None => distro::default_tarball(args.arch)?,
    };
    if !distro_tarball.is_file() {
        bail!(
            "{} is missing: run `cargo xtask build-distro` or pass --distro",
            distro_tarball.display(),
        );
    }
    let stage_dir = work.join("stage");
    let bin = stage_dir.join(stage::InstallDir::Bin.relative());
    let mut bundles = vec![stage::distro(distro_tarball)];
    if args.with_fast {
        bundles.extend(fast::inputs(&root)?);
    }
    stage::stage(&bundles, &stage_dir)?;

    step("check the distro architecture and bundled agent");
    let contents = alpine::packages_in_tarball(&bin.join(stage::DISTRO_FILE), args.arch)?;
    let target = crates::metadata(None)?.target_directory;
    if args.with_fast {
        step("check the staged offline Fast disk, release and guest builds");
        fast::verify(&bin, &target, &contents)?;
    }
    let release = match args.arch {
        crate::arch::Arch::X64 => target.join("release"),
        crate::arch::Arch::Arm64 => target.join(args.arch.windows()).join("release"),
    };
    if args.no_build {
        step(&format!("use release binaries in {}", release.display()));
    } else {
        step("build release binaries");
        let mut cmd = cargo();
        cmd.args(["build", "--release", "--locked"]);
        if args.arch == crate::arch::Arch::Arm64 {
            cmd.args(["--target", args.arch.windows()]);
        }
        for package in PACKAGES {
            cmd.args(["-p", package]);
        }
        if !run_status(cmd)? {
            bail!("the release build failed");
        }
    }

    step("fetch the docker CLI bundle");
    fetch_cli::run(FetchCliArgs::into_dir(out_dir.clone(), args.arch))?;

    step("write THIRD_PARTY_NOTICES.md");
    let notices_path = work.join("THIRD_PARTY_NOTICES.md");
    let notices = gather_notices(
        &root,
        &downloads,
        contents,
        version,
        args.arch,
        args.with_fast,
    )?;
    fs::write(&notices_path, notices::render(&notices, args.with_fast))
        .with_context(|| format!("cannot write {}", notices_path.display()))?;

    step("stage the install layout");
    let entries = stage::plan(&Sources {
        workspace: root.clone(),
        release,
        cli: out_dir.clone(),
        notices: notices_path,
    });
    for entry in &entries {
        if entry.name.ends_with(".exe") {
            args.arch.check_exe(&entry.source)?;
        }
    }
    stage::append(&entries, &stage_dir)?;
    let staged = stage::scan(&stage_dir)?;

    step("generate the WiX source");
    let files_wxs = work.join("files.wxs");
    fs::write(&files_wxs, wxs::render_files(&staged)?)
        .with_context(|| format!("cannot write {}", files_wxs.display()))?;
    let license_rtf = work.join("License.rtf");
    let license = format!(
        "{}\n\n{}",
        read(&root.join("NOTICE"))?,
        read(&root.join("LICENSE"))?,
    );
    fs::write(&license_rtf, rtf::from_text(&license))
        .with_context(|| format!("cannot write {}", license_rtf.display()))?;

    let icon = work.join("wisp.ico");
    fs::write(&icon, wisp_icon::ico(wisp_icon::LOGO)?)
        .with_context(|| format!("cannot write {}", icon.display()))?;

    step("build the MSI");
    let installer = InstallerVersions::load(&root.join("installer").join("versions.toml"))?;
    let toolset = WixToolset::prepare(&installer.wix, &downloads, &cache)?;
    fs::create_dir_all(&out_dir)?;
    let msi = out_dir.join(format!("Wisp-{msi_version}-{}.msi", args.arch.label()));
    toolset.build(
        args.arch,
        &[root.join("installer").join("wisp.wxs"), files_wxs],
        &[
            ("Version", msi_version.to_string()),
            ("UpgradeCode", UPGRADE_CODE.to_owned()),
            ("MinWslVersion", MIN_WSL_VERSION.to_string()),
            ("LicenseRtf", license_rtf.display().to_string()),
            ("Icon", icon.display().to_string()),
        ],
        &work.join("obj"),
        &msi,
    )?;

    if args.no_validate {
        println!("skipping validation (--no-validate)");
    } else {
        validate(&toolset, &msi, &msi_version, &staged, &work)?;
    }

    let size = fs::metadata(&msi)?.len();
    let sha256 = sha256_file(&msi)?;
    let inventory = msi.with_extension("cdx.json");
    let bom = sbom::render(&notices, args.arch, &sha256, &staged)?;
    fs::write(&inventory, serde_json::to_vec_pretty(&bom)?)
        .with_context(|| format!("cannot write {}", inventory.display()))?;
    let checksum = msi.with_extension("msi.sha256");
    let file_name = msi
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    fs::write(&checksum, format!("{sha256}  {file_name}\n"))?;
    println!();
    println!("{}", validate::layout_listing(&staged));
    println!("msi       {}", msi.display());
    println!("size      {:.1} MB ({size} bytes)", size as f64 / 1e6);
    println!("sha256    {sha256}");
    println!("sbom      {}", inventory.display());
    println!("unsigned  SmartScreen will warn until the code signing of GH-56 exists");
    Ok(())
}

fn gather_notices(
    root: &Path,
    downloads: &Path,
    contents: alpine::Contents,
    version: &str,
    arch: crate::arch::Arch,
    with_fast: bool,
) -> anyhow::Result<Notices> {
    let pins = Pins::load(root)?;
    let third_party = ThirdParty::load(&root.join("installer").join("third-party.toml"))?;
    third_party.validate(&pins)?;
    let programs = third_party
        .component
        .iter()
        .filter(|component| component.pin != third_party::Pin::Slirp4netns || contents.has_egress)
        .map(|component| {
            Ok(Program {
                name: component.name.clone(),
                version: component.version_label(&pins),
                license: component.license.clone(),
                source: component.source.clone(),
                texts: third_party::fetch_texts(&component.texts, downloads)?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let licenses = third_party
        .license
        .iter()
        .map(|license| {
            Ok(NamedText {
                name: license.id.clone(),
                text: third_party::fetch_text(&license.url, &license.sha256, downloads)?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let distro = DistroVersions::load(&root.join("distro").join("versions.toml"))?;
    Ok(Notices {
        wisp_version: version.to_owned(),
        programs,
        alpine_version: distro.alpine.version,
        apk_packages: contents.packages,
        licenses,
        crates: crates::shipped_crates(arch, with_fast)?,
    })
}

fn validate(
    toolset: &WixToolset,
    msi: &Path,
    version: &MsiVersion,
    staged: &[stage::StagedFile],
    work: &Path,
) -> anyhow::Result<()> {
    step("validate: ICE checks");
    toolset.validate(msi)?;

    step("validate: decompiled package");
    let xml = toolset.decompile(msi, &work.join("decompiled.wxs"))?;
    let missing = validate::check_decompiled(&xml, &version.to_string());
    if !missing.is_empty() {
        bail!("the MSI lacks: {}", missing.join(", "));
    }

    step("validate: administrative extraction (msiexec /a, installs nothing)");
    let image = work.join("admin-image");
    let root = validate::admin_extract(msi, &image, &work.join("admin-extract.log"))?;
    let differences = validate::compare(staged, &root)?;
    fs::remove_dir_all(&image).ok();
    if !differences.is_empty() {
        let lines: Vec<String> = differences
            .iter()
            .map(|difference| match difference {
                Difference::Missing(path) => format!("missing    {}", path.display()),
                Difference::Unexpected(path) => format!("unexpected {}", path.display()),
                Difference::Changed(path) => format!("changed    {}", path.display()),
            })
            .collect();
        bail!("the MSI does not match the stage:\n{}", lines.join("\n"),);
    }
    println!("    the extracted files match the stage byte for byte");
    Ok(())
}

fn read(path: &Path) -> anyhow::Result<String> {
    fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn step(message: &str) {
    println!("==> {message}");
}

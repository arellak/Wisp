//! The release signing key and the signed update manifest (GH-60).

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use clap::Args;
use wisp_update::{
    Installer, MANIFEST_NAME, Manifest, PublicKeyFile, ReleaseSource, SIGNATURE_NAME, SecretKey,
    UpdateKey, Version,
};

use crate::{arch::Arch, download::sha256_reader, package::MsiVersion, util::workspace_root};

/// The committed public key, compiled into every build.
pub const PUBLIC_KEY_FILE: &str = "release/update-key.pub";
const SECRET_NAME: &str = "wisp-update.key";
const PUBLIC_NAME: &str = "wisp-update.pub";

#[derive(Args)]
pub struct KeygenArgs {
    /// A directory outside the repository, such as an encrypted USB stick
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
    /// Also write the public key to release/update-key.pub while it is still the placeholder
    #[arg(long)]
    install: bool,
}

#[derive(Args)]
pub struct ManifestArgs {
    /// The secret key from `cargo xtask release-keygen`
    #[arg(long, value_name = "PATH")]
    key: PathBuf,
    /// Override the packaged MSI path for a single architecture
    #[arg(long, value_name = "PATH")]
    msi: Option<PathBuf>,
    /// Include both native packages with --arch x64,arm64
    #[arg(long, value_enum, value_delimiter = ',', default_value = "x64")]
    arch: Vec<Arch>,
    /// The release version [default: the workspace version]
    #[arg(long)]
    version: Option<Version>,
    /// A file with the release notes shown in the update offer
    #[arg(long, value_name = "PATH")]
    notes: Option<PathBuf>,
    /// The oldest engine distro this release upgrades in place [default: the release version]
    #[arg(long)]
    min_distro_version: Option<Version>,
}

pub fn keygen(args: KeygenArgs) -> anyhow::Result<()> {
    let out = std::path::absolute(&args.out)?;
    refuse_inside(&workspace_root(), &out)?;
    let secret_file = out.join(SECRET_NAME);
    let public_file = out.join(PUBLIC_NAME);
    for file in [&secret_file, &public_file] {
        ensure!(
            !file.exists(),
            "{} exists; a new key would replace the one released builds trust",
            file.display(),
        );
    }
    fs::create_dir_all(&out).with_context(|| format!("cannot create {}", out.display()))?;
    let secret = SecretKey::generate()?;
    let public = secret.public().to_file();
    write_new(&secret_file, &secret.to_file())?;
    write_new(&public_file, &public)?;
    println!("secret key: {}", secret_file.display());
    println!("public key: {}", public_file.display());
    if args.install {
        install_public(&workspace_root().join(PUBLIC_KEY_FILE), &public)?;
        println!("wrote {PUBLIC_KEY_FILE}; commit it");
    } else {
        println!("copy the public key to {PUBLIC_KEY_FILE} and commit it");
    }
    println!("keep the secret key offline and backed up; never commit it");
    Ok(())
}

/// The key must never land in the working tree, where `git add` would pick it up.
fn refuse_inside(root: &Path, out: &Path) -> anyhow::Result<()> {
    let root =
        fs::canonicalize(root).with_context(|| format!("cannot resolve {}", root.display()))?;
    let mut existing = out;
    let mut rest = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        rest.push(name.to_owned());
        existing = existing.parent().unwrap_or(existing);
    }
    let mut resolved = fs::canonicalize(existing)
        .with_context(|| format!("cannot resolve {}", existing.display()))?;
    resolved.extend(rest.iter().rev());
    ensure!(
        !resolved.starts_with(&root),
        "{} is inside the repository; keep the signing key outside it",
        out.display(),
    );
    Ok(())
}

fn write_new(path: &Path, text: &str) -> anyhow::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("cannot write {}", path.display()))
}

fn install_public(committed: &Path, public: &str) -> anyhow::Result<()> {
    let current = fs::read_to_string(committed)
        .with_context(|| format!("cannot read {}", committed.display()))?;
    ensure!(
        PublicKeyFile::parse(&current)? == PublicKeyFile::Placeholder,
        "{} already holds a key; replace it by hand if you rotate the key",
        committed.display(),
    );
    fs::write(committed, public).with_context(|| format!("cannot write {}", committed.display()))
}

/// The committed key, or an error while it is the placeholder.
pub fn committed_key(root: &Path) -> anyhow::Result<UpdateKey> {
    let path = root.join(PUBLIC_KEY_FILE);
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    match PublicKeyFile::parse(&text)? {
        PublicKeyFile::Key(key) => Ok(key),
        PublicKeyFile::Placeholder => bail!(
            "{PUBLIC_KEY_FILE} is the placeholder, so the build could not verify updates; \
             create the key with `cargo xtask release-keygen` (docs/install.md#release-signing-key)",
        ),
    }
}

pub fn manifest(args: ManifestArgs) -> anyhow::Result<()> {
    let root = workspace_root();
    let committed = committed_key(&root)?;
    let secret_text = fs::read_to_string(&args.key)
        .with_context(|| format!("cannot read {}", args.key.display()))?;
    let secret = SecretKey::parse(&secret_text)?;
    ensure!(
        secret.public() == committed,
        "{} does not belong to the public key in {PUBLIC_KEY_FILE}",
        args.key.display(),
    );
    let version = match args.version {
        Some(version) => version,
        None => Version::parse(env!("CARGO_PKG_VERSION"))?,
    };
    let packages = package_paths(&root.join("dist"), &args.arch, args.msi, &version)?;
    let notes = match &args.notes {
        Some(path) => fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?
            .trim()
            .to_owned(),
        None => String::new(),
    };
    let manifest = build_manifest(&packages, version, notes, args.min_distro_version)?;
    let (json, signature) = sign(&manifest, &secret)?;
    let dir = packages
        .first()
        .and_then(|(_, path)| path.parent())
        .context("the MSI has no folder")?;
    let manifest_file = dir.join(MANIFEST_NAME);
    let signature_file = dir.join(SIGNATURE_NAME);
    fs::write(&manifest_file, &json)
        .with_context(|| format!("cannot write {}", manifest_file.display()))?;
    fs::write(&signature_file, signature)
        .with_context(|| format!("cannot write {}", signature_file.display()))?;
    println!("wrote {}", manifest_file.display());
    println!("wrote {}", signature_file.display());
    println!(
        "attach {}, {MANIFEST_NAME} and {SIGNATURE_NAME} to the GitHub release v{}",
        manifest
            .installers
            .iter()
            .map(Installer::file_name)
            .collect::<Vec<_>>()
            .join(", "),
        manifest.version,
    );
    Ok(())
}

fn package_paths(
    dist: &Path,
    arches: &[Arch],
    custom: Option<PathBuf>,
    version: &Version,
) -> anyhow::Result<Vec<(Arch, PathBuf)>> {
    if let Some(path) = custom {
        let [arch] = arches else {
            bail!("--msi requires exactly one architecture");
        };
        return Ok(vec![(*arch, std::path::absolute(path)?)]);
    }
    let version = MsiVersion::from_cargo(&version.to_string())?;
    // Keep x64 first so a combined release always writes to dist, regardless of CLI order.
    let ordered: &[Arch] = match arches {
        [_] => arches,
        [Arch::X64, Arch::Arm64] | [Arch::Arm64, Arch::X64] => &[Arch::X64, Arch::Arm64],
        _ => bail!("specify each release architecture once"),
    };
    Ok(ordered
        .iter()
        .map(|&arch| {
            let path = arch
                .dir(dist.to_path_buf())
                .join(format!("Wisp-{version}-{}.msi", arch.label()));
            (arch, path)
        })
        .collect())
}

fn build_manifest(
    packages: &[(Arch, PathBuf)],
    version: Version,
    notes: String,
    min_distro_version: Option<Version>,
) -> anyhow::Result<Manifest> {
    let source = ReleaseSource::github();
    let mut installers = Vec::new();
    for (arch, msi) in packages {
        let name = msi
            .file_name()
            .and_then(|name| name.to_str())
            .context("the MSI file name is not UTF-8")?;
        let file = fs::File::open(msi).with_context(|| format!("cannot open {}", msi.display()))?;
        let (size, sha256) =
            sha256_reader(file).with_context(|| format!("cannot read {}", msi.display()))?;
        installers.push(Installer {
            arch: match arch {
                Arch::X64 => wisp_update::Arch::X64,
                Arch::Arm64 => wisp_update::Arch::Arm64,
            },
            url: source.asset_url(&format!("v{version}"), name),
            sha256,
            size,
        });
    }
    let manifest = Manifest {
        schema: wisp_update::manifest::SCHEMA,
        min_distro_version: min_distro_version.unwrap_or_else(|| version.clone()),
        installers,
        version,
        notes,
    };
    manifest.validate(&source)?;
    Ok(manifest)
}

/// Signs the manifest and checks the result the way a client does.
fn sign(manifest: &Manifest, secret: &SecretKey) -> anyhow::Result<(Vec<u8>, String)> {
    let json = manifest.to_json()?;
    let signature = secret.sign(&json);
    let file = signature.to_file();
    let parsed = wisp_update::signature::ManifestSignature::parse(file.as_bytes())?;
    secret.public().verify(&json, &parsed)?;
    Manifest::parse(&json, &ReleaseSource::github())?;
    Ok((json, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_refused_inside_the_repository() {
        let root = tempfile::tempdir().unwrap();
        let inside = root.path().join("keys").join("new");
        let err = refuse_inside(root.path(), &inside).unwrap_err();
        assert!(err.to_string().contains("inside the repository"), "{err}");
        assert!(refuse_inside(root.path(), root.path()).is_err());
        let outside = tempfile::tempdir().unwrap();
        refuse_inside(root.path(), &outside.path().join("keys")).unwrap();
        refuse_inside(root.path(), &root.path().join("..").join("elsewhere")).unwrap();
        assert!(
            refuse_inside(
                root.path(),
                &outside
                    .path()
                    .join("..")
                    .join(root.path().file_name().unwrap())
                    .join("k"),
            )
            .is_err(),
        );
    }

    #[test]
    fn the_manifest_names_the_released_msi_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let msi = dir.path().join("Wisp-0.2.0-x64.msi");
        fs::write(&msi, b"package").unwrap();
        let secret = SecretKey::generate().unwrap();
        let manifest = build_manifest(
            &[(Arch::X64, msi)],
            Version::new(0, 2, 0),
            "Notes".to_owned(),
            None,
        )
        .unwrap();
        assert_eq!(
            manifest.installers[0].url,
            "https://github.com/arellak/Wisp/releases/download/v0.2.0/Wisp-0.2.0-x64.msi",
        );
        assert_eq!(manifest.installers[0].size, 7);
        assert_eq!(manifest.min_distro_version, Version::new(0, 2, 0));
        let (json, signature) = sign(&manifest, &secret).unwrap();
        let parsed =
            wisp_update::signature::ManifestSignature::parse(signature.as_bytes()).unwrap();
        secret.public().verify(&json, &parsed).unwrap();
        let other = SecretKey::generate().unwrap();
        assert!(other.public().verify(&json, &parsed).is_err());
    }

    #[test]
    fn one_signed_manifest_serves_both_native_packages() {
        use clap::Parser;
        use sha2::{Digest, Sha256};
        let cli = crate::Cli::try_parse_from([
            "xtask",
            "release-manifest",
            "--key",
            "unused",
            "--arch",
            "arm64,x64",
        ])
        .unwrap();
        let crate::Command::ReleaseManifest(args) = cli.command else {
            panic!("expected release-manifest");
        };
        let dir = tempfile::tempdir().unwrap();
        let version = Version::new(0, 2, 0);
        let packages = package_paths(dir.path(), &args.arch, args.msi, &version).unwrap();
        let x64 = dir.path().join("Wisp-0.2.0-x64.msi");
        let arm = dir.path().join("arm64/Wisp-0.2.0-arm64.msi");
        assert_eq!(
            packages,
            [(Arch::X64, x64.clone()), (Arch::Arm64, arm.clone())],
        );
        fs::write(&x64, b"x64").unwrap();
        assert!(build_manifest(&packages, version.clone(), String::new(), None).is_err());
        fs::create_dir(dir.path().join("arm64")).unwrap();
        fs::write(&arm, b"arm64").unwrap();

        let manifest = build_manifest(&packages, version, String::new(), None).unwrap();
        let secret = SecretKey::generate().unwrap();
        let (json, signature) = sign(&manifest, &secret).unwrap();
        let parsed =
            wisp_update::signature::ManifestSignature::parse(signature.as_bytes()).unwrap();
        secret.public().verify(&json, &parsed).unwrap();
        let verified = Manifest::parse(&json, &ReleaseSource::github()).unwrap();
        for arch in [wisp_update::Arch::X64, wisp_update::Arch::Arm64] {
            let item = verified.installer(arch).unwrap();
            assert_eq!(item.file_name(), format!("Wisp-0.2.0-{arch}.msi"));
            assert_eq!(item.size, arch.as_str().len() as u64);
            let expected: String = Sha256::digest(arch.as_str().as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(item.sha256, expected);
        }
    }

    #[test]
    fn a_single_msi_override_cannot_be_shared_across_architectures() {
        let version = Version::new(0, 2, 0);
        let dist = Path::new("dist");
        let custom = std::path::absolute("custom.msi").unwrap();
        let both = [Arch::X64, Arch::Arm64];
        assert!(package_paths(dist, &both, Some(custom.clone()), &version).is_err());
        assert!(package_paths(dist, &[Arch::X64, Arch::X64], None, &version).is_err());
        assert_eq!(
            package_paths(dist, &[Arch::Arm64], Some(custom.clone()), &version).unwrap(),
            [(Arch::Arm64, custom)],
        );
    }

    #[test]
    fn keygen_writes_both_halves_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("keys");
        let args = || KeygenArgs {
            out: out.clone(),
            install: false,
        };
        keygen(args()).unwrap();
        let secret = SecretKey::parse(&fs::read_to_string(out.join(SECRET_NAME)).unwrap()).unwrap();
        let public = PublicKeyFile::parse(&fs::read_to_string(out.join(PUBLIC_NAME)).unwrap())
            .unwrap()
            .key()
            .unwrap();
        assert_eq!(secret.public(), public);
        let err = keygen(args()).unwrap_err();
        assert!(err.to_string().contains("exists"), "{err}");
    }

    #[test]
    fn only_the_placeholder_is_replaced_by_install() {
        let dir = tempfile::tempdir().unwrap();
        let committed = dir.path().join("update-key.pub");
        fs::write(&committed, "# stand-in\nplaceholder\n").unwrap();
        let public = SecretKey::generate().unwrap().public().to_file();
        install_public(&committed, &public).unwrap();
        assert_eq!(fs::read_to_string(&committed).unwrap(), public);
        let other = SecretKey::generate().unwrap().public().to_file();
        assert!(install_public(&committed, &other).is_err());
    }

    #[test]
    fn the_committed_placeholder_is_no_key() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("release")).unwrap();
        fs::write(dir.path().join(PUBLIC_KEY_FILE), "placeholder\n").unwrap();
        let err = committed_key(dir.path()).unwrap_err();
        assert!(err.to_string().contains("placeholder"), "{err}");
    }
}

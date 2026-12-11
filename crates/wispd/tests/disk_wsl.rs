//! GH-40 and GH-35 end to end: the engine disk is sparse right after the install, space freed by
//! deleting an image goes back to Windows, and a disk that is not sparse is compacted and
//! switched to sparse.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use wisp_core::{
    EngineState,
    disk::{CompactMethod, DiskReport},
};
use wisp_ipc::{Client, Endpoint, PeerInfo};
use wisp_platform::disk::file_allocation;

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
/// Size of the image the test fills the disk with, in MiB.
const FILL_ENV: &str = "WISP_TEST_FILL_MIB";
const MIB: u64 = 1 << 20;
/// ext4 never discards its journal and inode tables, so the blocks an import first touches there
/// stay allocated; up to 225 MiB were seen for a 500 MiB image.
const METADATA_RESIDUE: u64 = 384 * MIB;

struct Guard {
    child: Child,
    distro: String,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if registered(&self.distro) {
            let _ = Command::new("wsl.exe")
                .args(["--unregister", &self.distro])
                .stdout(Stdio::null())
                .status();
            eprintln!("unregistered {}", self.distro);
        }
    }
}

fn registered(distro: &str) -> bool {
    let listed = Command::new("wsl.exe")
        .args(["--list", "--quiet"])
        .env("WSL_UTF8", "1")
        .output()
        .unwrap();
    let names = wisp_platform::wsl::decode_output(&listed.stdout);
    wisp_platform::wsl::parse_distro_list(&names).contains(&distro.to_owned())
}

fn wsl(args: &[&str]) -> (bool, String) {
    let output = Command::new("wsl.exe")
        .args(args)
        .env("WSL_UTF8", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        wisp_platform::wsl::decode_output(&output.stdout),
        wisp_platform::wsl::decode_output(&output.stderr),
    );
    (output.status.success(), text)
}

/// Runs a shell command in the engine distro, where the debug `docker` CLI talks to dockerd.
fn shell(distro: &str, script: &str) -> String {
    let (ok, text) = wsl(&[
        "-d", distro, "-u", "root", "--exec", "/bin/sh", "-c", script,
    ]);
    assert!(ok, "{script} failed: {text}");
    text
}

fn fill(distro: &str, mib: u64, tag: &str) {
    shell(
        distro,
        &format!(
            "set -e; d=$(mktemp -d /var/tmp/fill.XXXXXX); \
             dd if=/dev/urandom of=$d/blob bs=1M count={mib} 2>/dev/null; \
             tar -C $d -cf - blob | docker import - {tag} >/dev/null; rm -rf $d; sync",
        ),
    );
}

fn delete(distro: &str, tag: &str) {
    shell(
        distro,
        &format!("set -e; docker rmi {tag} >/dev/null; docker image prune -f >/dev/null; sync"),
    );
}

fn allocated(vhdx: &Path) -> u64 {
    file_allocation(vhdx).unwrap().allocated_bytes
}

fn mib(bytes: u64) -> String {
    format!("{} MiB", bytes / MIB)
}

async fn connect(endpoint: &Endpoint) -> Client {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match Client::connect(endpoint, PeerInfo::new("test")).await {
            Ok(client) => return client,
            Err(e) => assert!(Instant::now() < deadline, "wispd did not come up: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn vhdx_of(report: &DiskReport) -> PathBuf {
    report.vhdx.as_ref().unwrap().path.clone()
}

fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs WSL 2 and a distro tarball in WISP_TEST_DISTRO_TARBALL"]
async fn freed_space_goes_back_to_windows() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let fill_mib: u64 = std::env::var(FILL_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("config")).unwrap();
    std::fs::write(
        home.path().join("config/config.toml"),
        "[engine]\nidle_timeout = \"0s\"\n",
    )
    .unwrap();
    let suffix = format!(
        "{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos(),
    );
    let name = format!("wisp-test-disk-ipc-{suffix}");
    let distro = format!("wisp-test-disk-{suffix}");
    let endpoint = Endpoint::named(&name).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_wispd"))
        .args(["--endpoint", &name])
        .env("WISP_HOME", home.path())
        .env("WISP_DISTRO", &distro)
        .env("WISP_DISTRO_BUNDLE", &tarball)
        .env("WISP_DOCKER_PIPE", format!("wisp-test-disk-{suffix}"))
        .env("WISP_LOG", "info,wisp_agent=info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let _guard = Guard {
        child,
        distro: distro.clone(),
    };
    let client = connect(&endpoint).await;
    client.start_engine().await.unwrap();
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);

    let installed = client.disk_usage().await.unwrap();
    eprintln!("[disk] after install: {installed:#?}");
    let vhdx = vhdx_of(&installed);
    assert!(
        installed.vhdx.as_ref().unwrap().sparse,
        "the install leaves a sparse disk, although the VM still holds it",
    );
    assert!(installed.filesystem.is_some() && installed.docker.is_some());

    let before = allocated(&vhdx);
    let tag = "wisp-test-fill:latest";
    blocking(|| fill(&distro, fill_mib, tag));
    let filled = allocated(&vhdx);
    let usage = client.disk_usage().await.unwrap();
    let images = usage.docker.unwrap().images;
    eprintln!(
        "[disk] {fill_mib} MiB image: allocated {} -> {}, docker images {} / {}",
        mib(before),
        mib(filled),
        images.total,
        mib(images.size_bytes),
    );
    assert!(images.size_bytes >= fill_mib * MIB);

    blocking(|| delete(&distro, tag));
    let deleted = allocated(&vhdx);
    let trim = client.disk_trim().await.unwrap();
    let trimmed = allocated(&vhdx);
    eprintln!(
        "[disk] deleted: {} (online discard); fstrim: {} in {} ms (kernel reports {} discarded); released {} of {}",
        mib(deleted),
        mib(trimmed),
        trim.elapsed_ms,
        mib(trim.discarded_bytes),
        mib(filled.saturating_sub(trimmed)),
        mib(filled.saturating_sub(before)),
    );
    assert_eq!(trim.allocated_after, trimmed);
    let expected = (fill_mib * MIB / 2).max((fill_mib * MIB).saturating_sub(METADATA_RESIDUE));
    assert!(
        filled.saturating_sub(trimmed) >= expected,
        "the image's data goes back to Windows; only touched ext4 metadata stays allocated",
    );

    let compact = client.disk_compact().await.unwrap();
    eprintln!("[disk] compact of the sparse disk: {compact:?}");
    assert_eq!(compact.method, CompactMethod::Trim);
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);

    client.stop_engine().await.unwrap();
    let (_, detached) = wsl(&["--manage", &distro, "--compact"]);
    assert!(
        detached.contains("ERROR_VIRTUAL_DISK_LIMITATION"),
        "{detached}",
    );
    let (unset, text) = wsl(&["--manage", &distro, "--set-sparse", "false"]);
    assert!(unset, "{text}");
    assert!(!file_allocation(&vhdx).unwrap().sparse);
    client.start_engine().await.unwrap();
    let dense_before = allocated(&vhdx);
    blocking(|| fill(&distro, fill_mib, tag));
    blocking(|| delete(&distro, tag));
    client.disk_trim().await.unwrap();
    let dense = allocated(&vhdx);
    eprintln!(
        "[disk] not sparse: {} -> {} after fill, delete and fstrim",
        mib(dense_before),
        mib(dense),
    );
    assert!(
        dense >= dense_before,
        "GH-35: a disk that is not sparse does not shrink",
    );

    let compact = client.disk_compact().await.unwrap();
    eprintln!(
        "[disk] wsl --manage --compact: {} -> {}, sparse {}",
        mib(compact.allocated_before),
        mib(compact.allocated_after),
        compact.sparse,
    );
    assert_eq!(compact.method, CompactMethod::WslCompact);
    assert!(compact.sparse);
    assert!(compact.released_bytes() >= fill_mib * MIB * 8 / 10);
    assert_eq!(client.get_state().await.unwrap(), EngineState::Running);

    client.shutdown().await.unwrap();
}

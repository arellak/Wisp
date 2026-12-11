use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use anyhow::bail;

use crate::util::{cargo, run_status, workspace_root};

const TARGET: &str = "x86_64-unknown-linux-musl";
const PROFILE: &str = "release-agent";

/// Cross-builds wisp-agent with cargo-zigbuild (ADR-008), with Zig as the linker.
pub fn cross_build() -> anyhow::Result<PathBuf> {
    let zigbuild = cargo()
        .args(["zigbuild", "--help"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !zigbuild {
        bail!(
            "cargo-zigbuild is not installed: cargo install --locked cargo-zigbuild (or pass --agent <path>)"
        );
    }

    let mut build = cargo();
    build.args([
        "zigbuild",
        "--package",
        "wisp-agent",
        "--target",
        TARGET,
        "--profile",
        PROFILE,
    ]);
    if let Some(zig) = zig_from_python() {
        build.env("CARGO_ZIGBUILD_ZIG_PATH", zig);
    }
    if !run_status(build)? {
        bail!("cross-building wisp-agent for {TARGET} failed");
    }

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"));
    let binary = target_dir.join(TARGET).join(PROFILE).join("wisp-agent");
    if !binary.is_file() {
        bail!("cargo zigbuild did not produce {}", binary.display());
    }
    Ok(binary)
}

/// cargo-zigbuild only probes `python3 -m ziglang`, which on Windows often is a different
/// Python than the one `pip install ziglang` used, so point it at the binary directly.
fn zig_from_python() -> Option<String> {
    if std::env::var_os("CARGO_ZIGBUILD_ZIG_PATH").is_some() || zig_on_path() {
        return None;
    }
    const FIND_ZIG: &str = "import os, ziglang; \
        print(os.path.join(os.path.dirname(ziglang.__file__), 'zig.exe' if os.name == 'nt' else 'zig'))";
    ["python", "python3", "py"].into_iter().find_map(|python| {
        let out = Command::new(python)
            .args(["-c", FIND_ZIG])
            .current_dir(workspace_root())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let path = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        (out.status.success() && std::path::Path::new(&path).is_file()).then_some(path)
    })
}

fn zig_on_path() -> bool {
    Command::new("zig")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

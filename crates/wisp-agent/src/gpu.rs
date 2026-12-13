//! NVIDIA GPUs for containers through CDI (GH-231). WSL hands every GPU to the VM as
//! `/dev/dxg`, with the user-mode driver in `/usr/lib/wsl/lib` and the driver store in
//! `/usr/lib/wsl/drivers`. dockerd reads CDI specs from `/run/cdi`, so this spec gives a
//! container that requests `nvidia.com/gpu=all` the GPU without NVIDIA's container toolkit,
//! whose glibc programs do not run in the musl distro.

use std::{fs, io, path::Path};

use serde_json::json;

pub const DEVICE: &str = "nvidia.com/gpu=all";
const SPEC: &str = "run/cdi/wisp-nvidia.json";
const DXG: &str = "dev/dxg";
const LIBS: &str = "usr/lib/wsl/lib";
const DRIVERS: &str = "usr/lib/wsl/drivers";
const CUDA: &str = "usr/lib/wsl/lib/libcuda.so.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    Removed,
    NoGpu,
}

pub fn spec() -> serde_json::Value {
    let mount = |path: &str| {
        json!({
            "hostPath": format!("/{path}"),
            "containerPath": format!("/{path}"),
            "options": ["ro", "nosuid", "nodev", "rbind"],
        })
    };
    json!({
        "cdiVersion": "0.6.0",
        "kind": "nvidia.com/gpu",
        "devices": [{
            "name": "all",
            "containerEdits": {"deviceNodes": [{"path": format!("/{DXG}")}]},
        }],
        "containerEdits": {
            // CUDA images look in /usr/local/nvidia; keep that after WSL's driver libraries.
            "env": [format!("LD_LIBRARY_PATH=/{LIBS}:/usr/local/nvidia/lib:/usr/local/nvidia/lib64")],
            "mounts": [mount(LIBS), mount(DRIVERS)],
        },
    })
}

/// Installs the spec under `root` when WSL provides an NVIDIA GPU, and removes a stale one
/// otherwise. A container without a device request gets none of it.
pub fn sync(root: &Path) -> io::Result<Outcome> {
    let path = root.join(SPEC);
    if root.join(DXG).exists() && root.join(CUDA).exists() && root.join(DRIVERS).is_dir() {
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        fs::create_dir_all(&dir)?;
        let staged = dir.join(".wisp-nvidia.json.tmp");
        fs::write(
            &staged,
            serde_json::to_vec_pretty(&spec()).map_err(io::Error::other)?,
        )?;
        fs::rename(&staged, &path)?;
        return Ok(Outcome::Installed);
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(Outcome::Removed),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Outcome::NoGpu),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("dev")).unwrap();
        fs::write(root.path().join(DXG), b"").unwrap();
        fs::create_dir_all(root.path().join(LIBS)).unwrap();
        fs::write(root.path().join(CUDA), b"").unwrap();
        fs::create_dir_all(root.path().join(DRIVERS)).unwrap();
        root
    }

    #[test]
    fn the_spec_passes_dxg_and_mounts_the_wsl_driver_read_only() {
        let spec = spec();
        assert_eq!(spec["kind"], "nvidia.com/gpu");
        assert_eq!(spec["devices"][0]["name"], "all");
        assert_eq!(
            spec["devices"][0]["containerEdits"]["deviceNodes"][0]["path"],
            "/dev/dxg",
        );
        let mounts = spec["containerEdits"]["mounts"].as_array().unwrap();
        assert_eq!(mounts.len(), 2);
        for (mount, path) in mounts
            .iter()
            .zip(["/usr/lib/wsl/lib", "/usr/lib/wsl/drivers"])
        {
            assert_eq!(mount["hostPath"], path);
            assert_eq!(mount["containerPath"], path);
            assert_eq!(mount["options"][0], "ro");
        }
        assert!(
            spec["containerEdits"]["env"][0]
                .as_str()
                .unwrap()
                .starts_with("LD_LIBRARY_PATH=/usr/lib/wsl/lib:"),
        );
        assert_eq!(
            format!(
                "nvidia.com/gpu={}",
                spec["devices"][0]["name"].as_str().unwrap(),
            ),
            DEVICE,
        );
    }

    #[test]
    fn a_wsl_gpu_installs_the_spec_and_its_absence_removes_it() {
        let root = gpu_root();
        assert_eq!(sync(root.path()).unwrap(), Outcome::Installed);
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(root.path().join(SPEC)).unwrap()).unwrap();
        assert_eq!(written, spec());
        assert_eq!(sync(root.path()).unwrap(), Outcome::Installed);

        fs::remove_file(root.path().join(CUDA)).unwrap();
        assert_eq!(sync(root.path()).unwrap(), Outcome::Removed);
        assert!(!root.path().join(SPEC).exists());
        assert_eq!(sync(root.path()).unwrap(), Outcome::NoGpu);
    }

    #[test]
    fn a_gpu_of_another_vendor_or_no_driver_store_gets_no_spec() {
        let root = gpu_root();
        fs::remove_dir_all(root.path().join(DRIVERS)).unwrap();
        assert_eq!(sync(root.path()).unwrap(), Outcome::NoGpu);
        let bare = tempfile::tempdir().unwrap();
        assert_eq!(sync(bare.path()).unwrap(), Outcome::NoGpu);
        assert!(!bare.path().join("run").exists());
    }
}

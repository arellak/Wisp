#![allow(unsafe_code)]

//! The disposable fast profile has a private Docker network. Keep all
//! bridge, firewall and forwarding changes in the agent's own network namespace.

use std::{
    ffi::CString,
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
    process::{Command, Stdio},
};

use rustix::{
    mount::{self, MountFlags, MountPropagationFlags, UnmountFlags},
    thread::{self, UnshareFlags},
};

const CGROUP_ROOT: &str = "/sys/fs/cgroup";

pub(super) fn prepare(args: &super::ServeArgs) -> io::Result<Option<fs::File>> {
    if !args.fast_network {
        return Ok(None);
    }
    // The control channel also selects which VM-wide operations the agent
    // permits. A disposable WSL instance must always run in shared-VM mode.
    if args.control != wisp_agent::ControlChannel::Stdio {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fast profile requires the WSL stdio control channel",
        ));
    }
    let original = isolate(&args.cgroup_root, args.fast_egress)?;
    if let Some(size) = args.fast_ephemeral_mib {
        ephemeral_storage(size)?;
    }
    Ok(original)
}

fn empty_store(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(path)?.is_dir() || fs::read_dir(path)?.next().is_some() {
                return Err(io::Error::other(format!(
                    "refusing to cover an existing store at {}",
                    path.display(),
                )));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Only called after unsharing and making mount propagation private. A failure
/// exits this process before it launches either daemon, dropping both mounts.
fn ephemeral_storage(total_mib: u32) -> io::Result<()> {
    for parent in ["/var", "/var/lib"] {
        if !fs::symlink_metadata(parent)?.is_dir() {
            return Err(io::Error::other("expected real engine store directories"));
        }
    }
    let metadata_mib = (total_mib / 8).min(64);
    let stores = [
        (
            wisp_agent_proto::daemon::DATA_ROOT,
            total_mib - metadata_mib,
            "0710",
        ),
        ("/var/lib/containerd", metadata_mib, "0700"),
    ];
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    for (target, _, _) in stores {
        if wisp_agent::mountinfo::fs_type(&mounts, target).is_some() {
            return Err(io::Error::other(format!("already mounted at {target}")));
        }
        empty_store(Path::new(target))?;
    }
    for (target, size, mode) in stores {
        let opts = CString::new(format!("size={size}m,mode={mode}")).map_err(io::Error::other)?;
        mount::mount(
            "tmpfs",
            target,
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV,
            Some(opts.as_c_str()),
        )?;
    }
    Ok(())
}

fn distro_cgroup(own: (u64, u64), init: (u64, u64), mounts: &str) -> bool {
    own.0 == init.0
        && own.1 != init.1
        && wisp_agent::mountinfo::fs_type(mounts, CGROUP_ROOT) == Some("cgroup2")
}

fn verify_cgroup(root: &Path) -> io::Result<()> {
    // On the non-systemd WSL image, init stays in the VM's initial cgroup
    // namespace (ADR-012). Compare nsfs identities without joining it.
    let identity = |path: &str| -> io::Result<_> {
        let metadata = fs::metadata(path)?;
        Ok((metadata.dev(), metadata.ino()))
    };
    if root != Path::new(CGROUP_ROOT)
        || !distro_cgroup(
            identity("/proc/self/ns/cgroup")?,
            identity("/proc/1/ns/cgroup")?,
            &fs::read_to_string("/proc/self/mountinfo")?,
        )
        // The global cgroup v2 root has no memory.max file.
        || !root.join("memory.max").is_file()
    {
        return Err(io::Error::other(
            "fast profile requires a delegated WSL cgroup v2 mount (isolateDistroCgroup)",
        ));
    }
    Ok(())
}

fn isolate(cgroup_root: &Path, egress: bool) -> io::Result<Option<fs::File>> {
    verify_cgroup(cgroup_root)?;
    let original_net = egress
        .then(|| fs::File::open("/proc/thread-self/ns/net"))
        .transpose()?;
    // SAFETY: unshare only the network and mount namespaces, never the file
    // descriptor table. This runs before the agent creates its runtime.
    unsafe { thread::unshare_unsafe(UnshareFlags::NEWNET | UnshareFlags::NEWNS) }?;
    mount::mount_change(
        "/",
        MountPropagationFlags::REC | MountPropagationFlags::PRIVATE,
    )?;

    // The inherited sysfs is still tied to WSL's network namespace. A bridge
    // created here would be missing there. Replace just the network views,
    // including the targets of the class symlinks, retaining /sys/fs/cgroup
    // and all other WSL submounts. No files are created on the guest disk.
    if !fs::symlink_metadata("/tmp")?.is_dir() {
        return Err(io::Error::other("expected a directory at /tmp"));
    }
    mount::mount(
        "sysfs",
        "/tmp",
        "sysfs",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        None,
    )?;
    mount::mount_bind("/tmp/class/net", "/sys/class/net")?;
    mount::mount_bind("/tmp/devices/virtual/net", "/sys/devices/virtual/net")?;
    mount::unmount("/tmp", UnmountFlags::empty())?;

    let status = Command::new("/bin/busybox")
        .args(["ip", "link", "set", "lo", "up"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "cannot enable private loopback ({status})",
        )));
    }
    Ok(original_net)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt, path::Path};

    #[test]
    fn ephemeral_storage_refuses_links_and_populated_directories() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("store");
        super::empty_store(&store).unwrap();
        super::empty_store(&store).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&store, &alias).unwrap();
        assert!(super::empty_store(&alias).is_err());
        let file = store.join("state");
        fs::write(&file, "keep").unwrap();
        assert!(super::empty_store(&store).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep");
    }

    #[test]
    fn a_private_network_is_insufficient_without_a_delegated_distro_cgroup() {
        let mount = "125 116 0:25 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw,nsdelegate\n";
        assert!(super::distro_cgroup((4, 101), (4, 100), mount));
        assert!(!super::distro_cgroup((4, 100), (4, 100), mount));
        assert!(!super::distro_cgroup((2, 101), (4, 100), mount));
        assert!(!super::distro_cgroup((4, 101), (4, 100), ""));
        let hidden = format!("{mount}126 116 0:30 / /sys/fs/cgroup rw - tmpfs none rw\n");
        assert!(!super::distro_cgroup((4, 101), (4, 100), &hidden));
    }

    #[test]
    #[ignore = "requires root inside a disposable fast Wisp guest"]
    fn network_sysfs_matches_the_private_namespace_and_retains_cgroups() {
        let net = fs::read_link("/proc/thread-self/ns/net").unwrap();
        let mounts = fs::read_link("/proc/thread-self/ns/mnt").unwrap();
        let cgroup = fs::metadata("/sys/fs/cgroup").unwrap();
        let original = super::isolate(Path::new("/sys/fs/cgroup"), false).unwrap();
        assert!(original.is_none());
        assert_ne!(fs::read_link("/proc/thread-self/ns/net").unwrap(), net);
        assert_ne!(fs::read_link("/proc/thread-self/ns/mnt").unwrap(), mounts);
        // Some kernels also instantiate virtual tunnel interfaces in a new
        // namespace. The two sysfs views must agree with the kernel's own list.
        let interfaces: BTreeSet<_> = fs::read_to_string("/proc/thread-self/net/dev")
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(name, _)| name.trim().to_owned())
            .collect();
        assert!(interfaces.contains("lo"));
        for dir in ["/sys/class/net", "/sys/devices/virtual/net"] {
            let entries: BTreeSet<_> = fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(entries, interfaces);
        }
        let flags = fs::read_to_string("/sys/class/net/lo/flags").unwrap();
        let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).unwrap();
        assert_ne!(flags & 1, 0, "private loopback must be up");
        let after = fs::metadata("/sys/fs/cgroup").unwrap();
        assert_eq!((after.dev(), after.ino()), (cgroup.dev(), cgroup.ino()));
    }
}

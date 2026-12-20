use std::ffi::{OsStr, OsString};

fn batch(enabled: Option<&OsStr>, mut args: impl Iterator<Item = OsString>) -> bool {
    enabled == Some(OsStr::new("1"))
        && args.next().as_deref() == Some(OsStr::new("-f"))
        && args.next().as_deref() == Some(OsStr::new("-"))
        && args.next().is_none()
}

fn engine_cgroup(groups: &str) -> bool {
    groups.lines().any(|line| line == "0::/wisp/engine")
}

fn launcher(status: &str) -> Option<u32> {
    let field = |key| status.lines().find_map(|line| line.strip_prefix(key));
    if !field("Uid:")?.split_ascii_whitespace().eq(["0"; 4]) {
        return None;
    }
    let pid = field("PPid:")?.trim().parse().ok()?;
    (pid > 1).then_some(pid)
}

#[cfg(target_os = "linux")]
pub(super) fn eligible() -> bool {
    use std::{
        env, fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
    };

    fn identity(path: &str) -> Option<(u64, u64)> {
        let metadata = fs::metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    }

    fn same(path: &str, other: &str) -> bool {
        identity(path).is_some_and(|id| identity(other) == Some(id))
    }

    if !batch(
        env::var_os("WISP_FAST_NFT").as_deref(),
        env::args_os().skip(1),
    ) {
        return false;
    }
    let Some(parent) = super::sys::root_parent() else {
        return false;
    };
    let Some(agent) = fs::read_to_string(format!("/proc/{parent}/status"))
        .ok()
        .and_then(|status| launcher(&status))
    else {
        return false;
    };
    // Moby also invokes nft inside container netns for embedded DNS. Check
    // against the agent as well as dockerd, whose threads can switch netns.
    same(&format!("/proc/{parent}/exe"), "/usr/local/bin/dockerd")
        && same(&format!("/proc/{agent}/exe"), "/usr/local/bin/wisp-agent")
        && ["net", "mnt"].iter().all(|ns| {
            let own = format!("/proc/self/ns/{ns}");
            same(&own, &format!("/proc/{parent}/ns/{ns}"))
                && same(&own, &format!("/proc/{agent}/ns/{ns}"))
        })
        && fs::read_to_string("/proc/self/cgroup").is_ok_and(|groups| engine_cgroup(&groups))
        && (0..=2).all(|fd| {
            fs::metadata(format!("/proc/self/fd/{fd}")).is_ok_and(|m| m.file_type().is_fifo())
        })
        && super::sys::root_parent() == Some(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_opted_in_stdin_batch_is_eligible() {
        let selected = |enabled: &str, flags: &[&str]| {
            batch(Some(OsStr::new(enabled)), flags.iter().map(OsString::from))
        };
        assert!(selected("1", &["-f", "-"]));
        assert!(!selected("0", &["-f", "-"]));
        assert!(!batch(None, ["-f", "-"].map(OsString::from).into_iter()));
        for flags in [
            &["-f"][..],
            &["-f", "/dev/stdin"],
            &["--file", "-"],
            &["-f", "-", "--check"],
            &["list", "ruleset"],
        ] {
            assert!(!selected("1", flags));
        }
    }

    #[test]
    fn require_a_root_daemon_with_a_live_launcher_and_the_engine_leaf() {
        assert_eq!(launcher("PPid:\t23\nUid:\t0\t0\t0\t0\n"), Some(23));
        for status in [
            "PPid: 23\nUid: 0 1 0 0",
            "PPid: 23\nUid: 0 0",
            "PPid: 1\nUid: 0 0 0 0",
            "PPid: -1\nUid: 0 0 0 0",
            "Uid: 0 0 0 0",
        ] {
            assert_eq!(launcher(status), None);
        }
        assert!(engine_cgroup("0::/wisp/engine\n"));
        assert!(!engine_cgroup("0::/wisp/engine2\n"));
        assert!(!engine_cgroup("0::/wisp/containers/abc\n"));
        assert!(!engine_cgroup("0::/\n"));
    }
}

/// The filesystem type mounted at `mount_point`, from `/proc/self/mountinfo`. The last entry
/// wins because later mounts hide earlier ones.
pub fn fs_type<'a>(mountinfo: &'a str, mount_point: &str) -> Option<&'a str> {
    mountinfo.lines().rev().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let point = left.split(' ').nth(4)?;
        let fs = right.split(' ').next()?;
        (point == mount_point).then_some(fs)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WSL: &str = "\
85 1 8:48 / / rw,relatime - ext4 /dev/sdd rw
119 85 0:63 / /run rw,nosuid,nodev shared:18 - tmpfs none rw,mode=755
125 116 0:25 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:23 - cgroup2 cgroup2 rw,nsdelegate
";

    #[test]
    fn finds_mounts() {
        assert_eq!(fs_type(WSL, "/sys/fs/cgroup"), Some("cgroup2"));
        assert_eq!(fs_type(WSL, "/run"), Some("tmpfs"));
        assert_eq!(fs_type(WSL, "/tmp"), None);
    }
}

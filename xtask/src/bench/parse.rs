use std::collections::BTreeSet;

/// One line of the in-distro reader: `<distro memory.current> <engine memory.current|-> <engine
/// usage_usec|->`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupLine {
    pub distro_memory: u64,
    pub engine_memory: Option<u64>,
    pub engine_usage_usec: Option<u64>,
}

pub fn cgroup_line(line: &str) -> Option<CgroupLine> {
    let mut fields = line.split_whitespace();
    let distro_memory = fields.next()?.parse().ok()?;
    let optional = |field: Option<&str>| field.and_then(|f| f.parse().ok());
    let engine_memory = optional(fields.next());
    let engine_usage_usec = optional(fields.next());
    Some(CgroupLine {
        distro_memory,
        engine_memory,
        engine_usage_usec,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistroState {
    Running,
    Stopped,
    Other,
}

/// The state of `name` in `wsl --list --verbose` output.
pub fn distro_state(listing: &str, name: &str) -> Option<DistroState> {
    listing.lines().find_map(|line| {
        let mut fields = line
            .trim()
            .trim_start_matches('*')
            .split_whitespace()
            .collect::<Vec<_>>()
            .into_iter();
        if fields.next()? != name {
            return None;
        }
        Some(match fields.next()? {
            "Running" => DistroState::Running,
            "Stopped" => DistroState::Stopped,
            _ => DistroState::Other,
        })
    })
}

/// The first quantity of `docker stats` MemUsage, e.g. `12.5MiB / 7.6GiB`, in bytes.
pub fn mem_usage(text: &str) -> Option<u64> {
    let used = text.split('/').next()?.trim();
    let split = used
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(used.len());
    let (number, unit) = used.split_at(split);
    let number: f64 = number.parse().ok()?;
    let factor = match unit.trim() {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        _ => return None,
    };
    Some((number * factor).round() as u64)
}

/// The engine state from `wisp status --json`.
pub fn engine_status(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    value["engine"]["status"].as_str().map(str::to_owned)
}

pub fn daemon_running(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .is_ok_and(|value| value["daemon"]["status"] == "running")
}

/// The IDs of build cache records whose description contains `marker`, from
/// `docker buildx du --verbose`.
pub fn cache_ids_with(listing: &str, marker: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut id: Option<&str> = None;
    for line in listing.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "ID" => id = Some(value.trim()),
            "Description" if value.contains(marker) => {
                if let Some(id) = id.take() {
                    ids.push(id.to_owned());
                }
            }
            _ => {}
        }
    }
    ids
}

pub fn lines(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cgroup_lines_with_and_without_the_engine() {
        assert_eq!(
            cgroup_line("15175680 1048576 2500000"),
            Some(CgroupLine {
                distro_memory: 15_175_680,
                engine_memory: Some(1_048_576),
                engine_usage_usec: Some(2_500_000),
            }),
        );
        assert_eq!(
            cgroup_line("15175680 - -"),
            Some(CgroupLine {
                distro_memory: 15_175_680,
                engine_memory: None,
                engine_usage_usec: None,
            }),
        );
        assert_eq!(cgroup_line("cat: can't open"), None);
        assert_eq!(cgroup_line(""), None);
    }

    #[test]
    fn finds_the_state_of_one_distro() {
        let listing = "  NAME                   STATE           VERSION\n\
            * docker-desktop-data    Running         2\n\
              wisp                   Stopped         2\n\
              wisp-test-bench-1      Running         2\n\
              wisp-test-bench-2      Installing      2\n";
        assert_eq!(
            distro_state(listing, "wisp-test-bench-1"),
            Some(DistroState::Running),
        );
        assert_eq!(distro_state(listing, "wisp"), Some(DistroState::Stopped));
        assert_eq!(
            distro_state(listing, "docker-desktop-data"),
            Some(DistroState::Running),
        );
        assert_eq!(
            distro_state(listing, "wisp-test-bench-2"),
            Some(DistroState::Other),
        );
        assert_eq!(distro_state(listing, "wisp-test"), None);
    }

    #[test]
    fn converts_docker_stats_memory() {
        assert_eq!(mem_usage("12.5MiB / 7.6GiB"), Some(13_107_200));
        assert_eq!(mem_usage("1.5GiB / 2GiB"), Some(1_610_612_736));
        assert_eq!(mem_usage("512KiB / 1GiB"), Some(524_288));
        assert_eq!(mem_usage("0B / 0B"), Some(0));
        assert_eq!(mem_usage("100MB / 1GB"), Some(100_000_000));
        assert_eq!(mem_usage("--"), None);
    }

    #[test]
    fn reads_wisp_status_json() {
        let json = r#"{"cli_version":"0.1.0","daemon":{"status":"running"},"engine":{"status":"stopped"}}"#;
        assert_eq!(engine_status(json).as_deref(), Some("stopped"));
        assert!(daemon_running(json));
        let down = r#"{"daemon":{"status":"not_running"},"engine":null}"#;
        assert_eq!(engine_status(down), None);
        assert!(!daemon_running(down));
        assert!(!daemon_running("not json"));
    }

    #[test]
    fn picks_build_cache_records_by_description() {
        let listing = "ID:\t\tabc123\nCreated at:\t2026-12-12\nMutable:\tfalse\n\
            Description:\tmount / from exec /bin/sh -c echo wisp-bench-7f && head -c 1\n\
            Usage count:\t1\n\n\
            ID:\t\tdef456\nDescription:\tlocal source for context\n\n\
            ID:\t\tghi789\nDescription:\tmount / from exec /bin/sh -c echo wisp-bench-7f && gzip\n";
        assert_eq!(
            cache_ids_with(listing, "wisp-bench-7f"),
            vec!["abc123".to_owned(), "ghi789".to_owned()],
        );
        assert!(cache_ids_with(listing, "wisp-bench-other").is_empty());
    }

    #[test]
    fn collects_non_empty_lines() {
        let set = lines("a:1\n\n  b:2 \n");
        assert_eq!(set.len(), 2);
        assert!(set.contains("b:2"));
    }
}

//! Renders dockerd's `daemon.json`: agent defaults, then the user's overrides, then the keys
//! the agent owns.

use serde_json::{Map, Value, json};

use crate::cgroup::CGROUP_PARENT;

pub const DOCKER_SOCKET: &str = "/var/run/docker.sock";
pub const CONTAINERD_SOCKET: &str = "/run/containerd/containerd.sock";

const MANAGED_KEYS: [&str; 3] = ["hosts", "containerd", "cgroup-parent"];
const CGROUP_DRIVER_OPT: &str = "native.cgroupdriver";
const LOG_OPTS: &str = "log-opts";
const LOG_DRIVER: &str = "log-driver";
const EXEC_OPTS: &str = "exec-opts";

#[derive(Debug, Clone, PartialEq)]
pub struct Rendered {
    pub config: Value,
    /// Override keys that were dropped because the agent manages them.
    pub ignored: Vec<String>,
}

fn defaults() -> Map<String, Value> {
    Map::from_iter([
        ("data-root".to_owned(), json!("/var/lib/docker")),
        ("storage-driver".to_owned(), json!("overlay2")),
        (LOG_DRIVER.to_owned(), json!("local")),
        (
            LOG_OPTS.to_owned(),
            json!({"max-size": "10m", "max-file": "3"}),
        ),
        (
            "features".to_owned(),
            json!({"containerd-snapshotter": false}),
        ),
    ])
}

pub fn render(overrides: &Map<String, Value>) -> Rendered {
    let mut config = defaults();
    let mut ignored = Vec::new();

    if overrides.contains_key(LOG_DRIVER) && !overrides.contains_key(LOG_OPTS) {
        config.remove(LOG_OPTS);
    }
    for (key, value) in overrides {
        if MANAGED_KEYS.contains(&key.as_str()) {
            ignored.push(key.clone());
            continue;
        }
        if key == EXEC_OPTS {
            continue;
        }
        match (config.get_mut(key), value) {
            (Some(Value::Object(base)), Value::Object(extra)) if key != LOG_OPTS => {
                base.extend(extra.clone());
            }
            _ => {
                config.insert(key.clone(), value.clone());
            }
        }
    }

    let mut exec_opts: Vec<Value> = Vec::new();
    if let Some(user) = overrides.get(EXEC_OPTS) {
        for opt in user.as_array().into_iter().flatten() {
            if opt
                .as_str()
                .is_some_and(|o| o.trim_start().starts_with(CGROUP_DRIVER_OPT))
            {
                ignored.push(format!("{EXEC_OPTS}: {}", opt.as_str().unwrap_or_default()));
            } else {
                exec_opts.push(opt.clone());
            }
        }
    }
    exec_opts.push(json!(format!("{CGROUP_DRIVER_OPT}=cgroupfs")));

    config.insert(
        "hosts".to_owned(),
        json!([format!("unix://{DOCKER_SOCKET}")]),
    );
    config.insert("containerd".to_owned(), json!(CONTAINERD_SOCKET));
    config.insert("cgroup-parent".to_owned(), json!(CGROUP_PARENT));
    config.insert(EXEC_OPTS.to_owned(), Value::Array(exec_opts));

    Rendered {
        config: Value::Object(config),
        ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overrides(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("not an object"),
        }
    }

    #[test]
    fn defaults_and_managed_keys() {
        let rendered = render(&Map::new());
        assert!(rendered.ignored.is_empty());
        assert_eq!(
            rendered.config,
            json!({
                "data-root": "/var/lib/docker",
                "storage-driver": "overlay2",
                "log-driver": "local",
                "log-opts": {"max-size": "10m", "max-file": "3"},
                "features": {"containerd-snapshotter": false},
                "hosts": ["unix:///var/run/docker.sock"],
                "containerd": "/run/containerd/containerd.sock",
                "cgroup-parent": "/wisp/containers",
                "exec-opts": ["native.cgroupdriver=cgroupfs"],
            }),
        );
    }

    #[test]
    fn overrides_merge_but_cannot_move_the_engine() {
        let rendered = render(&overrides(json!({
            "registry-mirrors": ["https://mirror.example"],
            "features": {"buildkit": true},
            "hosts": ["tcp://0.0.0.0:2375"],
            "cgroup-parent": "/elsewhere",
            "exec-opts": ["native.cgroupdriver=systemd", "native.umask=normal"],
        })));
        let config = &rendered.config;
        assert_eq!(config["registry-mirrors"][0], "https://mirror.example");
        assert_eq!(
            config["features"],
            json!({"containerd-snapshotter": false, "buildkit": true}),
        );
        assert_eq!(config["hosts"], json!(["unix:///var/run/docker.sock"]));
        assert_eq!(config["cgroup-parent"], "/wisp/containers");
        assert_eq!(
            config["exec-opts"],
            json!(["native.umask=normal", "native.cgroupdriver=cgroupfs"]),
        );
        let mut ignored = rendered.ignored.clone();
        ignored.sort();
        assert_eq!(
            ignored,
            [
                "cgroup-parent",
                "exec-opts: native.cgroupdriver=systemd",
                "hosts",
            ],
        );
    }

    #[test]
    fn another_log_driver_drops_the_default_log_opts() {
        let rendered = render(&overrides(json!({"log-driver": "json-file"})));
        assert_eq!(rendered.config["log-driver"], "json-file");
        assert!(rendered.config.get("log-opts").is_none());
        let with_opts = render(&overrides(
            json!({"log-driver": "json-file", "log-opts": {"max-size": "1m"}}),
        ));
        assert_eq!(with_opts.config["log-opts"], json!({"max-size": "1m"}));
    }
}

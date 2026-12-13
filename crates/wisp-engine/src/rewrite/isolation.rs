use serde_json::{Map, Value};

use super::paths::field;
use super::{ApiRoute, Outcome, RequestRewriter, RewriteError};

/// Container isolation an administrator can enforce through machine policy (GH-234). Only new
/// requests are checked: existing containers keep running and restart unchanged. Anyone with
/// access to the engine distro itself can bypass these application-level checks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IsolationRules {
    pub deny_privileged: bool,
    pub deny_host_namespaces: bool,
    pub deny_engine_socket: bool,
}

impl IsolationRules {
    pub fn any(self) -> bool {
        self.deny_privileged || self.deny_host_namespaces || self.deny_engine_socket
    }
}

pub struct IsolationRewriter(pub IsolationRules);

const PRIVILEGED: &str = "Privileged mode";
const CAPABILITIES: &str = "Adding the ALL or SYS_ADMIN capability";
const UNCONFINED: &str = "Turning off seccomp or AppArmor";
const HOST_NAMESPACE: &str = "Sharing the host's network, PID, IPC, UTS, user or cgroup namespace";
const ENGINE_SOCKET: &str = "Mounting the engine's Docker or containerd socket";

const SOCKETS: [&str; 3] = [
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/run/containerd/containerd.sock",
];

fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// A bind of the socket itself or of any folder above it exposes the engine.
fn exposes_socket(source: &str) -> bool {
    if !source.starts_with('/') {
        return false;
    }
    let source = normalize(source);
    SOCKETS.iter().any(|socket| {
        source == "/" || *socket == source || socket.starts_with(&format!("{source}/"))
    })
}

fn text<'a>(object: &'a Map<String, Value>, name: &str) -> &'a str {
    field(object, name).and_then(Value::as_str).unwrap_or("")
}

fn strings<'a>(object: &'a Map<String, Value>, name: &str) -> impl Iterator<Item = &'a str> {
    field(object, name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn objects<'a>(
    object: &'a Map<String, Value>,
    name: &str,
) -> impl Iterator<Item = &'a Map<String, Value>> {
    field(object, name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn denied(denied: &'static str) -> Result<(), RewriteError> {
    Err(RewriteError::Policy { denied })
}

fn powerful(capability: &str) -> bool {
    let name = capability.trim().to_ascii_uppercase();
    matches!(
        name.strip_prefix("CAP_").unwrap_or(&name),
        "ALL" | "SYS_ADMIN",
    )
}

fn bind_sources(host: &Map<String, Value>) -> impl Iterator<Item = &str> {
    let binds = strings(host, "Binds").map(|spec| spec.split(':').next().unwrap_or(""));
    let mounts = objects(host, "Mounts")
        .filter(|mount| text(mount, "Type") == "bind")
        .map(|mount| text(mount, "Source"));
    binds.chain(mounts)
}

impl IsolationRewriter {
    fn container(&self, body: &Map<String, Value>) -> Result<(), RewriteError> {
        let Some(host) = field(body, "HostConfig").and_then(Value::as_object) else {
            return Ok(());
        };
        let rules = self.0;
        if rules.deny_privileged {
            if field(host, "Privileged").and_then(Value::as_bool) == Some(true) {
                return denied(PRIVILEGED);
            }
            if strings(host, "CapAdd").any(powerful) {
                return denied(CAPABILITIES);
            }
            if strings(host, "SecurityOpt").any(|option| {
                let option = option.replace('=', ":");
                option == "seccomp:unconfined" || option == "apparmor:unconfined"
            }) {
                return denied(UNCONFINED);
            }
        }
        if rules.deny_host_namespaces
            && [
                "NetworkMode",
                "PidMode",
                "IpcMode",
                "UTSMode",
                "UsernsMode",
                "CgroupnsMode",
            ]
            .iter()
            .any(|mode| text(host, mode) == "host")
        {
            return denied(HOST_NAMESPACE);
        }
        if rules.deny_engine_socket && bind_sources(host).any(exposes_socket) {
            return denied(ENGINE_SOCKET);
        }
        Ok(())
    }

    fn service(&self, body: &Map<String, Value>) -> Result<(), RewriteError> {
        let Some(task) = field(body, "TaskTemplate").and_then(Value::as_object) else {
            return Ok(());
        };
        let rules = self.0;
        if let Some(spec) = field(task, "ContainerSpec").and_then(Value::as_object) {
            if rules.deny_privileged && strings(spec, "CapabilityAdd").any(powerful) {
                return denied(CAPABILITIES);
            }
            if rules.deny_engine_socket
                && objects(spec, "Mounts")
                    .filter(|mount| text(mount, "Type") == "bind")
                    .any(|mount| exposes_socket(text(mount, "Source")))
            {
                return denied(ENGINE_SOCKET);
            }
        }
        let host_network = objects(task, "Networks")
            .chain(objects(body, "Networks"))
            .any(|network| text(network, "Target") == "host");
        if rules.deny_host_namespaces && host_network {
            return denied(HOST_NAMESPACE);
        }
        Ok(())
    }

    fn volume(&self, body: &Map<String, Value>) -> Result<(), RewriteError> {
        let Some(options) = field(body, "DriverOpts").and_then(Value::as_object) else {
            return Ok(());
        };
        let bind = text(options, "o")
            .split(',')
            .any(|option| matches!(option.trim(), "bind" | "rbind"));
        if self.0.deny_engine_socket && bind && exposes_socket(text(options, "device")) {
            return denied(ENGINE_SOCKET);
        }
        Ok(())
    }
}

impl RequestRewriter for IsolationRewriter {
    fn handles(&self, route: ApiRoute) -> bool {
        let rules = self.0;
        match route {
            ApiRoute::ContainerCreate | ApiRoute::ServiceCreate | ApiRoute::ServiceUpdate => {
                rules.any()
            }
            ApiRoute::ExecCreate => rules.deny_privileged,
            ApiRoute::VolumeCreate => rules.deny_engine_socket,
        }
    }

    fn rewrite(&self, route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        let Some(body) = body.as_object() else {
            return Ok(Outcome::Unchanged);
        };
        match route {
            ApiRoute::ContainerCreate => self.container(body)?,
            ApiRoute::ServiceCreate | ApiRoute::ServiceUpdate => self.service(body)?,
            ApiRoute::VolumeCreate => self.volume(body)?,
            ApiRoute::ExecCreate => {
                if self.0.deny_privileged
                    && field(body, "Privileged").and_then(Value::as_bool) == Some(true)
                {
                    denied(PRIVILEGED)?;
                }
            }
        }
        Ok(Outcome::Unchanged)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wisp_core::{ErrorCode, HasErrorCode};

    use super::*;

    const ALL: IsolationRules = IsolationRules {
        deny_privileged: true,
        deny_host_namespaces: true,
        deny_engine_socket: true,
    };

    fn check(rules: IsolationRules, route: ApiRoute, mut body: Value) -> Result<(), RewriteError> {
        let rewriter = IsolationRewriter(rules);
        assert!(rewriter.handles(route));
        let before = body.clone();
        let result = rewriter.rewrite(route, &mut body).map(drop);
        assert_eq!(body, before);
        result
    }

    fn container(host: Value) -> Value {
        json!({"Image": "alpine", "HostConfig": host})
    }

    #[test]
    fn each_rule_refuses_its_own_requests_with_a_403() {
        let refused = [
            json!({"Privileged": true}),
            json!({"privileged": true}),
            json!({"CapAdd": ["SYS_ADMIN"]}),
            json!({"CapAdd": ["cap_all"]}),
            json!({"SecurityOpt": ["seccomp=unconfined"]}),
            json!({"SecurityOpt": ["apparmor:unconfined"]}),
            json!({"NetworkMode": "host"}),
            json!({"PidMode": "host"}),
            json!({"UsernsMode": "host"}),
            json!({"Binds": ["/var/run/docker.sock:/var/run/docker.sock"]}),
            json!({"Binds": ["//var//run/:/host-run"]}),
            json!({"Binds": ["/:/host:ro"]}),
            json!({"Binds": ["/run/containerd/../docker.sock:/s"]}),
            json!({"Mounts": [{"Type": "bind", "Source": "/run", "Target": "/r"}]}),
        ];
        for host in refused {
            let err = check(ALL, ApiRoute::ContainerCreate, container(host.clone())).unwrap_err();
            assert_eq!(err.status(), 403, "{host}");
            assert_eq!(err.code(), ErrorCode::PermissionDenied);
            assert!(err.to_string().contains("administrator's Wisp policy"));
        }
        let allowed = [
            json!({}),
            json!({"Privileged": false, "CapAdd": ["NET_ADMIN"]}),
            json!({"NetworkMode": "bridge", "PidMode": "container:abc"}),
            json!({"SecurityOpt": ["no-new-privileges"]}),
            json!({"Binds": ["/mnt/c/src:/src", "data:/data", "/var/lib/app:/app"]}),
            json!({"Mounts": [{"Type": "volume", "Source": "/run", "Target": "/r"}]}),
        ];
        for host in allowed {
            check(ALL, ApiRoute::ContainerCreate, container(host.clone()))
                .unwrap_or_else(|e| panic!("{host}: {e}"));
        }
    }

    #[test]
    fn rules_are_independent() {
        let only_socket = IsolationRules {
            deny_engine_socket: true,
            ..IsolationRules::default()
        };
        let rewriter = IsolationRewriter(only_socket);
        assert!(!rewriter.handles(ApiRoute::ExecCreate));
        check(
            only_socket,
            ApiRoute::ContainerCreate,
            container(json!({"Privileged": true, "NetworkMode": "host"})),
        )
        .unwrap();
        assert!(
            check(
                only_socket,
                ApiRoute::ContainerCreate,
                container(json!({"Binds": ["/run/docker.sock:/s"]})),
            )
            .is_err(),
        );
        assert!(!IsolationRules::default().any());
        assert!(!IsolationRewriter(IsolationRules::default()).handles(ApiRoute::ContainerCreate));
    }

    #[test]
    fn exec_services_and_volumes_are_covered() {
        assert!(
            check(
                ALL,
                ApiRoute::ExecCreate,
                json!({"Privileged": true, "Cmd": ["sh"]})
            )
            .is_err(),
        );
        check(ALL, ApiRoute::ExecCreate, json!({"Cmd": ["sh"]})).unwrap();
        let service = |spec: Value, networks: Value| json!({"TaskTemplate": {"ContainerSpec": spec, "Networks": networks}});
        for body in [
            service(json!({"CapabilityAdd": ["CAP_SYS_ADMIN"]}), json!([])),
            service(
                json!({"Mounts": [{"Type": "bind", "Source": "/var/run/docker.sock"}]}),
                json!([]),
            ),
            service(json!({}), json!([{"Target": "host"}])),
        ] {
            assert!(
                check(ALL, ApiRoute::ServiceCreate, body.clone()).is_err(),
                "{body}",
            );
            assert!(check(ALL, ApiRoute::ServiceUpdate, body).is_err());
        }
        check(
            ALL,
            ApiRoute::ServiceCreate,
            service(json!({"Image": "nginx"}), json!([{"Target": "web"}])),
        )
        .unwrap();
        let volume = |o: &str, device: &str| json!({"Name": "v", "DriverOpts": {"type": "none", "o": o, "device": device}});
        assert!(check(ALL, ApiRoute::VolumeCreate, volume("bind", "/var/run")).is_err());
        check(ALL, ApiRoute::VolumeCreate, volume("bind", "/mnt/c/data")).unwrap();
        check(ALL, ApiRoute::VolumeCreate, volume("size=1g", "/run")).unwrap();
    }
}

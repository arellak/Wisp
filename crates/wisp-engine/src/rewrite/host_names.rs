use serde_json::{Map, Value};
use wisp_platform::engine::HostGateway;

use super::paths::{field, field_name_matches, fields_mut};
use super::{ApiRoute, Outcome, RequestRewriter, RewriteError};

/// dockerd replaces it with its `host-gateway-ip`, the Windows host's address (GH-28).
pub const HOST_GATEWAY: &str = "host-gateway";
/// The names Docker Desktop resolves to the host in every container.
pub const HOST_NAMES: [&str; 2] = ["host.docker.internal", "gateway.docker.internal"];

/// Adds each of [`HOST_NAMES`] the request does not map itself, while `enabled` returns `true`:
/// to `HostConfig.ExtraHosts` on container create, and to the swarm service's
/// `TaskTemplate.ContainerSpec.Hosts` on service create and update.
pub struct HostNamesRewriter<F> {
    enabled: F,
    gateway: Box<dyn Fn() -> HostGateway + Send + Sync>,
}

impl<F: Fn() -> bool + Send + Sync> HostNamesRewriter<F> {
    pub fn new(enabled: F) -> Self {
        Self {
            enabled,
            gateway: Box::new(|| HostGateway::Configured),
        }
    }

    pub fn with_gateway(
        mut self,
        gateway: impl Fn() -> HostGateway + Send + Sync + 'static,
    ) -> Self {
        self.gateway = Box::new(gateway);
        self
    }
}

impl<F: Fn() -> bool + Send + Sync> RequestRewriter for HostNamesRewriter<F> {
    fn handles(&self, route: ApiRoute) -> bool {
        matches!(
            route,
            ApiRoute::ContainerCreate | ApiRoute::ServiceCreate | ApiRoute::ServiceUpdate,
        ) && (self.enabled)()
    }

    fn rewrite(&self, route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        let updated;
        let address = match (self.gateway)() {
            HostGateway::Configured => HOST_GATEWAY,
            HostGateway::Updated(ip) => {
                updated = ip.to_string();
                &updated
            }
            HostGateway::Unavailable => return Ok(Outcome::Unchanged),
        };
        Ok(match route {
            ApiRoute::ContainerCreate => add_container_hosts(body, address),
            ApiRoute::ServiceCreate | ApiRoute::ServiceUpdate => add_service_hosts(body, address),
            ApiRoute::VolumeCreate | ApiRoute::ExecCreate => Outcome::Unchanged,
        })
    }
}

/// Leaves bodies dockerd would reject alone: a non-object `HostConfig` or `ExtraHosts` that is
/// not a list, and containers that share another container's network, where dockerd refuses
/// any extra host.
pub fn add_host_names(body: &mut Value) -> Outcome {
    add_container_hosts(body, HOST_GATEWAY)
}

fn add_container_hosts(body: &mut Value, address: &str) -> Outcome {
    let Some(body) = body.as_object_mut() else {
        return Outcome::Unchanged;
    };
    let host_config = last_field_or_insert(body, "HostConfig");
    if host_config.is_null() {
        *host_config = Value::Object(Map::new());
    }
    let Some(host_config) = host_config.as_object_mut() else {
        return Outcome::Unchanged;
    };
    if joins_container_network(host_config) {
        return Outcome::Unchanged;
    }
    let extra_hosts = last_field_or_insert(host_config, "ExtraHosts");
    if extra_hosts.is_null() {
        *extra_hosts = Value::Array(Vec::new());
    }
    let Some(extra_hosts) = extra_hosts.as_array_mut() else {
        return Outcome::Unchanged;
    };
    let missing: Vec<&str> = HOST_NAMES
        .into_iter()
        .filter(|name| {
            !extra_hosts
                .iter()
                .filter_map(Value::as_str)
                .any(|entry| maps_name(entry, name))
        })
        .collect();
    if missing.is_empty() {
        return Outcome::Unchanged;
    }
    extra_hosts.extend(
        missing
            .into_iter()
            .map(|name| Value::String(format!("{name}:{address}"))),
    );
    Outcome::Changed
}

/// Swarm's `Hosts` entries are `/etc/hosts` lines, `address name [alias…]`; the executor turns
/// each into the extra host `name:address` of the task's container, so `host-gateway` works
/// there as well. Specs without a `ContainerSpec` (plugins, network attachments) stay unchanged.
pub fn add_service_host_names(body: &mut Value) -> Outcome {
    add_service_hosts(body, HOST_GATEWAY)
}

fn add_service_hosts(body: &mut Value, address: &str) -> Outcome {
    let Some(spec) = body
        .as_object_mut()
        .and_then(|body| fields_mut(body, "TaskTemplate").last())
        .and_then(Value::as_object_mut)
        .and_then(|task| fields_mut(task, "ContainerSpec").last())
        .and_then(Value::as_object_mut)
    else {
        return Outcome::Unchanged;
    };
    let hosts = last_field_or_insert(spec, "Hosts");
    if hosts.is_null() {
        *hosts = Value::Array(Vec::new());
    }
    let Some(hosts) = hosts.as_array_mut() else {
        return Outcome::Unchanged;
    };
    let missing: Vec<&str> = HOST_NAMES
        .into_iter()
        .filter(|name| {
            !hosts
                .iter()
                .filter_map(Value::as_str)
                .any(|entry| hosts_line_maps(entry, name))
        })
        .collect();
    if missing.is_empty() {
        return Outcome::Unchanged;
    }
    hosts.extend(
        missing
            .into_iter()
            .map(|name| Value::String(format!("{address} {name}"))),
    );
    Outcome::Changed
}

fn hosts_line_maps(entry: &str, name: &str) -> bool {
    entry
        .split_whitespace()
        .skip(1)
        .any(|host| host.eq_ignore_ascii_case(name))
}

/// An entry is `name:address`; the docker CLI also accepts `name=address`.
fn maps_name(entry: &str, name: &str) -> bool {
    entry
        .split([':', '='])
        .next()
        .is_some_and(|host| host.trim().eq_ignore_ascii_case(name))
}

fn joins_container_network(host_config: &Map<String, Value>) -> bool {
    field(host_config, "NetworkMode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode.starts_with("container:"))
}

/// Go's decoder keeps the last key that matches case-insensitively.
fn last_field_or_insert<'a>(object: &'a mut Map<String, Value>, name: &str) -> &'a mut Value {
    let key = object
        .keys()
        .rfind(|key| field_name_matches(key, name))
        .cloned()
        .unwrap_or_else(|| name.to_owned());
    object.entry(key).or_insert(Value::Null)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{BodyRewrite, rewrite_body};
    use super::*;

    fn rewritten(mut body: Value) -> (Outcome, Value) {
        let outcome = add_host_names(&mut body);
        (outcome, body)
    }

    fn defaults() -> Value {
        json!([
            "host.docker.internal:host-gateway",
            "gateway.docker.internal:host-gateway"
        ])
    }

    #[test]
    fn adds_both_names_when_extra_hosts_is_missing_null_or_empty() {
        for host_config in [
            json!({}),
            json!({"ExtraHosts": null}),
            json!({"ExtraHosts": []}),
        ] {
            let (outcome, body) = rewritten(json!({"Image": "alpine", "HostConfig": host_config}));
            assert_eq!(outcome, Outcome::Changed);
            assert_eq!(body["HostConfig"]["ExtraHosts"], defaults());
        }
    }

    #[test]
    fn requests_pick_up_mirrored_changes_and_preserve_explicit_aliases() {
        let (tx, rx) = tokio::sync::watch::channel(HostGateway::Configured);
        let rewriter = HostNamesRewriter::new(|| true).with_gateway(move || *rx.borrow());
        let create = |mut body: Value| {
            rewriter
                .rewrite(ApiRoute::ContainerCreate, &mut body)
                .unwrap();
            body
        };
        let first = create(json!({}));
        tx.send_replace(HostGateway::Unavailable);
        assert_eq!(create(json!({})), json!({}));
        tx.send_replace(HostGateway::Updated("192.0.2.78".parse().unwrap()));
        let body = create(json!({"HostConfig": {"ExtraHosts": ["host.docker.internal:10.1.1.1"]}}));
        assert_eq!(
            body["HostConfig"]["ExtraHosts"],
            json!([
                "host.docker.internal:10.1.1.1",
                "gateway.docker.internal:192.0.2.78"
            ]),
        );
        let mut service = json!({"TaskTemplate": {"ContainerSpec": {}}});
        rewriter
            .rewrite(ApiRoute::ServiceCreate, &mut service)
            .unwrap();
        assert_eq!(
            service["TaskTemplate"]["ContainerSpec"]["Hosts"],
            json!([
                "192.0.2.78 host.docker.internal",
                "192.0.2.78 gateway.docker.internal"
            ]),
        );
        assert_eq!(first["HostConfig"]["ExtraHosts"], defaults());
    }

    #[test]
    fn creates_a_missing_or_null_host_config() {
        for body in [json!({"Image": "alpine"}), json!({"HostConfig": null})] {
            let (outcome, body) = rewritten(body);
            assert_eq!(outcome, Outcome::Changed);
            assert_eq!(body["HostConfig"], json!({"ExtraHosts": defaults()}));
        }
    }

    #[test]
    fn keeps_user_entries_and_adds_only_the_missing_name() {
        let (outcome, body) = rewritten(json!({"HostConfig": {"ExtraHosts": [
            "db:10.0.0.5",
            "HOST.docker.internal:192.168.1.20",
        ]}}));
        assert_eq!(outcome, Outcome::Changed);
        assert_eq!(
            body["HostConfig"]["ExtraHosts"],
            json!([
                "db:10.0.0.5",
                "HOST.docker.internal:192.168.1.20",
                "gateway.docker.internal:host-gateway",
            ]),
        );
    }

    #[test]
    fn user_mappings_in_either_syntax_are_not_duplicated() {
        let entries = json!([
            "host.docker.internal=::1",
            "gateway.docker.internal:host-gateway",
        ]);
        let (outcome, body) = rewritten(json!({"HostConfig": {"ExtraHosts": entries.clone()}}));
        assert_eq!(outcome, Outcome::Unchanged);
        assert_eq!(body["HostConfig"]["ExtraHosts"], entries);
    }

    #[test]
    fn similar_names_do_not_count_as_mapped() {
        let (_, body) = rewritten(json!({"HostConfig": {"ExtraHosts": [
            "host.docker.internal.example:10.0.0.1",
            "my-host.docker.internal:10.0.0.2",
        ]}}));
        assert_eq!(
            body["HostConfig"]["ExtraHosts"].as_array().unwrap().len(),
            4,
        );
    }

    #[test]
    fn container_network_mode_and_invalid_shapes_stay_unchanged() {
        for body in [
            json!({"HostConfig": {"NetworkMode": "container:abc", "ExtraHosts": null}}),
            json!({"HostConfig": {"networkmode": "container:abc"}}),
            json!({"HostConfig": {"ExtraHosts": "host.docker.internal:1.2.3.4"}}),
            json!({"HostConfig": []}),
            json!([]),
        ] {
            let (outcome, after) = rewritten(body.clone());
            assert_eq!(outcome, Outcome::Unchanged, "{body}");
            assert_eq!(after, body);
        }
    }

    #[test]
    fn other_network_modes_get_the_names() {
        for mode in ["default", "bridge", "host", "none", "app_net"] {
            let (outcome, body) = rewritten(json!({"HostConfig": {"NetworkMode": mode}}));
            assert_eq!(outcome, Outcome::Changed, "{mode}");
            assert_eq!(body["HostConfig"]["ExtraHosts"], defaults(), "{mode}");
        }
    }

    #[test]
    fn the_key_go_decodes_is_the_one_extended() {
        let (_, body) = rewritten(json!({"hostconfig": {"extrahosts": ["a:1.1.1.1"]}}));
        assert_eq!(
            body,
            json!({"hostconfig": {"extrahosts": [
                "a:1.1.1.1",
                "host.docker.internal:host-gateway",
                "gateway.docker.internal:host-gateway",
            ]}}),
        );
    }

    #[test]
    fn rewrites_creates_on_every_api_version_while_enabled() {
        let body = br#"{"Image":"alpine","HostConfig":{"ExtraHosts":null,"Binds":null}}"#;
        let rewriter = HostNamesRewriter::new(|| true);
        for target in [
            "/containers/create",
            "/v1.24/containers/create?name=web",
            "/v1.41/containers/create",
            "/v1.52/containers/create",
        ] {
            let route = ApiRoute::parse("POST", target).unwrap();
            let BodyRewrite::Replaced(out) = rewrite_body(&rewriter, route, body).unwrap() else {
                panic!("{target} was not rewritten");
            };
            let out: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(out["HostConfig"]["ExtraHosts"], defaults(), "{target}");
            assert_eq!(out["HostConfig"]["Binds"], Value::Null);
        }
        let route = ApiRoute::parse("POST", "/v1.52/volumes/create").unwrap();
        assert!(!rewriter.handles(route));
    }

    #[test]
    fn service_specs_get_the_names_as_hosts_lines() {
        let body = json!({
            "Name": "web",
            "TaskTemplate": {"ContainerSpec": {"Image": "nginx", "Hosts": ["10.0.0.5 db"]}},
        });
        let rewriter = HostNamesRewriter::new(|| true);
        for target in [
            "/v1.52/services/create",
            "/v1.52/services/abc/update?version=3",
        ] {
            let route = ApiRoute::parse("POST", target).unwrap();
            assert!(rewriter.handles(route), "{target}");
            let mut body = body.clone();
            assert_eq!(
                rewriter.rewrite(route, &mut body).unwrap(),
                Outcome::Changed,
            );
            assert_eq!(
                body["TaskTemplate"]["ContainerSpec"]["Hosts"],
                json!([
                    "10.0.0.5 db",
                    "host-gateway host.docker.internal",
                    "host-gateway gateway.docker.internal",
                ]),
                "{target}",
            );
        }
    }

    #[test]
    fn service_specs_keep_their_own_mappings_and_odd_shapes() {
        let mut mapped = json!({"TaskTemplate": {"ContainerSpec": {"Hosts": [
            "192.168.1.20 HOST.docker.internal",
            "10.0.0.1 gw gateway.docker.internal",
        ]}}});
        let before = mapped.clone();
        assert_eq!(add_service_host_names(&mut mapped), Outcome::Unchanged);
        assert_eq!(mapped, before);

        let mut missing = json!({"taskTemplate": {"containerSpec": {"Image": "alpine"}}});
        assert_eq!(add_service_host_names(&mut missing), Outcome::Changed);
        assert_eq!(
            missing["taskTemplate"]["containerSpec"]["Hosts"]
                .as_array()
                .unwrap()
                .len(),
            2,
        );

        for body in [
            json!({"TaskTemplate": {"PluginSpec": {"Name": "x"}}}),
            json!({"TaskTemplate": {"ContainerSpec": {"Hosts": "1.2.3.4 a"}}}),
            json!({"Name": "no-template"}),
            json!([]),
        ] {
            let mut after = body.clone();
            assert_eq!(
                add_service_host_names(&mut after),
                Outcome::Unchanged,
                "{body}",
            );
            assert_eq!(after, body);
        }
    }

    #[test]
    fn a_disabled_rewriter_handles_nothing() {
        let rewriter = HostNamesRewriter::new(|| false);
        assert!(!rewriter.handles(ApiRoute::ContainerCreate));
        assert_eq!(
            rewrite_body(&rewriter, ApiRoute::ContainerCreate, b"{}").unwrap(),
            BodyRewrite::Unchanged,
        );
    }
}

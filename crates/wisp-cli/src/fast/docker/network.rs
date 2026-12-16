//! Local bridge operations and live Docker port bindings.

use std::net::Ipv4Addr;

use anyhow::{Context, Result, ensure};
use hyper::Method;
use serde_json::{Value, json};

use super::{
    Engine, Output,
    command::{label, name, option, port_number},
    process,
};

pub(super) enum Operation<'a> {
    Create(Value),
    Connect(&'a str, &'a str, Vec<&'a str>),
    Disconnect {
        network: &'a str,
        container: &'a str,
        force: bool,
    },
    Remove(&'a str),
}

impl<'a> Operation<'a> {
    pub fn parse(args: &'a [String]) -> Option<Self> {
        let [kind, verb, rest @ ..] = args else {
            return None;
        };
        if kind != "network" {
            return None;
        }
        match (verb.as_str(), rest) {
            ("create", [options @ .., network]) if name(network) => {
                let mut words = options.iter().map(String::as_str);
                let mut driver = None;
                let mut labels = serde_json::Map::new();
                let mut body = json!({
                    "Name": network,
                    "Driver": "bridge",
                    "IPAM": {"Driver": "default", "Options": {}, "Config": []},
                    "Options": {},
                });
                while let Some(word) = words.next() {
                    if let Some(value) = option(word, &mut words, &["--driver", "-d"]) {
                        if value != "bridge" || driver.replace(value).is_some() {
                            return None;
                        }
                    } else if let Some(value) = option(word, &mut words, &["--label"]) {
                        label(&mut labels, value)?;
                    } else if word == "--internal" && body["Internal"].is_null() {
                        body["Internal"] = json!(true);
                    } else if word == "--attachable" && body["Attachable"].is_null() {
                        body["Attachable"] = json!(true);
                    } else {
                        return None;
                    }
                }
                body["Labels"] = Value::Object(labels);
                Some(Self::Create(body))
            }
            ("connect", [options @ .., network, container]) if name(network) && name(container) => {
                let mut words = options.iter().map(String::as_str);
                let mut aliases = Vec::new();
                while let Some(word) = words.next() {
                    let value = option(word, &mut words, &["--alias"])?;
                    if !name(value) {
                        return None;
                    }
                    aliases.push(value);
                }
                Some(Self::Connect(network, container, aliases))
            }
            ("disconnect", [options @ .., network, container])
                if name(network) && name(container) =>
            {
                let force = match options {
                    [] => false,
                    [flag] if matches!(flag.as_str(), "-f" | "--force") => true,
                    _ => return None,
                };
                Some(Self::Disconnect {
                    network,
                    container,
                    force,
                })
            }
            ("rm", [network]) if name(network) => Some(Self::Remove(network)),
            _ => None,
        }
    }

    pub async fn execute(self, engine: &Engine) -> Result<Option<Output>> {
        let mut output = Output::default();
        match self {
            Self::Create(body) => {
                // API 1.52 checks duplicate names in the daemon.
                let created = engine.create("/networks/create", &body).await?;
                let id = bridge_id(&created)?;
                ensure!(
                    created["Warning"].is_string(),
                    "invalid Docker network warning",
                );
                output.stdout = format!("{id}\n").into_bytes();
            }
            Self::Connect(network, container, aliases) => {
                let body = json!({
                    "Container": container,
                    "EndpointConfig": {"IPAMConfig": {}, "Aliases": aliases, "DriverOpts": {}},
                });
                engine
                    .post_empty(&format!("/networks/{network}/connect"), &body)
                    .await?;
            }
            Self::Disconnect {
                network,
                container,
                force,
            } => {
                let body = json!({"Container": container, "Force": force});
                engine
                    .post_empty(&format!("/networks/{network}/disconnect"), &body)
                    .await?;
            }
            Self::Remove(network) => {
                // Let Docker resolve names and ambiguous prefixes. Ingress
                // removal requires the CLI's interactive confirmation.
                let info = engine
                    .get(&format!("/networks/{network}"))
                    .await?
                    .with_context(|| format!("network {network} not found"))?;
                let ingress = info["Ingress"]
                    .as_bool()
                    .context("missing network ingress flag")?;
                let scope = info["Scope"].as_str().context("missing network scope")?;
                let driver = info["Driver"].as_str().context("missing network driver")?;
                if ingress || scope != "local" || driver != "bridge" {
                    return Ok(None);
                }
                let id = bridge_id(&info)?;
                let actual = info["Name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("missing network name")?;
                ensure!(
                    actual == network || id.starts_with(network),
                    "Docker returned a different network",
                );
                // Pin the inspected identity even if the name is reused.
                engine
                    .change(Method::DELETE, &format!("/networks/{id}"))
                    .await?;
                output.stdout = format!("{network}\n").into_bytes();
            }
        }
        Ok(Some(output))
    }
}

// Docker sorts multiple bindings and reports unpublished ports specially.
// The inspect is read-only, so those cases can still use the official CLI.
pub(super) fn published_port(info: &Value, private: u16) -> Option<Output> {
    let ports = &info["NetworkSettings"]["Ports"];
    let [binding] = ports[format!("{private}/tcp")].as_array()?.as_slice() else {
        return None;
    };
    let ip = binding["HostIp"].as_str()?.parse::<Ipv4Addr>().ok()?;
    let port = port_number(binding["HostPort"].as_str()?)?;
    Some(Output {
        stdout: format!("{ip}:{port}\n").into_bytes(),
        ..Output::default()
    })
}

fn bridge_id(value: &Value) -> Result<&str> {
    let id = process::object_id(value)?;
    ensure!(
        !id.bytes().any(|b| b.is_ascii_uppercase()),
        "invalid Docker bridge ID",
    );
    Ok(id)
}

#[cfg(test)]
mod networking {
    use serde_json::json;

    use super::super::tests::{ID, args, exchange, fixture, json_response};

    const EMPTY: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const REMOVED: &str = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn unsupported_forms_fall_back_before_any_request() {
        let client = fixture(vec![]);
        for words in [
            &["network", "create", "-d", "overlay", "frontend"][..],
            &["network", "create", "--internal"],
            &["network", "create", "--internal", "--internal", "net"],
            &["network", "create", "--driver", "bridge"],
            &["network", "create", "--label", "broken/key=v", "net"],
            &[
                "network", "create", "--label", "keep=a", "--label", "keep=b", "net",
            ],
            &["network", "connect", "--alias", "bad?alias", "net", "db"],
            &["network", "connect", "--alias", "net", "db"],
            &["network", "create", "net/../other"],
            &["network", "connect", "backend", "db", "--alias", "a"],
            &["network", "connect", "backend?extra=1", "db"],
            &["network", "disconnect", "backend", "db\0"],
            &["network", "disconnect", "-f", "db"],
            &["network", "disconnect", "--force", "-f", "backend", "db"],
            &["network", "disconnect", "--force=false", "backend", "db"],
            &["network", "disconnect", "--force", "backend?", "db"],
            &["network", "disconnect", "backend", "db", "--force"],
            &["network", "rm", "one", "two"],
            &["network", "rm", "--force", "one"],
            &["network", "rm", ".."],
        ] {
            assert!(
                client.execute(&args(words)).await.unwrap().is_none(),
                "{words:?}",
            );
        }
    }

    #[tokio::test]
    async fn only_an_explicit_force_flag_forces_disconnection() {
        for flag in ["-f", "--force"] {
            let (pipe, sent) = exchange("POST", "/networks/web/disconnect", EMPTY);
            let result = fixture(vec![pipe])
                .execute(&args(&["network", "disconnect", flag, "web", "worker"]))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sent.await.unwrap(),
                json!({"Container":"worker", "Force":true}),
            );
            assert!(result.stdout.is_empty() && result.stderr.is_empty());
        }
    }

    #[tokio::test]
    async fn a_failed_forced_disconnect_is_never_replayed() {
        let (pipe, sent) = exchange(
            "POST",
            "/networks/web/disconnect",
            json_response(403, json!({"message":"denied"})),
        );
        let error = fixture(vec![pipe])
            .execute(&args(&["network", "disconnect", "-f", "web", "worker"]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("denied"));
        assert_eq!(sent.await.unwrap()["Force"], true);
    }

    #[tokio::test]
    async fn default_bridge_creation_prints_only_the_full_id() {
        let (pipe, sent) = exchange(
            "POST",
            "/networks/create",
            json_response(201, json!({"Id":ID, "Warning":"advisory"})),
        );
        let client = fixture(vec![pipe]);
        let out = client
            .execute(&args(&["network", "create", "app_net"]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sent.await.unwrap(),
            json!({
                "Name":"app_net", "Driver":"bridge", "Options":{}, "Labels":{},
                "IPAM":{"Driver":"default", "Options":{}, "Config":[]},
            }),
        );
        assert_eq!(out.code, 0);
        assert_eq!(out.stdout, format!("{ID}\n").as_bytes());
        assert!(out.stderr.is_empty());
    }

    #[tokio::test]
    async fn private_bridges_and_scoped_dns_aliases_reach_the_daemon() {
        let (create, created) = exchange(
            "POST",
            "/networks/create",
            json_response(201, json!({"Id":ID, "Warning":""})),
        );
        let (connect, attached) = exchange("POST", "/networks/inner/connect", EMPTY);
        let client = fixture(vec![create, connect]);
        let result = client
            .execute(&args(&[
                "network",
                "create",
                "--internal",
                "--attachable",
                "-d",
                "bridge",
                "--label=purpose=ci",
                "inner",
            ]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.stdout, format!("{ID}\n").as_bytes());
        let body = created.await.unwrap();
        assert_eq!(body["Internal"], true);
        assert_eq!(body["Attachable"], true);
        assert_eq!(body["Labels"], json!({"purpose":"ci"}));
        let result = client
            .execute(&args(&[
                "network",
                "connect",
                "--alias",
                "api",
                "--alias=writer",
                "inner",
                "server",
            ]))
            .await
            .unwrap()
            .unwrap();
        assert!(result.stdout.is_empty());
        let body = attached.await.unwrap();
        assert_eq!(body["Container"], "server");
        assert_eq!(body["EndpointConfig"]["Aliases"], json!(["api", "writer"]));
    }

    #[tokio::test]
    async fn failed_or_unconfirmed_creation_is_never_replayed() {
        for (response, reason) in [
            (
                json_response(409, json!({"message":"duplicate network"})),
                "duplicate network",
            ),
            (
                json_response(201, json!({"Id":"short", "Warning":""})),
                "full object ID",
            ),
            (
                json_response(201, json!({"Id":ID.to_ascii_uppercase(), "Warning":""})),
                "invalid Docker bridge ID",
            ),
            (
                json_response(201, json!({"Id":ID, "Warning":false})),
                "invalid Docker network warning",
            ),
            (String::new(), "outcome unknown"),
        ] {
            let (pipe, sent) = exchange("POST", "/networks/create", response);
            let client = fixture(vec![pipe]);
            let err = client
                .execute(&args(&["network", "create", "app"]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err:#}");
            assert_eq!(sent.await.unwrap()["Name"], "app");
        }
    }

    #[tokio::test]
    async fn attachment_preserves_the_requested_identity_and_is_silent() {
        let (connect, attached) = exchange("POST", "/networks/backend/connect", EMPTY);
        let (disconnect, detached) = exchange("POST", format!("/networks/{ID}/disconnect"), EMPTY);
        let client = fixture(vec![connect, disconnect]);
        for words in [
            ["network", "connect", "backend", "app.1"],
            ["network", "disconnect", ID, "app.1"],
        ] {
            let out = client.execute(&args(&words)).await.unwrap().unwrap();
            assert_eq!(out.code, 0);
            assert!(out.stdout.is_empty() && out.stderr.is_empty());
        }
        assert_eq!(
            attached.await.unwrap(),
            json!({
                "Container":"app.1", "EndpointConfig":{"IPAMConfig":{}, "Aliases":[], "DriverOpts":{}},
            }),
        );
        assert_eq!(
            detached.await.unwrap(),
            json!({"Container":"app.1", "Force":false}),
        );
    }

    #[tokio::test]
    async fn attachment_requires_a_complete_empty_success() {
        for (response, reason) in [
            (REMOVED.to_owned(), "Docker API 204"),
            (
                json_response(200, json!({})),
                "could not read Docker response",
            ),
            (json_response(500, json!({"message":"failed"})), "failed"),
        ] {
            let (pipe, sent) = exchange("POST", "/networks/one/connect", response);
            let client = fixture(vec![pipe]);
            let err = client
                .execute(&args(&["network", "connect", "one", "app"]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err:#}");
            assert_eq!(sent.await.unwrap()["Container"], "app");
        }
    }

    #[tokio::test]
    async fn removal_uses_the_inspected_bridge_id_and_prints_the_original_term() {
        for term in ["app", &ID[..12], ID] {
            let info =
                json!({"Id":ID,"Name":"app","Driver":"bridge","Scope":"local","Ingress":false});
            let (inspect, inspected) =
                exchange("GET", format!("/networks/{term}"), json_response(200, info));
            let (delete, deleted) = exchange("DELETE", format!("/networks/{ID}"), REMOVED);
            let client = fixture(vec![inspect, delete]);
            let out = client
                .execute(&args(&["network", "rm", term]))
                .await
                .unwrap()
                .unwrap();
            assert!(inspected.await.unwrap().is_null() && deleted.await.unwrap().is_null());
            assert_eq!(out.stdout, format!("{term}\n").as_bytes());
            assert!(out.stderr.is_empty());
        }
    }

    #[tokio::test]
    async fn failed_or_unconfirmed_removal_cannot_fall_back_after_delete() {
        for (response, reason) in [
            (
                json_response(403, json!({"message":"active endpoints"})),
                "active endpoints",
            ),
            (String::new(), "outcome unknown"),
        ] {
            let info =
                json!({"Id":ID,"Name":"app","Driver":"bridge","Scope":"local","Ingress":false});
            let (inspect, inspected) = exchange("GET", "/networks/app", json_response(200, info));
            let (delete, deleted) = exchange("DELETE", format!("/networks/{ID}"), response);
            let err = fixture(vec![inspect, delete])
                .execute(&args(&["network", "rm", "app"]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err:#}");
            assert!(inspected.await.unwrap().is_null() && deleted.await.unwrap().is_null());
        }
    }

    #[tokio::test]
    async fn ingress_and_non_bridge_removals_belong_to_the_official_client() {
        for info in [
            json!({"Ingress":true,"Driver":"overlay","Scope":"swarm"}),
            json!({"Ingress":false,"Driver":"macvlan","Scope":"local"}),
            json!({"Ingress":false,"Driver":"bridge","Scope":"global"}),
        ] {
            let (pipe, inspected) = exchange("GET", "/networks/app", json_response(200, info));
            let client = fixture(vec![pipe]);
            assert!(
                client
                    .execute(&args(&["network", "rm", "app"]))
                    .await
                    .unwrap()
                    .is_none(),
            );
            assert!(inspected.await.unwrap().is_null());
        }
    }

    #[tokio::test]
    async fn absent_ambiguous_or_mismatched_networks_prevent_deletion() {
        for (response, reason) in [
            (
                json_response(404, json!({"message":"missing"})),
                "not found",
            ),
            (
                json_response(400, json!({"message":"ambiguous"})),
                "ambiguous",
            ),
            (
                json_response(
                    200,
                    json!({"Id":ID,"Name":"app","Driver":"bridge","Scope":"local"}),
                ),
                "missing network ingress flag",
            ),
            (
                json_response(
                    200,
                    json!({"Id":"bad","Name":"app","Driver":"bridge","Scope":"local","Ingress":false}),
                ),
                "full object ID",
            ),
            (
                json_response(
                    200,
                    json!({"Id":ID,"Name":"other","Driver":"bridge","Scope":"local","Ingress":false}),
                ),
                "different network",
            ),
        ] {
            let (pipe, inspected) = exchange("GET", "/networks/app", response);
            let client = fixture(vec![pipe]);
            let err = client
                .execute(&args(&["network", "rm", "app"]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err:#}");
            assert!(inspected.await.unwrap().is_null());
        }
    }
}

#![allow(clippy::unwrap_used)]

use serde_json::Value;
use wisp_engine::{ApiRoute, BodyRewrite, PathRewriter, RewriteError, rewrite_body};
use wisp_platform::PathError;
use wisp_platform::wsl::WslHostPaths;

const CAPTURES: &str = include_str!("../../../docs/research/path-translation-captures.json");
const PROJ: &str = "/mnt/g/dev/workspaces/arellak/Wisp/.cache/research-paths/proj";

struct Captured {
    route: ApiRoute,
    original: Value,
    result: Result<Value, RewriteError>,
}

fn captures() -> Value {
    serde_json::from_str(CAPTURES).unwrap()
}

fn rewriter() -> PathRewriter<WslHostPaths> {
    PathRewriter::new(WslHostPaths::default())
}

fn replay(case: &Value) -> Vec<Captured> {
    let rewriter = rewriter();
    let mut out = Vec::new();
    for request in case["requests"].as_array().unwrap() {
        let (Some(method), Some(url), Some(body)) = (
            request["method"].as_str(),
            request["url"].as_str(),
            request["bodyRaw"].as_str(),
        ) else {
            continue;
        };
        let Some(route) = ApiRoute::parse(method, url) else {
            continue;
        };
        let original: Value = serde_json::from_str(body).unwrap();
        let result = rewrite_body(&rewriter, route, body.as_bytes()).map(|rewrite| match rewrite {
            BodyRewrite::Unchanged => original.clone(),
            BodyRewrite::Replaced(bytes) => serde_json::from_slice(&bytes).unwrap(),
        });
        out.push(Captured {
            route,
            original,
            result,
        });
    }
    out
}

fn case(id: &str) -> Value {
    captures()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("capture {id} is missing"))
        .clone()
}

fn only(id: &str, route: ApiRoute) -> Captured {
    let mut matching: Vec<Captured> = replay(&case(id))
        .into_iter()
        .filter(|c| c.route == route)
        .collect();
    assert_eq!(matching.len(), 1, "{id}: expected one {route:?} request");
    matching.remove(0)
}

fn proj(suffix: &str) -> String {
    format!("{PROJ}{suffix}")
}

fn assert_binds(id: &str, body: &Value, expected: &[String]) {
    let binds: Vec<&str> = body["HostConfig"]["Binds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b.as_str().unwrap())
        .collect();
    assert_eq!(binds, expected, "{id}");
}

fn mount_sources(body: &Value) -> Vec<&str> {
    body["HostConfig"]["Mounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["Source"].as_str().unwrap())
        .collect()
}

fn assert_only_paths_changed(id: &str, captured: &Captured, rewritten: &Value) {
    let mut original = captured.original.clone();
    let mut rewritten = rewritten.clone();
    for body in [&mut original, &mut rewritten] {
        if let Some(host_config) = body.get_mut("HostConfig").and_then(Value::as_object_mut) {
            host_config.remove("Binds");
            host_config.remove("Mounts");
        }
    }
    assert_eq!(original, rewritten, "{id}: fields other than paths changed");
}

fn ok(id: &str, captured: &Captured) -> Value {
    match &captured.result {
        Ok(value) => value.clone(),
        Err(err) => panic!("{id}: unexpected rewrite error: {err}"),
    }
}

fn without_bind(captured: &Captured, spec: &str) -> Value {
    let mut body = captured.original.clone();
    body["HostConfig"]["Binds"]
        .as_array_mut()
        .unwrap()
        .retain(|b| b != spec);
    let mut rewritten = body.clone();
    wisp_engine::rewrite::rewrite_container_create(&WslHostPaths::default(), &mut rewritten)
        .unwrap();
    rewritten
}

#[test]
fn ps_v_multiple() {
    let captured = only("ps.v.multiple", ApiRoute::ContainerCreate);
    let body = ok("ps.v.multiple", &captured);
    assert_binds(
        "ps.v.multiple",
        &body,
        &[
            proj(":/b"),
            "vol:/c".to_owned(),
            "/var/run/docker.sock:/var/run/docker.sock".to_owned(),
            "/mnt/c/a:/a".to_owned(),
        ],
    );
    assert_only_paths_changed("ps.v.multiple", &captured, &body);
}

#[test]
fn compose_short_syntax() {
    for (id, unc) in [
        ("ps.compose.short", r"\\wsl.localhost\Ubuntu\home\x:/unc:rw"),
        (
            "ps.compose.short-convert-windows-paths",
            r"\\wsl.localhost\Ubuntu\home\x:/unc:rw",
        ),
    ] {
        let captured = only(id, ApiRoute::ContainerCreate);
        match &captured.result {
            Err(RewriteError::Bind {
                spec,
                reason: PathError::CrossDistro { distro, path, .. },
            }) => {
                assert_eq!(spec, unc, "{id}");
                assert_eq!(distro, "Ubuntu", "{id}");
                assert_eq!(path, "/home/x", "{id}");
            }
            other => panic!("{id}: expected a CrossDistro error, got {other:?}"),
        }

        let body = without_bind(&captured, unc);
        let mut binds: Vec<String> = body["HostConfig"]["Binds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b.as_str().unwrap().to_owned())
            .collect();
        binds.sort();
        let mut expected = vec![
            "/mnt/c/abs/win:/abs-back:rw".to_owned(),
            "/mnt/c/abs/fwd:/abs-fwd:rw".to_owned(),
            proj("/src:/app:rw"),
            proj(":/code:ro"),
            proj("/src:/selinux:rw,z"),
            proj("/data:/rel-parent:rw"),
            "/var/run/docker.sock:/var/run/docker.sock:rw".to_owned(),
            "/mnt/c/Users/alice/cfg:/home-cfg:rw".to_owned(),
        ];
        expected.sort();
        assert_eq!(binds, expected, "{id}");
        assert_eq!(
            mount_sources(&body),
            ["shortsyntax_src-not-relative", "shortsyntax_named"],
            "{id}",
        );
        assert_only_paths_changed(id, &captured, &body);
    }
}

#[test]
fn compose_long_syntax() {
    let id = "ps.compose.long";
    let captured = only(id, ApiRoute::ContainerCreate);
    let body = ok(id, &captured);
    assert_binds(id, &body, &[proj("/src:/create-host-path:rw")]);
    assert_eq!(
        mount_sources(&body),
        [
            proj("/src").as_str(),
            PROJ,
            proj("/src").as_str(),
            "/mnt/c/abs/win",
            "/var/run/docker.sock",
            "longsyntax_named",
        ],
    );
    let mounts = &body["HostConfig"]["Mounts"];
    assert_eq!(mounts[1]["ReadOnly"], true);
    assert_eq!(mounts[2]["BindOptions"]["Propagation"], "rshared");
    assert_eq!(mounts[5]["VolumeOptions"]["NoCopy"], true);
    assert_only_paths_changed(id, &captured, &body);
}

#[test]
fn compose_secrets_and_configs() {
    let id = "ps.compose.secrets";
    let captured = only(id, ApiRoute::ContainerCreate);
    let body = ok(id, &captured);
    assert_eq!(
        mount_sources(&body),
        [proj("/config.txt"), proj("/secret.txt")],
    );
    assert_eq!(body["HostConfig"]["Binds"], Value::Null);
    assert_only_paths_changed(id, &captured, &body);
}

#[test]
fn compose_volume_driver_opts() {
    let id = "ps.compose.volopts";
    let replayed = replay(&case(id));
    let devices: Vec<(Value, Value)> = replayed
        .iter()
        .filter(|c| c.route == ApiRoute::VolumeCreate)
        .map(|c| {
            (
                c.original["DriverOpts"]["device"].clone(),
                ok(id, c)["DriverOpts"]["device"].clone(),
            )
        })
        .collect();
    let expected = [
        ("/data", "/data"),
        ("//fileserver/share", "//fileserver/share"),
        (
            r"G:\dev\workspaces\arellak\Wisp\.cache\research-paths\proj\data",
            &*proj("/data"),
        ),
        (r"C:\abs\data", "/mnt/c/abs/data"),
    ];
    assert_eq!(devices.len(), expected.len());
    for ((before, after), (want_before, want_after)) in devices.iter().zip(expected) {
        assert_eq!(before, want_before);
        assert_eq!(after, want_after, "{want_before}");
    }
    let container = replayed
        .iter()
        .find(|c| c.route == ApiRoute::ContainerCreate)
        .unwrap();
    assert_eq!(ok(id, container), container.original);
}

#[test]
fn mount_volume_opt_device() {
    let id = "ps.mount.volume-opt-device";
    let captured = only(id, ApiRoute::ContainerCreate);
    let body = ok(id, &captured);
    let options = &body["HostConfig"]["Mounts"][0]["VolumeOptions"]["DriverConfig"]["Options"];
    assert_eq!(options["device"], "/mnt/c/data");
    assert_eq!(options["o"], "bind");
    assert_eq!(body["HostConfig"]["Mounts"][0]["Source"], "vol1");
    assert_only_paths_changed(id, &captured, &body);
}

#[test]
fn git_bash_pwd_is_rejected_with_400() {
    let captured = only("bash.v.pwd", ApiRoute::ContainerCreate);
    let Err(err) = &captured.result else {
        panic!("bash.v.pwd: expected an error");
    };
    assert_eq!(err.status(), 400);
    assert!(matches!(
        err.reason().unwrap(),
        PathError::MsysMangled { .. },
    ));
    assert!(
        err.docker_error()
            .message
            .contains("rewritten by Git Bash/MSYS path conversion"),
    );
}

#[test]
fn compose_run_relative_volumes_are_rejected_with_400() {
    let captured = only("ps.compose.run-v", ApiRoute::ContainerCreate);
    let Err(err) = &captured.result else {
        panic!("ps.compose.run-v: expected an error");
    };
    assert_eq!(err.status(), 400);
    assert!(
        matches!(err, RewriteError::Bind { spec, reason: PathError::Relative { src } } if spec == ".:/extra:rw" && src == "."),
    );
}

#[test]
fn every_capture_replays_and_is_idempotent() {
    let rewriter = rewriter();
    let mut rewritten = 0;
    for case in captures()["cases"].as_array().unwrap() {
        for captured in replay(case) {
            let Ok(body) = captured.result else {
                continue;
            };
            let bytes = body.to_string();
            assert_eq!(
                rewrite_body(&rewriter, captured.route, bytes.as_bytes()),
                Ok(BodyRewrite::Unchanged),
                "{}",
                case["id"],
            );
            if body != captured.original {
                rewritten += 1;
            }
        }
    }
    assert!(rewritten > 50, "only {rewritten} bodies were rewritten");
}

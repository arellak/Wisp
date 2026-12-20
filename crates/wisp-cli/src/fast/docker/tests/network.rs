use super::super::{Grouped, command::Pipe};
use super::{Command, ID, args, exchange, fixture, json, json_response};

#[tokio::test]
async fn verbose_inspection_is_scoped_to_the_network_subcommand() {
    for words in [
        ["network", "inspect", "-v", "app_net", "-f", "{{.Name}}"],
        [
            "network",
            "inspect",
            "app_net",
            "--verbose",
            "--format",
            "{{.Name}}",
        ],
    ] {
        let (pipe, inspected) = exchange(
            "GET",
            "/networks/app_net?verbose=true",
            json_response(200, json!({"Name":"app_net"})),
        );
        let result = fixture(vec![pipe])
            .execute(&args(&words))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.stdout, b"app_net\n");
        assert!(inspected.await.unwrap().is_null());
    }
}

#[tokio::test]
async fn lookup_returns_only_the_requested_live_tcp_binding() {
    for words in [
        &["port", "www", "8080/tcp"][..],
        &["container", "port", "www", "8080"],
    ] {
        let (pipe, inspected) = exchange(
            "GET",
            "/containers/www/json",
            json_response(
                200,
                json!({
                    "HostConfig": {"PortBindings": {"8080/tcp": [{"HostIp":"0.0.0.0", "HostPort":"1234"}]}},
                    "NetworkSettings": {"Ports": {
                        "8080/udp": [{"HostIp":"127.0.0.1", "HostPort":"80"}],
                        "8080/tcp": [{"HostIp":"127.0.0.1", "HostPort":"19032"}],
                    }},
                }),
            ),
        );
        let result = fixture(vec![pipe])
            .execute(&args(words))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.stdout, b"127.0.0.1:19032\n");
        assert!(result.stderr.is_empty());
        assert!(inspected.await.unwrap().is_null());
    }
}

#[tokio::test]
async fn unpublished_ambiguous_or_malformed_port_data_stays_with_docker() {
    for bindings in [
        json!(null),
        json!([]),
        json!([{"HostIp":"::1", "HostPort":"8080"}]),
        json!([{"HostIp":"bad\nhost", "HostPort":"8080"}]),
        json!([{"HostIp":"127.0.0.1", "HostPort":"0"}]),
        json!([{"HostIp":"127.0.0.1", "HostPort":80}]),
        json!([
            {"HostIp":"127.0.0.1", "HostPort":"19032"},
            {"HostIp":"127.0.0.1", "HostPort":"19033"},
        ]),
    ] {
        let (pipe, inspected) = exchange(
            "GET",
            "/containers/www/json",
            json_response(
                200,
                json!({"NetworkSettings":{"Ports":{"8080/tcp":bindings}}}),
            ),
        );
        let result = fixture(vec![pipe])
            .execute(&args(&["port", "www", "8080"]))
            .await
            .unwrap();
        assert!(result.is_none());
        assert!(inspected.await.unwrap().is_null());
    }
}

#[tokio::test]
async fn unsupported_port_and_verbose_forms_fall_back_before_any_request() {
    let client = fixture(vec![]);
    for words in [
        &["inspect", "--type=network", "-v", "app_net"][..],
        &["container", "inspect", "-v", "app"],
        &["network", "inspect", "-v", "--verbose", "app_net"],
        &["network", "inspect", "-v", "app_net?scope=local"],
        &["network", "inspect", "-v", "app_net", "second"],
        &["port", "www"],
        &["port", "www?size=1", "80"],
        &["port", "www", "80", "443"],
        &["network", "port", "www", "80"],
        &["port", "www", "80/udp"],
        &["port", "www", "80/tcp/tcp"],
        &["port", "www", "0"],
        &["port", "www", "+80"],
        &["port", "www", "080"],
        &["port", "www", "65536"],
    ] {
        assert!(
            client.execute(&args(words)).await.unwrap().is_none(),
            "{words:?}",
        );
    }
}

#[tokio::test]
async fn one_simple_network_uses_only_network_mode_and_keeps_its_identity() {
    let long = format!("{}-api.internal", "project_".repeat(36));
    let shared = format!("container:{ID}");
    for mode in ["Demo_default", &long, ID, "container:api-1", &shared] {
        let (pipe, created) = exchange(
            "POST",
            "/containers/create",
            json_response(201, json!({"Id":ID})),
        );
        let result = fixture(vec![pipe])
            .execute(&args(&[
                "create",
                "--pull=never",
                "--network",
                mode,
                "demo",
                "echo",
                "--network=host",
            ]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.stdout, format!("{ID}\n").as_bytes());
        assert_eq!(
            created.await.unwrap(),
            json!({
                "Image": "demo",
                "HostConfig": {"NetworkMode": mode},
                "AttachStdout": true,
                "AttachStderr": true,
                "Cmd": ["echo", "--network=host"],
            }),
        );
    }
}

#[test]
fn aliases_are_scoped_to_the_one_requested_user_network() {
    let Some(Command::Create(run)) = Command::parse(&args(&[
        "run",
        "--rm",
        "--network-alias=writer",
        "--network",
        "demo_net",
        "--network-alias",
        "app",
        "demo",
        "true",
    ])) else {
        panic!("expected scoped aliases");
    };
    assert_eq!(run.body["HostConfig"]["NetworkMode"], "demo_net");
    assert_eq!(
        run.body["NetworkingConfig"],
        json!({"EndpointsConfig":{"demo_net":{"Aliases":["writer","app"]}}}),
    );
}

#[test]
fn selected_network_preserves_run_and_group_restrictions() {
    for flag in ["--net=demo_net", "--network=container:svc"] {
        let mode = flag.split_once('=').unwrap().1;
        let words = args(&["run", "--rm", flag, "demo", "true"]);
        let Some(Command::Create(run)) = Command::parse(&words) else {
            panic!("expected a supported run for {flag}");
        };
        assert!(run.run && !run.detached && run.pull_if_missing);
        assert_eq!(
            run.body["HostConfig"],
            json!({"NetworkMode": mode, "AutoRemove": true}),
        );
        assert!(Grouped::parse(&words).is_some());
        assert!(Command::parse(&args(&["run", flag, "demo"])).is_none());
        assert!(Grouped::parse(&args(&["run", "-d", flag, "demo"])).is_none());
        assert!(Grouped::parse(&args(&["run", "--rm", "--name=x", flag, "demo"])).is_none());
        let pull = args(&["run", "--rm", "-i", "--pull=missing", flag, "demo"]);
        assert!(Pipe::parse(&pull).is_none());
    }
}

#[tokio::test]
async fn explicit_shared_network_keeps_stdin_and_propagates_create_errors() {
    let (pipe, created) = exchange(
        "POST",
        "/containers/create",
        json_response(403, json!({"message":"denied by policy"})),
    );
    let error = fixture(vec![pipe])
        .pipe(
            &args(&["run", "--rm", "-i", "--net", "container:svc", "demo", "cat"]),
            b"input",
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("denied by policy"));
    assert_eq!(
        created.await.unwrap(),
        json!({
            "Image": "demo",
            "HostConfig": {"AutoRemove": true, "NetworkMode": "container:svc"},
            "AttachStdout": true,
            "AttachStderr": true,
            "AttachStdin": true,
            "OpenStdin": true,
            "StdinOnce": true,
            "Cmd": ["cat"],
        }),
    );
}

#[tokio::test]
async fn a_network_start_error_cannot_fall_back_after_create() {
    let (pipe, created) = exchange(
        "POST",
        "/containers/create",
        json_response(201, json!({"Id":ID})),
    );
    let (start, started) = exchange(
        "POST",
        format!("/containers/{ID}/start"),
        json_response(404, json!({"message":"network missing not found"})),
    );
    let error = fixture(vec![pipe, start])
        .execute(&args(&[
            "run",
            "-d",
            "--pull=never",
            "--net=missing",
            "demo",
        ]))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("network missing not found"));
    let body = created.await.unwrap();
    assert_eq!(body["HostConfig"], json!({"NetworkMode": "missing"}));
    assert_eq!(body["AttachStdout"], false);
    started.await.unwrap();
}

#[tokio::test]
async fn unsupported_networks_never_open_a_pipe_or_submit_a_partial_command() {
    let client = fixture(vec![]);
    for flags in [
        &["--network=host"][..],
        &["--net", "HOST"],
        &["--network=default"],
        &["--network=container"],
        &["--net=container:"],
        &["--net=container:/api"],
        &["--net=container:api:extra"],
        &["--net=container:api,alias=db"],
        &["--network", "name=demo,alias=api"],
        &["--network", "demo", "--network", "demo"],
        &["--network=none", "--net", "demo"],
        &["--network", "bridge", "--network-alias=reader"],
        &["--network-alias=reader"],
        &["--network", "container:api", "--network-alias=reader"],
        &["--network", "demo", "--network-alias=bad?alias"],
        &["--network", "none", "--network-alias=reader"],
        &["--net", "demo", "--ip=10.1.0.2"],
        &["--net=", "--network=demo"],
        &["--net", "-d"],
        &["--network", ""],
        &["--network", ".invalid"],
        &["--network", "space name"],
        &["--network", "démø"],
        &["--network", "demo\0name"],
        &["--network", "demo\nhost"],
        &["--network", "demo?x=1"],
    ] {
        let args_with = |prefix: &[&str]| args(&[prefix, flags, &["demo", "true"]].concat());
        let run = args_with(&["run", "--rm"]);
        assert!(client.execute(&run).await.unwrap().is_none(), "{flags:?}");
        assert!(Grouped::parse(&run).is_none(), "{flags:?}");
        assert!(
            Pipe::parse(&args_with(&["run", "--rm", "-i"])).is_none(),
            "{flags:?}",
        );
    }
}

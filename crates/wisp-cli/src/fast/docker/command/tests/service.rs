use serde_json::json;

use super::super::super::{
    Grouped,
    tests::{ID, exchange, fixture, json_response},
};
use super::{Command, Pipe, words};

#[tokio::test]
async fn detached_service_keeps_the_requested_network_and_loopback_bindings() {
    let (create, created) = exchange(
        "POST",
        "/containers/create?name=www",
        json_response(201, json!({"Id": ID})),
    );
    let (start, started) = exchange(
        "POST",
        format!("/containers/{ID}/start"),
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
    );
    let output = fixture(vec![create, start])
        .execute(&words(&[
            "run",
            "-d",
            "--pull=never",
            "--name",
            "www",
            "--init",
            "-p",
            "127.0.0.1:18080:80",
            "--publish=127.0.0.1:18443:443/tcp",
            "--network=web",
            "--network-alias",
            "app",
            "--hostname",
            "web-1",
            "--label=org.example.role=service",
            "-l",
            "empty=",
            "--memory",
            "192m",
            "-e",
            "GREETING=hello π = world",
            "--env=EMPTY=",
            "-w",
            "/srv/site",
            "alpine",
            "echo",
            "--publish",
            "80:80",
            "--env=NAME",
        ]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.stdout, format!("{ID}\n").as_bytes());
    assert!(started.await.unwrap().is_null());
    assert_eq!(
        created.await.unwrap(),
        json!({
            "Image": "alpine",
            "AttachStdout": false,
            "AttachStderr": false,
            "Hostname": "web-1",
            "WorkingDir": "/srv/site",
            "Env": ["GREETING=hello π = world", "EMPTY="],
            "Labels": {"org.example.role": "service", "empty": ""},
            "ExposedPorts": {"80/tcp": {}, "443/tcp": {}},
            "NetworkingConfig": {"EndpointsConfig": {"web": {"Aliases": ["app"]}}},
            "HostConfig": {
                "Init": true,
                "NetworkMode": "web",
                "Memory": 201326592,
                "PortBindings": {
                    "80/tcp": [{"HostIp": "127.0.0.1", "HostPort": "18080"}],
                    "443/tcp": [{"HostIp": "127.0.0.1", "HostPort": "18443"}],
                },
            },
            "Cmd": ["echo", "--publish", "80:80", "--env=NAME"],
        }),
    );
}

#[test]
fn create_and_foreground_runs_preserve_literals_and_leave_other_defaults_to_docker() {
    let Some(Command::Create(create)) = Command::parse(&words(&[
        "container",
        "create",
        "-e=_A1=  quoted \"x\"  ",
        "--workdir=/",
        "-m=6m",
        "-h",
        "worker",
        "--label",
        "build=one=two",
        "alpine",
    ])) else {
        panic!("expected direct create");
    };
    assert!(!create.run && create.pull_if_missing);
    assert_eq!(
        create.body,
        json!({
            "Image": "alpine", "Hostname": "worker", "WorkingDir": "/",
            "Env": ["_A1=  quoted \"x\"  "], "Labels": {"build":"one=two"},
            "AttachStdout": true, "AttachStderr": true, "HostConfig": {"Memory": 6291456},
        }),
    );
    let Some(Command::Create(run)) = Command::parse(&words(&[
        "run",
        "--rm",
        "--publish",
        "127.0.0.1:65535:1/tcp",
        "alpine",
        "true",
    ])) else {
        panic!("expected direct run");
    };
    assert!(run.run && !run.detached && run.pull_if_missing);
    assert_eq!(
        run.body["HostConfig"],
        json!({
            "AutoRemove": true,
            "PortBindings": {"1/tcp": [{"HostIp": "127.0.0.1", "HostPort": "65535"}]},
        }),
    );
}

#[tokio::test]
async fn unsupported_service_options_fall_back_before_image_lookup_or_create() {
    let client = fixture(vec![]);
    let publish = "--publish=127.0.0.1:18080:80";
    for flags in [
        &["--env", "INHERIT"][..],
        &["--env-file", "project.env"],
        &["-e", "=missing"],
        &["-e", "1A=b"],
        &["-e", "A B=c"],
        &["-e", "A=b\nc"],
        &["-e", "A=b", "--env=A=c"],
        &["--label", "missing"],
        &["--label", "=bad"],
        &["--label", "bad key=x"],
        &["-l", "k=v", "--label=k=other"],
        &["-w", "relative"],
        &["-w", "/dir/../x"],
        &["--workdir=/a//b"],
        &["--workdir=/tmp", "-w", "/tmp"],
        &["-h", "-invalid"],
        &["--hostname=name-"],
        &["--hostname=two.parts"],
        &["-h", "x", "--hostname=y"],
        &["--hostname=x", "--network=container:svc"],
        &["--net=container:svc", publish],
        &[publish, "--network", "none"],
        &[publish, "--net=host"],
        &[publish, "-p", "127.0.0.1:18080:81"],
        &[publish, "--publish=127.0.0.1:18081:80/tcp"],
        &[publish, "--unknown"],
        &["--publish-all"],
        &["-p", "80"],
        &["-p", "8080:80"],
        &["-p", "0.0.0.0:8080:80"],
        &["-p", "127.0.0.2:8080:80"],
        &["-p", "[::1]:8080:80"],
        &["-p", "127.0.0.1::80"],
        &["-p", "127.0.0.1:80:0"],
        &["-p", "127.0.0.1:0:80"],
        &["-p", "127.0.0.1:65536:80"],
        &["-p", "127.0.0.1:80:65536"],
        &["-p", "127.0.0.1:+80:80"],
        &["-p", "127.0.0.1:80:080"],
        &["-p", "127.0.0.1:8080-8081:80"],
        &["-p", "127.0.0.1:80:80/udp"],
        &["-p", "127.0.0.1:80:80/tcp/tcp"],
        &["--memory=5m"],
        &["-m", "192.5m"],
        &["-m", "192"],
        &["-m", "18446744073709551616m"],
        &["-m", "192m", "--memory=64m"],
    ] {
        for prefix in [&["create"][..], &["run", "-d"], &["run", "--rm"]] {
            let args = words(&[prefix, flags, &["alpine", "true"]].concat());
            assert!(client.execute(&args).await.unwrap().is_none(), "{args:?}");
        }
    }
}

#[test]
fn service_flags_do_not_expand_stream_or_parallel_commands() {
    for flag in [
        "--env=KEY=value",
        "--label=key=value",
        "--hostname=worker",
        "--workdir=/tmp",
        "--publish=127.0.0.1:8080:80",
        "--memory=192m",
    ] {
        let run = words(&["run", "--rm", flag, "alpine", "true"]);
        assert!(Grouped::parse(&run).is_none());
        assert!(Pipe::transfer(&run, false).is_none());
        let pipe = words(&["run", "-i", "--rm", flag, "alpine", "cat"]);
        assert!(Pipe::parse(&pipe).is_none());
    }
}

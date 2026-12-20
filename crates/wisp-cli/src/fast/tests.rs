use super::*;

#[test]
fn docker_selection_keeps_flat_and_source_layouts_separate() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let resources = root.join("resources");
    let installed = resources.join("wisp.exe");
    let source = root.join("wisp.exe");
    let nested = resources.join("bin/docker.exe");
    let sibling = resources.join("docker.exe");
    std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
    std::fs::write(&nested, []).unwrap();
    std::fs::write(root.join("docker.exe"), []).unwrap();
    assert_eq!(select_docker(&resources, &installed, root), None);
    std::fs::write(&sibling, []).unwrap();
    assert_eq!(select_docker(&resources, &installed, root), Some(sibling));
    assert_eq!(select_docker(&resources, &source, root), Some(nested));
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).into()).collect()
}

#[tokio::test]
async fn profile_shutdown_waits_for_engine_stop_and_propagates_a_failure() {
    use tokio::sync::{mpsc, oneshot};
    use wisp_ipc::{Endpoint, ErrorPayload, EventBus, Handler, Instance, PeerInfo, Server};

    struct Recorder(mpsc::UnboundedSender<&'static str>, bool);
    impl Handler for Recorder {
        async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
            self.0.send(method.name()).unwrap();
            if self.1 && matches!(method, Method::StopEngine) {
                return Err(ErrorPayload::new(
                    wisp_core::ErrorCode::Internal,
                    "failed to stop",
                ));
            }
            Ok(Reply::Ok)
        }
    }

    for fail in [false, true] {
        let endpoint = Endpoint::named(&format!(
            "wisp-test-fast-stop-{}-{fail}",
            std::process::id(),
        ))
        .unwrap();
        let Instance::Primary(listener) = wisp_ipc::acquire(&endpoint, PeerInfo::new("test"))
            .await
            .unwrap()
        else {
            panic!("busy test endpoint")
        };
        let (done, shutdown) = oneshot::channel::<()>();
        let (tx, mut calls) = mpsc::unbounded_channel();
        let server = Server::new(listener, Recorder(tx, fail), EventBus::new());
        let service = tokio::spawn(async move {
            server
                .run(async {
                    let _ = shutdown.await;
                })
                .await;
        });
        let client = Client::connect(&endpoint, PeerInfo::new("fast-test"))
            .await
            .unwrap();
        assert_eq!(stop_profile(client).await.is_err(), fail);
        done.send(()).unwrap();
        service.await.unwrap();
        assert_eq!(calls.try_recv().unwrap(), "stop_engine");
        if !fail {
            assert_eq!(calls.try_recv().unwrap(), "shutdown");
        }
        assert!(calls.try_recv().is_err());
    }
}

#[test]
fn powershell_profile_settings_select_each_runtime_without_global_integration() {
    let module = include_str!("Wisp.Fast.psm1").replace('\r', "");
    let template = module
        .split_once("$initial = @\"\n")
        .unwrap()
        .1
        .split_once("\n\"@")
        .unwrap()
        .0;
    for runtime in ["wisp-crun", "wisp", "crun", "runc"] {
        for firewall in ["nftables", "iptables"] {
            let settings = template
                .replace("$Runtime", runtime)
                .replace("$FirewallBackend", firewall);
            let loaded =
                wisp_core::Config::parse(&settings, Path::new("fast/config.toml")).unwrap();
            assert!(loaded.unknown_keys.is_empty(), "{:?}", loaded.unknown_keys);
            let config = loaded.config;
            assert!(!config.general.start_at_login && !config.general.telemetry);
            assert!(!config.docker.manage_context && !config.docker.serve_default_pipe);
            assert!(!config.docker.forward_udp && !config.docker.inject_host_docker_internal);
            assert!(!config.ui.tray && !config.updates.check);
            let daemon = wisp_agent_proto::daemon::merge(&config.docker.daemon).unwrap();
            assert_eq!(daemon["default-runtime"], runtime);
            assert_eq!(daemon["firewall-backend"], firewall);
            assert_eq!(
                daemon["runtimes"]["wisp-crun"]["runtimeType"],
                "io.containerd.wisp-crun.v2",
            );
            assert_eq!(
                daemon["runtimes"]["wisp"]["runtimeType"],
                "io.containerd.wisp.v2",
            );
            assert_eq!(daemon["runtimes"]["crun"]["path"], "/usr/local/bin/crun");
        }
    }
}

#[test]
fn forwarded_commands_only_inherit_the_profile_docker_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = home.join("docker");
    let resources = home.join("resources");
    let command = |args: &[&str]| {
        docker_plan(
            Path::new("docker.exe"),
            home,
            &resources,
            "fixture-docker",
            &strings(args),
        )
    };
    assert!(command(&["login"]).is_err());
    std::fs::create_dir(&config).unwrap();
    let write = |path: PathBuf| {
        let json = serde_json::json!({"cliPluginsExtraDirs": [path]});
        std::fs::write(config.join("config.json"), json.to_string()).unwrap();
    };
    write(home.join("unrelated-plugins"));
    assert!(command(&["compose", "version"]).is_err());
    write(resources.join("cli-plugins"));
    assert!(command(&["--context", "other", "ps"]).is_err());
    let plan = command(&["compose", "version"]).unwrap();
    assert!(command(&["--version"]).is_ok());
    assert!(command(&["--version", "--host", "other"]).is_err());
    let serialized = serde_json::to_value(&plan).unwrap();
    assert_eq!(serialized["host"], "npipe:////./pipe/fixture-docker");
    assert!(serialized.get("args").is_none());
    let child = plan.command(&strings(&["compose", "version"]));
    let child = child.as_std();
    let env = child
        .get_envs()
        .collect::<std::collections::BTreeMap<_, _>>();
    for key in [
        "DOCKER_CONTEXT",
        "DOCKER_TLS_VERIFY",
        "DOCKER_CLI_PLUGIN_EXTRA_DIRS",
        "BUILDX_CONFIG",
        "BUILDX_BUILDER",
        "BUILDKIT_HOST",
    ] {
        assert_eq!(env.get(std::ffi::OsStr::new(key)), Some(&None));
    }
    let host = "npipe:////./pipe/fixture-docker";
    assert_eq!(
        env.get(std::ffi::OsStr::new("DOCKER_CONFIG")),
        Some(&Some(config.as_os_str())),
    );
    assert_eq!(
        env.get(std::ffi::OsStr::new("DOCKER_HOST")),
        Some(&Some(std::ffi::OsStr::new(host))),
    );
    assert_eq!(
        child.get_args().collect::<Vec<_>>(),
        ["--host", host, "compose", "version"],
    );
}

#[test]
fn compose_plugin_accepts_only_plain_shell_commands_and_keeps_guest_arguments() {
    for words in [
        &["compose", "up", "-d"][..],
        &[
            "compose",
            "-p",
            "abc_1",
            "-f",
            r"C:\my app\stack.yml",
            "up",
            "--detach",
            "--pull",
            "never",
            "--wait",
        ],
        &[
            "compose",
            "-f",
            "./my stack.yml",
            "-p",
            "abc",
            "down",
            "--volumes",
            "--timeout",
            "3",
        ],
        &["compose", "down"],
        &[
            "compose",
            "exec",
            "-T",
            "web-1",
            "echo",
            "--host",
            "guest",
            "",
            "two words",
        ],
        &["compose", "ps"],
        &["compose", "ps", "-q"],
        &["compose", "config"],
    ] {
        assert!(compose::supported(&strings(words)), "{words:?}");
    }
    for words in [
        &["forward", "compose", "ps"][..],
        &["--host", "tcp://other", "compose", "ps"],
        &["compose", "--context", "other", "ps"],
        &["compose", "-p", "Bad Project", "ps"],
        &["compose", "-p", "a", "-p", "b", "down"],
        &["compose", "-f", "-", "config"],
        &["compose", "-f", "--host", "config"],
        &["compose", "-f", "oci://repo/project", "up", "-d"],
        &["compose", "-f", r"\\server\share\file", "ps"],
        &["compose", "-f", "base", "-f", "override", "config"],
        &["compose", "up"],
        &["compose", "up", "--detach", "--build"],
        &["compose", "up", "-d", "--pull", "always"],
        &["compose", "up", "-d", "--host=other"],
        &["compose", "down", "--timeout", "-1"],
        &["compose", "down", "--volumes", "--volumes"],
        &["compose", "exec", "app", "echo"],
        &["compose", "exec", "-T", "--host", "other", "echo"],
        &["compose", "exec", "-T", "app"],
        &["compose", "exec", "-T", "app", "echo", "bad\0arg"],
        &["compose", "config", "--help"],
        &["compose", "ps", "-q", "--all"],
        &["compose", "version"],
    ] {
        assert!(!compose::supported(&strings(words)), "{words:?}");
    }
}

#[test]
fn only_the_matching_private_shell_can_select_bundled_compose() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = home.join("docker");
    let resources = home.join("my resources");
    let plugins = resources.join("cli-plugins");
    let compose = plugins.join("docker-compose.exe");
    let docker = resources.join("bin").join("docker.exe");
    fs::create_dir_all(config.join("cli-plugins")).unwrap();
    fs::create_dir_all(&plugins).unwrap();
    fs::create_dir_all(resources.join("bin")).unwrap();
    // Alternate locations must never win the direct launch.
    fs::write(config.join("cli-plugins/docker-compose.exe"), []).unwrap();
    fs::write(home.join("docker.exe"), []).unwrap();
    let marker = |dir: &Path| {
        fs::write(
            home.join("fast-profile.json"),
            serde_json::json!({"resources":dir}).to_string(),
        )
        .unwrap();
    };
    let configuration = |dir: &Path| {
        fs::write(
            config.join("config.json"),
            serde_json::json!({"cliPluginsExtraDirs":[dir]}).to_string(),
        )
        .unwrap();
    };
    let argv = strings(&["compose", "-p", "project", "exec", "-T", "api", "cat"]);
    let plan = || docker_plan(&docker, home, &resources, "fixture-docker", &argv);
    let shell = || plan().unwrap().for_shell(home, &resources, &argv);
    marker(&resources);
    configuration(&plugins);
    fs::write(&compose, []).unwrap();
    assert!(shell().compose_plugin.is_none());
    fs::write(&docker, []).unwrap();
    assert!(plan().unwrap().compose_plugin.is_none());
    let forward = strings(&["forward", "compose", "ps"]);
    assert!(
        plan()
            .unwrap()
            .for_shell(home, &resources, &forward)
            .compose_plugin
            .is_none(),
    );
    let launch = shell();
    assert_eq!(launch.compose_plugin.as_ref(), Some(&compose));
    assert_eq!(launch.program, docker);
    assert_eq!(launch.host, "npipe:////./pipe/fixture-docker");
    assert_eq!(launch.config, config);
    let json = serde_json::to_value(&launch).unwrap();
    assert_eq!(json["compose_plugin"], serde_json::json!(compose));
    assert!(json.get("args").is_none());
    assert!(compose::plugin(home, &resources, &home.join("docker.exe"), &argv).is_none());
    let installed = resources.join("docker.exe");
    fs::write(&installed, []).unwrap();
    assert_eq!(
        compose::plugin(home, &resources, &installed, &argv).as_ref(),
        Some(&compose),
    );
    let misplaced = plugins.join("docker.exe");
    fs::write(&misplaced, []).unwrap();
    assert!(compose::plugin(home, &resources, &misplaced, &argv).is_none());
    marker(home);
    assert!(shell().compose_plugin.is_none());
    marker(&resources);
    configuration(&config.join("cli-plugins"));
    assert!(plan().is_err());
    configuration(&plugins);
    fs::remove_file(&compose).unwrap();
    assert!(shell().compose_plugin.is_none());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(config.join("cli-plugins/docker-compose.exe"), &compose)
            .unwrap();
        assert!(shell().compose_plugin.is_none());
    }
}

#[test]
fn prepared_mode_accepts_only_an_exact_digest_and_keeps_guest_arguments_literal() {
    let digest = format!("sha256:{}", "a".repeat(64));
    let args = strings(&["run", "--prepared", &digest, "--", "echo", "--prepared"]);
    assert_eq!(
        parse_task(&args).unwrap(),
        TaskRequest::RunPrepared {
            image: digest.clone(),
            argv: strings(&["echo", "--prepared"]),
        },
    );
    for bad in [
        &["run", "--prepared", "alpine", "echo"][..],
        &["run", "--prepared", &digest],
        &["run", "--prepared", &digest, "--"],
        &["run", "--prepared", &digest, ""],
    ] {
        assert!(parse_task(&strings(bad)).is_err());
    }
}

#[test]
fn peer_flags_stop_at_the_image_and_require_explicit_network_access() {
    use clap::Parser;

    use crate::cli::{Cli, Command};

    let digest = format!("sha256:{}", "a".repeat(64));
    for flags in [
        [
            "--prepared",
            "--peer",
            "65535",
            "--bridge",
            "--fresh-network",
        ],
        [
            "--bridge",
            "--fresh-network",
            "--prepared",
            "--peer",
            "65535",
        ],
        [
            "--peer",
            "65535",
            "--fresh-network",
            "--bridge",
            "--prepared",
        ],
    ] {
        let payload = [
            "echo",
            "--peer",
            "123",
            "--prepared",
            "--bridge",
            "--fresh-network",
            "",
        ];
        let args = [&["run"][..], &flags, &[digest.as_str(), "--"], &payload].concat();
        assert_eq!(
            parse_task(&strings(&args)).unwrap(),
            TaskRequest::RunPeer {
                image: digest.clone(),
                argv: strings(&payload),
                prepared: true,
                port: u16::MAX,
                bridge: true,
                fresh: true,
            },
        );
    }
    let cli = Cli::try_parse_from([
        "wisp", "fast", "task", "run", "--peer", "1", "alpine", "--", "id",
    ])
    .unwrap();
    let Command::Fast { args } = cli.command else {
        panic!("expected fast task");
    };
    assert_eq!(
        parse_task(&args[1..]).unwrap(),
        TaskRequest::RunPeer {
            image: "alpine".into(),
            argv: strings(&["id"]),
            prepared: false,
            port: 1,
            bridge: false,
            fresh: false,
        },
    );
    for args in [
        &["run", "alpine", "--", "echo", "--peer", "80"][..],
        &["run", "alpine", "echo", "--peer", "80"],
    ] {
        assert_eq!(
            parse_task(&strings(args)).unwrap(),
            TaskRequest::Run {
                image: "alpine".into(),
                argv: strings(&["echo", "--peer", "80"]),
            },
        );
    }
}

#[test]
fn malformed_peer_options_never_fall_back_to_an_offline_run() {
    for port in [
        "",
        "0",
        "65536",
        "-1",
        "+1",
        "1.5",
        "80/tcp",
        "localhost:80",
        " 80",
    ] {
        let args = strings(&["run", "--peer", port, "alpine", "--", "id"]);
        assert!(parse_task(&args).is_err(), "{port:?}");
    }
    for args in [
        &["run", "--peer"][..],
        &["run", "--peer", "80", "--", "id"],
        &["run", "--peer", "80", "alpine", "id"],
        &["run", "--peer", "80", "alpine", "--"],
        &["run", "--peer", "80", "alpine", "--bridge", "--", "id"],
        &["run", "--peer", "80", "--prepared", "alpine", "--", "id"],
        &["run", "--bridge", "alpine", "--", "id"],
        &["run", "--fresh-network", "alpine", "--", "id"],
        &["run", "--peer=80", "alpine", "--", "id"],
        &["run", "--network", "host", "alpine", "--", "id"],
        &["prepare", "--peer", "80", "alpine"],
        &["prune", "--peer", "80"],
    ] {
        assert!(parse_task(&strings(args)).is_err(), "{args:?}");
    }
    let digest = format!("sha256:{}", "a".repeat(64));
    for repeated in [
        &["--peer", "81"][..],
        &["--bridge"],
        &["--fresh-network"],
        &["--prepared"],
    ] {
        let mut args = strings(&[
            "run",
            "--peer",
            "80",
            "--bridge",
            "--fresh-network",
            "--prepared",
        ]);
        args.extend(strings(repeated));
        args.extend(strings(&[&digest, "--", "id"]));
        assert!(parse_task(&args).is_err(), "{repeated:?}");
    }
}

#[test]
fn task_parser_never_treats_payload_flags_as_host_flags() {
    assert_eq!(
        parse_task(&strings(&["prepare", "alpine"])).unwrap(),
        TaskRequest::Prepare {
            image: "alpine".into(),
            slots: 1,
        },
    );
    assert_eq!(
        parse_task(&strings(&["prepare", "--slots", "4", "alpine"])).unwrap(),
        TaskRequest::Prepare {
            image: "alpine".into(),
            slots: 4,
        },
    );
    let args = strings(&["run", "alpine", "--", "echo", "--host", "a b", ""]);
    assert_eq!(
        parse_task(&args).unwrap(),
        TaskRequest::Run {
            image: "alpine".into(),
            argv: strings(&["echo", "--host", "a b", ""]),
        },
    );
    for malformed in [
        &["prune", "everything"][..],
        &["run", "alpine"],
        &["run", "alpine", "--"],
        &["prepare", "one", "two"],
        &["prepare", "--slots", "0", "alpine"],
        &["prepare", "--slots", "5", "alpine"],
        &["prepare", "--slots", "many", "alpine"],
        &["--help"],
    ] {
        assert!(parse_task(&strings(malformed)).is_err());
    }
}

#[test]
fn bounded_framing_keeps_literal_lines_and_reports_protocol_errors() {
    let mut source = io::Cursor::new(b"[\"exec\",\"id\",\"a\\nb\"]\r\n[]\n");
    assert_eq!(
        read_request(&mut source).unwrap().unwrap(),
        strings(&["exec", "id", "a\nb"]),
    );
    assert!(read_request(&mut source).is_err());
    assert!(read_request(&mut source).unwrap().is_none());
    assert!(read_request(&mut io::Cursor::new(b"[\"ps\"]")).is_err());
    let mut giant = io::Cursor::new(vec![b'x'; MAX_REQUEST + 1]);
    assert!(read_request(&mut giant).is_err());
}

#[test]
fn binary_frames_consume_exactly_the_declared_bytes_before_the_next_request() {
    let payload = b"\0\xff\r\n[\"rm\",\"db\"]\n";
    for verb in ["pipe", "pipe-binary"] {
        let header = format!(
            "[\"{verb}\",\"{}\",\"exec\",\"-i\",\"app\",\"cat\"]\r\n",
            payload.len(),
        );
        let mut source = io::Cursor::new([header.as_bytes(), payload, b"[\"ps\"]\n"].concat());
        let Some(Frame::Pipe {
            args,
            input,
            binary_reply,
        }) = read_frame(&mut source).unwrap()
        else {
            panic!("expected a binary request");
        };
        assert_eq!(args, strings(&["exec", "-i", "app", "cat"]));
        assert_eq!(input, payload);
        assert_eq!(binary_reply, verb == "pipe-binary");
        let Some(Frame::Command(next)) = read_frame(&mut source).unwrap() else {
            panic!("missing next command");
        };
        assert_eq!(next, strings(&["ps"]));
        assert!(read_frame(&mut source).unwrap().is_none());
    }
}

#[test]
fn malformed_binary_frames_are_fatal_even_with_a_trailing_command() {
    for data in [
        "[\"pipe\"]\n[\"ps\"]\n",
        "[\"pipe\",\"8388609\"]\n[\"ps\"]\n",
        "[\"pipe\",\"-1\"]\n[\"ps\"]\n",
        "[\"pipe\",\"+1\"]\n[\"ps\"]\n",
        "[\"pipe\",\"10\",\"exec\",\"-i\",\"app\",\"cat\"]\nabc",
        "[\"pipe-binary\",\"8388609\"]\n[\"ps\"]\n",
        "[\"pipe-binary\",\"10\",\"exec\",\"-i\",\"app\",\"cat\"]\nabc",
    ] {
        assert!(read_frame(&mut io::Cursor::new(data)).is_err());
    }
}

#[test]
fn raw_pipe_replies_preserve_both_streams_and_frame_command_errors() {
    let mut bytes = Vec::new();
    let output = Output {
        code: 23,
        stdout: vec![0, 255, 13, 10],
        stderr: vec![1, 0],
    };
    write_pipe_reply(&mut bytes, Ok(output)).unwrap();
    assert_eq!(bytes, b"WFP1\x17\0\0\0\x04\0\0\0\x02\0\0\0\0\xff\r\n\x01\0",);
    bytes.clear();
    write_pipe_reply(&mut bytes, Err(anyhow::anyhow!("bad input"))).unwrap();
    let error = b"wisp fast: bad input\n";
    assert_eq!(&bytes[..12], b"WFP1\x7d\0\0\0\0\0\0\0");
    assert_eq!(&bytes[12..16], &(error.len() as u32).to_le_bytes());
    assert_eq!(&bytes[16..], error);
}

#[test]
fn raw_pipe_reply_checks_the_combined_budget_before_writing_a_header() {
    let output = Output {
        stdout: vec![0; docker::PIPE_LIMIT],
        stderr: vec![1],
        ..Output::default()
    };
    let mut bytes = Vec::new();
    assert!(write_pipe_reply(&mut bytes, Ok(output)).is_err());
    assert!(bytes.is_empty());
}

#[test]
fn binary_output_is_distinct_from_a_pre_dispatch_fallback() {
    let response = response(Ok(Some(Output {
        code: 127,
        stdout: vec![0, 255, 13],
        stderr: vec![1, 0],
    })));
    assert_eq!(response.code, 127);
    assert_eq!(response.stdout, "AP8N");
    assert_eq!(response.stderr, "AQA=");
    assert!(!response.fallback);
    assert!(super::response(Ok(None)).fallback);
    let ambiguous = super::response(Err(anyhow::anyhow!("unknown result")));
    assert!(!ambiguous.fallback);
    assert_ne!(ambiguous.code, 0);
}

#[test]
fn cannot_accidentally_route_to_the_installed_engine() {
    let name = "wisp-test-fast-0123456789abcdef0123456789abcdef";
    let pipe = format!("{name}-docker");
    let endpoint = format!("{name}-control");
    let control = Some(endpoint.as_str());
    assert!(!isolated("wisp", Some("test"), "fast", true));
    assert!(!isolated(name, None, &pipe, true));
    assert!(!isolated(name, control, "wisp_engine", true));
    assert!(!isolated(name, control, "docker_engine", true));
    assert!(!isolated(name, control, &pipe, false));
    assert!(!isolated(name, Some(&pipe), &pipe, true));
    assert!(!isolated("wisp-test-relay-1", control, &pipe, true));
    assert!(isolated(name, control, &pipe, true));
}

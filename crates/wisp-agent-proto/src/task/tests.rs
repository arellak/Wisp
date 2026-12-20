use super::*;

fn image() -> String {
    format!("sha256:{}", "a".repeat(64))
}

#[test]
fn accepts_argv_as_data_and_only_full_canonical_image_ids() {
    let run = |image| TaskRequest::Run {
        image,
        argv: vec!["/bin/echo".into(), "unexpanded $PATH".into(), "".into()],
    };
    assert!(run(image()).validate().is_ok());
    for id in ["alpine:latest", "sha256:ab", "../", &image().to_uppercase()] {
        assert!(run(id.to_string()).validate().is_err());
    }
    let mut invalid = image();
    invalid.replace_range(13..15, "/.");
    assert!(
        TaskRequest::Prepare {
            image: invalid,
            slots: 1
        }
        .validate()
        .is_err(),
    );
}

#[test]
fn preparation_defaults_to_one_and_cannot_exceed_the_execution_limit() {
    let request: TaskRequest = serde_json::from_value(serde_json::json!({
        "action": "prepare", "image": image()
    }))
    .unwrap();
    assert_eq!(
        request,
        TaskRequest::Prepare {
            image: image(),
            slots: 1,
        },
    );
    for slots in [0, 1, MAX_PARALLEL, MAX_PARALLEL + 1, u8::MAX] {
        let request = TaskRequest::Prepare {
            image: image(),
            slots,
        };
        assert_eq!(request.validate().is_ok(), (1..=4).contains(&slots));
    }
}

#[test]
fn prepared_runs_only_accept_canonical_image_ids_and_explicit_commands() {
    let prepared = |id: &str, cmd: &str| TaskRequest::RunPrepared {
        image: id.to_owned(),
        argv: vec![cmd.to_owned()],
    };
    let request = prepared(&image(), "/bin/true");
    assert!(request.validate().is_ok());
    assert!(prepared("busybox", "/bin/true").validate().is_err());
    assert!(prepared(&image(), "").validate().is_err());
    let encoded = serde_json::to_value(&request).unwrap();
    assert_eq!(encoded["action"], "run_prepared");
    assert_eq!(
        serde_json::from_value::<TaskRequest>(encoded).unwrap(),
        request,
    );
    assert_eq!(format!("{request:?}"), "RunPrepared");
}

#[test]
fn peer_access_is_a_separate_versioned_action_with_no_implicit_options() {
    let request = TaskRequest::RunPeer {
        image: image(),
        argv: vec!["/bin/true".into()],
        prepared: false,
        port: 8080,
        bridge: true,
        fresh: false,
    };
    assert_eq!(request.required_version(), PEER_VERSION);
    assert!(crate::PROTOCOL_VERSION.supports(request.required_version()));
    assert!(!VERSION.supports(request.required_version()));
    assert_eq!(TaskRequest::Prune {}.required_version(), VERSION);
    assert_eq!(format!("{request:?}"), "RunPeer");
    let encoded = serde_json::to_value(&request).unwrap();
    assert_eq!(encoded["action"], "run_peer");
    assert_eq!(
        serde_json::from_value::<TaskRequest>(encoded.clone()).unwrap(),
        request,
    );
    for key in ["image", "argv", "port", "prepared", "bridge", "fresh"] {
        let mut missing = encoded.clone();
        missing.as_object_mut().unwrap().remove(key);
        assert!(serde_json::from_value::<TaskRequest>(missing).is_err());
    }
    for port in [
        serde_json::json!(-1),
        serde_json::json!(65536),
        serde_json::json!("80"),
    ] {
        let mut invalid = encoded.clone();
        invalid["port"] = port;
        assert!(serde_json::from_value::<TaskRequest>(invalid).is_err());
    }
    for field in ["host", "address", "network", "privileged"] {
        let mut forged = encoded.clone();
        forged[field] = serde_json::json!(true);
        assert!(serde_json::from_value::<TaskRequest>(forged).is_err());
    }
    for action in ["run", "run_prepared"] {
        let mut forged = encoded.clone();
        forged["action"] = serde_json::json!(action);
        assert!(serde_json::from_value::<TaskRequest>(forged).is_err());
    }
}

#[test]
fn peer_tasks_keep_the_same_image_and_command_limits_and_require_a_port() {
    for prepared in [false, true] {
        let peer = |port, image, argv| TaskRequest::RunPeer {
            image,
            argv,
            prepared,
            port,
            bridge: false,
            fresh: false,
        };
        let argv = || vec!["/bin/true".into()];
        assert!(peer(1, image(), argv()).validate().is_ok());
        assert!(peer(u16::MAX, image(), argv()).validate().is_ok());
        assert!(peer(0, image(), argv()).validate().is_err());
        assert!(peer(80, "alpine".into(), argv()).validate().is_err());
        assert!(peer(80, image(), vec![]).validate().is_err());
        assert!(peer(80, image(), vec!["x\0y".into()]).validate().is_err());
        assert!(peer(80, image(), vec!["x".into(); 129]).validate().is_err());
        assert!(
            peer(80, image(), vec!["x".repeat(16384)])
                .validate()
                .is_err(),
        );
    }
}

#[test]
fn rejects_empty_or_unbounded_commands_before_any_work() {
    for argv in [
        vec![],
        vec!["".into()],
        vec!["echo".into(), "a\0b".into()],
        vec!["x".into(); 300],
        vec!["x".repeat(65536)],
    ] {
        assert!(
            TaskRequest::Run {
                image: image(),
                argv,
            }
            .validate()
            .is_err(),
        );
    }
}

#[test]
fn binary_results_fit_one_control_frame_and_round_trip() {
    let response = crate::AgentMessage::Response {
        id: 8,
        outcome: crate::Outcome::Result(crate::Reply::FastTask(TaskResult {
            code: 23,
            stdout: vec![255; STREAM_LIMIT],
            stderr: vec![128; STREAM_LIMIT],
        })),
    };
    let bytes = serde_json::to_vec(&response).unwrap();
    assert!(bytes.len() <= crate::MAX_PAYLOAD_LEN);
    assert_eq!(
        serde_json::from_slice::<crate::AgentMessage>(&bytes).unwrap(),
        response,
    );
}

#[test]
fn no_privileged_task_options_cross_the_channel() {
    let forged = serde_json::json!({
        "action": "run",
        "image": image(),
        "argv": ["/bin/true"],
        "privileged": true,
    });
    assert!(serde_json::from_value::<TaskRequest>(forged).is_err());
    for forged in [
        serde_json::json!({"action": "prune", "image": image()}),
        serde_json::json!({"action": "prepare", "image": image(), "host": "/"}),
    ] {
        assert!(serde_json::from_value::<TaskRequest>(forged).is_err());
    }
    let prune = TaskRequest::Prune {};
    assert_eq!(
        serde_json::to_string(&prune).unwrap(),
        r#"{"action":"prune"}"#,
    );
}

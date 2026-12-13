use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use wisp_engine::relay::http;
use wisp_gui::{
    services::docker::{ApiError, BollardApi, DockerControl},
    state::run_form::{self, RunForm},
};
use wisp_ipc::docker_pipe::DockerPipeListener;

#[derive(Default)]
struct Calls {
    requests: Vec<String>,
    create: Option<Value>,
}

async fn serve(pipe: &mut DockerPipeListener, info: Option<&str>, calls: &mut Calls) {
    // Keep each server handle alive until the client has consumed its reply.
    let mut connections = Vec::new();
    loop {
        let mut stream = BufReader::new(pipe.accept().await.unwrap());
        assert!(calls.requests.len() < 3, "unexpected extra request");
        let head = http::read_head(&mut stream).await.unwrap().unwrap();
        let request = http::parse_request(&head).unwrap();
        let body = http::read_body(request.framing().unwrap(), &mut stream, 64 * 1024)
            .await
            .unwrap();
        let route = format!("{} {}", request.method, request.path());
        let (status, reply) = match route.as_str() {
            "GET /info" => match info {
                Some(info) => ("200 OK", info),
                None => ("500 Internal Server Error", r#"{"message":"info failed"}"#),
            },
            "POST /containers/create" => {
                calls.create = Some(serde_json::from_slice(&body).unwrap());
                ("201 Created", r#"{"Id":"test-id","Warnings":[]}"#)
            }
            "POST /containers/test-id/start" => ("204 No Content", ""),
            _ => panic!("unexpected Docker request {route}"),
        };
        calls.requests.push(route);
        let mut response = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        if !reply.is_empty() {
            response.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                reply.len(),
            ));
        }
        response.push_str("\r\n");
        response.push_str(reply);
        stream
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        connections.push(stream.into_inner());
    }
}

async fn run(selection: &str, info: Option<&str>) -> (Result<String, ApiError>, Calls) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "wisp-test-gpu-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    );
    let mut pipe = DockerPipeListener::bind(&name).unwrap();
    let api = BollardApi::for_pipe(&name).unwrap();
    let spec = run_form::parse(&RunForm {
        image: "fixture:latest".into(),
        gpu: selection.into(),
        ..RunForm::default()
    })
    .unwrap();
    let mut calls = Calls::default();
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = api.run(&spec) => result,
            () = serve(&mut pipe, info, &mut calls) => unreachable!(),
        }
    })
    .await
    .expect("fake Docker request timed out");
    (result, calls)
}

#[tokio::test]
async fn cpu_run_skips_gpu_probe_and_device_requests() {
    let (result, calls) = run("", None).await;
    assert_eq!(result.unwrap(), "test-id");
    assert_eq!(
        calls.requests,
        ["POST /containers/create", "POST /containers/test-id/start"],
    );
    let create = calls.create.unwrap();
    let host = &create["HostConfig"];
    assert!(host.get("Runtime").is_none());
    assert!(host.get("DeviceRequests").is_none());
}

#[tokio::test]
async fn gpu_run_checks_the_engine_and_sends_only_the_selected_devices() {
    let runtime = r#"{"OSType":"linux","Runtimes":{"nvidia":{"path":"nvidia-container-runtime"}}}"#;
    let cdi = r#"{"OSType":"linux","Runtimes":{"runc":{}},"DiscoveredDevices":[{"Source":"cdi","ID":"nvidia.com/gpu=all"}]}"#;
    for (info, selection, expected) in [
        (
            runtime,
            "all",
            json!({"Count": -1, "Capabilities": [["gpu"]]}),
        ),
        (
            runtime,
            "0",
            json!({"DeviceIDs": ["0"], "Capabilities": [["gpu"]]}),
        ),
        (cdi, "all", json!({"Count": -1, "Capabilities": [["gpu"]]})),
    ] {
        let (result, calls) = run(selection, Some(info)).await;
        assert_eq!(result.unwrap(), "test-id");
        assert_eq!(
            calls.requests,
            [
                "GET /info",
                "POST /containers/create",
                "POST /containers/test-id/start",
            ],
        );
        let create = calls.create.unwrap();
        assert_eq!(create["Image"], "fixture:latest");
        let host = &create["HostConfig"];
        assert!(host.get("Runtime").is_none());
        assert_eq!(host["DeviceRequests"], json!([expected]));
    }
}

#[tokio::test]
async fn gpu_run_never_creates_a_container_when_the_probe_fails() {
    for info in [
        Some(r#"{"OSType":"linux","Runtimes":{"runc":{}}}"#),
        Some(r#"{"OSType":"windows","Runtimes":{"nvidia":{}}}"#),
        None,
    ] {
        let (result, calls) = run("all", info).await;
        assert_eq!(calls.requests, ["GET /info"]);
        assert!(calls.create.is_none());
        if info.is_some() {
            assert!(matches!(result, Err(ApiError::NoNvidiaRuntime)));
        } else {
            assert!(matches!(
                result,
                Err(ApiError::Docker(
                    bollard::errors::Error::DockerResponseServerError {
                        status_code: 500,
                        ..
                    }
                )),
            ));
        }
    }
}

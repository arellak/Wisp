mod network;
mod pipe;

use serde_json::{Value, json};
use tokio::{
    io::{AsyncWriteExt, BufReader, DuplexStream, duplex},
    task::JoinHandle,
};
use wisp_engine::relay::http::{parse_request, read_body, read_head};

use super::{Client, LIMIT, Output, api::Engine, command::Command, display, process};

pub(super) const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

pub(super) fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

pub(super) fn fixture(streams: Vec<DuplexStream>) -> Client {
    Client {
        engine: Engine::fixture(streams),
    }
}

async fn request(stream: &mut BufReader<DuplexStream>, method: &str, target: &str) -> Value {
    let raw = read_head(stream).await.unwrap().unwrap();
    let head = parse_request(&raw).unwrap();
    assert_eq!(head.method, method);
    assert_eq!(head.target, format!("/v1.52{target}"));
    let body = read_body(head.framing().unwrap(), stream, LIMIT)
        .await
        .unwrap();
    if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    }
}

pub(super) fn exchange(
    method: &'static str,
    target: impl Into<String>,
    response: impl Into<Vec<u8>>,
) -> (DuplexStream, JoinHandle<Value>) {
    let (client, peer) = duplex(8192);
    let target = target.into();
    let response = response.into();
    let task = tokio::spawn(async move {
        let mut peer = BufReader::new(peer);
        let body = request(&mut peer, method, &target).await;
        peer.get_mut().write_all(&response).await.unwrap();
        body
    });
    (client, task)
}

pub(super) fn json_response(status: u16, body: Value) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    )
}

fn upgrade() -> Vec<u8> {
    b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n".to_vec()
}

fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind, 0, 0, 0];
    bytes.extend_from_slice(&(data.len() as u32).to_be_bytes());
    bytes.extend_from_slice(data);
    bytes
}

#[tokio::test]
async fn unsupported_arguments_never_open_a_pipe_or_run_a_partial_command() {
    let client = fixture(vec![]);
    for words in [
        &["--context", "other", "ps"][..],
        &["stats", "--format", "{{.ID}} {{.MemUsage}}"],
        &["stats", "--no-stream", "--format", "{{.CPUPerc}}"],
        &["stats", "--no-stream"],
        &["stats", "--no-stream", "--format", "{{.MemUsage}}", "id?a"],
        &["ps", "--filter", "status=running"],
        &["inspect", "-f", "{{range .Mounts}}{{.Name}}{{end}}", "app"],
        &["inspect", "--type=secret", "x"],
        &["rm", "one", "two"],
        &["rm", "bad?force=1"],
        &["stop", "app", "--time", "invalid"],
        &["start", "-ai", "db"],
        &["exec", "-it", "app", "sh"],
        &["exec", "-t", "-i", "app", "sh"],
        &["exec", "--interactive", "--tty", "app", "sh"],
        &["exec", "-t", "--user", "guest", "app", "sh"],
        &["exec", "--tty=false", "app", "sh"],
        &["exec", "-t", "--tty", "app", "sh"],
        &["exec", "-t", "app"],
        &["exec", "-t", "bad?name", "sh"],
        &["exec", "app"],
        &["run", "--rm", "-i", "img", "cat"],
        &["run", "--rm", "--pull=always", "img"],
        &["create", "--mount=type=bind,source=.", "img"],
        &["create", "--name", "a&b", "img"],
        &["create", "--network=host", "img"],
        &["image", "prune"],
        &["volume", "rm", "vol", "second"],
        &["volume", "create", "-d", "other", "name"],
        &["volume", "create", "--name", "one", "two"],
        &["volume", "create", "--name", "x/other"],
        &["volume", "create", "--label", "x", "--label", "x=other"],
        &["volume", "create", "--driver=local", "--opt", "foo=bar"],
        &["volume", "create", "--label"],
        &["info", "--format", "{{range .Plugins}}test{{end}}"],
        &["run", "-dit", "image"],
    ] {
        assert!(
            client.execute(&args(words)).await.unwrap().is_none(),
            "{words:?}",
        );
    }
    assert!(Client::new(r"\\server\pipe\other").is_err());
}

#[test]
fn common_short_commands_are_accelerated() {
    for words in [
        &["ps", "-aq"][..],
        &["container", "ls", "--all", "--no-trunc"],
        &["inspect", "--format={{.State.ExitCode}}", "db"],
        &["container", "inspect", "-f", "{{json .State}}", "web"],
        &["image", "ls", "-q"],
        &["images"],
        &["network", "ls"],
        &["volume", "ls", "--quiet"],
        &["start", "db"],
        &["stop", "-t", "2", "db"],
        &["rm", "-f", "db"],
        &[
            "create",
            "--init",
            "--network",
            "none",
            "alpine",
            "sleep",
            "120",
        ],
        &["run", "--rm", "--pull=never", "alpine", "true"],
        &["exec", "app", "echo", "-it"],
    ] {
        assert!(Command::parse(&args(words)).is_some(), "{words:?}");
    }
}

#[tokio::test]
async fn one_connection_can_answer_multiple_fresh_reads() {
    let (pipe, peer) = duplex(8192);
    let client = fixture(vec![pipe]);
    let server = tokio::spawn(async move {
        let mut peer = BufReader::new(peer);
        for id in ["0123456789ab90", "fedcba98765432"] {
            request(&mut peer, "GET", "/containers/json?all=1").await;
            let body = json!([{"Id":id}]).to_string();
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            );
            peer.get_mut().write_all(answer.as_bytes()).await.unwrap();
        }
        assert!(read_head(&mut peer).await.unwrap().is_none());
    });
    for id in ["0123456789ab\n", "fedcba987654\n"] {
        let got = client
            .execute(&args(&["ps", "-aq"]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.stdout, id.as_bytes());
    }
    client.release_idle().await;
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn drained_removal_wait_keeps_the_engine_connection_for_the_next_request() {
    let (pipe, peer) = duplex(8192);
    let engine = Engine::fixture(vec![pipe]);
    let server = tokio::spawn(async move {
        let mut peer = BufReader::new(peer);
        request(
            &mut peer,
            "POST",
            &format!("/containers/{ID}/wait?condition=removed"),
        )
        .await;
        let body = json!({"StatusCode": 7}).to_string();
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        peer.get_mut().write_all(answer.as_bytes()).await.unwrap();
        request(&mut peer, "GET", "/containers/json").await;
        peer.get_mut()
            .write_all(json_response(200, json!([])).as_bytes())
            .await
            .unwrap();
    });
    let wait = engine.wait_removed(ID).await.unwrap();
    assert_eq!(wait.result().await.unwrap()["StatusCode"], 7);
    assert_eq!(
        engine.get("/containers/json").await.unwrap(),
        Some(json!([])),
    );
    server.await.unwrap();
}

#[tokio::test]
async fn inspect_preserves_unmodeled_fields_and_renders_templates() {
    for (template, expected) in [
        ("{{.State.Running}}", "false\n"),
        ("{{ .HostConfig.Runtime }}", "wisp\n"),
        ("{{.State.Running}} {{.HostConfig.Runtime}}", "false wisp\n"),
        ("{{json .Future}}", "{\"Key\":42}\n"),
    ] {
        let (pipe, server) = exchange(
            "GET",
            "/containers/demo/json",
            json_response(
                200,
                json!({
                    "State":{"Running":false},
                    "HostConfig":{"Runtime":"wisp"},
                    "Future":{"Key":42},
                }),
            ),
        );
        let got = fixture(vec![pipe])
            .execute(&args(&["inspect", "-f", template, "demo"]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.stdout, expected.as_bytes());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn memory_only_stats_use_one_current_sample_and_remove_inactive_files() {
    let (list, listed) = exchange(
        "GET",
        "/containers/json",
        json_response(200, json!([{"Id": ID}])),
    );
    let (stats, measured) = exchange(
        "GET",
        format!("/containers/{ID}/stats?stream=false&one-shot=true"),
        json_response(
            200,
            json!({
                "id": ID, "name": "/demo",
                "memory_stats": { "usage": 3145728, "limit": 8388608, "stats": { "inactive_file": 1048576 } },
                "pids_stats": { "current": 3 }
            }),
        ),
    );
    let out = fixture(vec![list, stats])
        .execute(&args(&[
            "stats",
            "--no-stream",
            "--format",
            "{{.ID}} {{.Name}} {{.MemUsage}} {{.MemPerc}} {{.PIDs}}",
        ]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.stdout, b"0123456789ab demo 2MiB / 8MiB 25.00% 3\n");
    listed.await.unwrap();
    measured.await.unwrap();
}

#[tokio::test]
async fn a_mutable_tag_is_resolved_for_each_task_and_unsafe_references_are_rejected() {
    let path = "/images/local:5000/demo:tag/json";
    let first = format!("sha256:{}", "ab".repeat(32));
    let second = format!("sha256:{}", "cd".repeat(32));
    let (a, one) = exchange("GET", path, json_response(200, json!({"Id":first})));
    let (b, two) = exchange("GET", path, json_response(200, json!({"Id":second})));
    let client = fixture(vec![a, b]);
    assert_eq!(client.image_id("local:5000/demo:tag").await.unwrap(), first);
    assert_eq!(
        client.image_id("local:5000/demo:tag").await.unwrap(),
        second,
    );
    one.await.unwrap();
    two.await.unwrap();
    for image in ["", "../../info", "a?b", "bad\r\nHost: x", "one%2ftwo"] {
        assert!(!super::command::image_reference(image));
    }
    let (pipe, server) = exchange(
        "GET",
        "/images/demo/json",
        json_response(200, json!({"Id":"sha256:abcd"})),
    );
    assert!(fixture(vec![pipe]).image_id("demo").await.is_err());
    server.await.unwrap();

    let (pipe, server) = exchange(
        "GET",
        format!("/images/{first}/json"),
        json_response(200, json!({"Id":second})),
    );
    assert!(fixture(vec![pipe]).image_id(&first).await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn pull_if_missing_falls_back_only_before_create() {
    let (pipe, server) = exchange(
        "GET",
        "/images/demo/json",
        json_response(404, json!({"message":"unknown image"})),
    );
    let got = fixture(vec![pipe])
        .execute(&args(&["run", "--rm", "demo", "true"]))
        .await
        .unwrap();
    assert!(got.is_none());
    server.await.unwrap();

    let (pipe, server) = exchange(
        "POST",
        "/containers/create?name=db",
        json_response(404, json!({"message":"unknown image"})),
    );
    let result = fixture(vec![pipe])
        .execute(&args(&["create", "--name=db", "--pull=never", "demo"]))
        .await;
    assert!(result.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn create_checks_local_images_and_preserves_every_command_argument() {
    let (lookup, looked_up) = exchange(
        "GET",
        "/images/demo/json",
        json_response(200, json!({"Id":format!("sha256:{ID}")})),
    );
    let (create, created) = exchange(
        "POST",
        "/containers/create?name=db",
        json_response(201, json!({"Id":ID})),
    );
    let got = fixture(vec![lookup, create])
        .execute(&args(&[
            "create",
            "--name",
            "db",
            "--init",
            "--net=none",
            "demo",
            "printf",
            "a b",
            "",
            "--rm",
        ]))
        .await
        .unwrap()
        .unwrap();
    looked_up.await.unwrap();
    let body = created.await.unwrap();
    assert_eq!(body["Cmd"], json!(["printf", "a b", "", "--rm"]));
    assert_eq!(
        body["HostConfig"],
        json!({"Init":true, "NetworkMode":"none"}),
    );
    assert_eq!(got.stdout, format!("{ID}\n").as_bytes());
    assert_eq!(got.code, 0);
}

#[tokio::test]
async fn detached_run_starts_the_created_id_without_an_attach_or_wait() {
    let (create, created) = exchange(
        "POST",
        "/containers/create?name=holder",
        json_response(201, json!({"Id": ID})),
    );
    let (start, started) = exchange(
        "POST",
        format!("/containers/{ID}/start"),
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
    );
    let got = fixture(vec![create, start])
        .execute(&args(&[
            "run",
            "-d",
            "--pull=never",
            "--name",
            "holder",
            "alpine",
            "sleep",
            "60",
        ]))
        .await
        .unwrap()
        .unwrap();
    let body = created.await.unwrap();
    assert_eq!(body["Cmd"], json!(["sleep", "60"]));
    assert_eq!(body["AttachStdout"], false);
    assert_eq!(body["AttachStderr"], false);
    assert!(body["HostConfig"]["AutoRemove"].is_null());
    assert!(started.await.unwrap().is_null());
    assert_eq!(got.stdout, format!("{ID}\n").as_bytes());
    assert_eq!(got.code, 0);
    assert!(
        super::Grouped::parse(&args(&["run", "-d", "--rm", "--pull=never", "image",])).is_none(),
    );
}

#[tokio::test]
async fn engine_runtime_and_single_named_volume_commands_use_live_responses() {
    let (info, inspected) = exchange(
        "GET",
        "/info",
        json_response(200, json!({"DefaultRuntime":"wisp-crun"})),
    );
    let (volume, created) = exchange(
        "POST",
        "/volumes/create",
        json_response(201, json!({"Name":"data"})),
    );
    let (delete, deleted) = exchange(
        "DELETE",
        "/volumes/data",
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
    );
    let client = fixture(vec![info, volume, delete]);
    let got = client
        .execute(&args(&["info", "-f", "{{.DefaultRuntime}}"]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.stdout, b"wisp-crun\n");
    assert!(inspected.await.unwrap().is_null());
    for action in ["create", "rm"] {
        let out = client
            .execute(&args(&["volume", action, "data"]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.stdout, b"data\n");
    }
    assert_eq!(
        created.await.unwrap(),
        json!({"Name":"data","Driver":"local"}),
    );
    assert!(deleted.await.unwrap().is_null());
}

#[tokio::test]
async fn create_local_volumes_with_names_labels_or_generated_ids() {
    let (named, first) = exchange(
        "POST",
        "/volumes/create",
        json_response(201, json!({"Name":"cache"})),
    );
    let (anonymous, second) = exchange(
        "POST",
        "/volumes/create",
        json_response(201, json!({"Name":ID})),
    );
    let (bad, third) = exchange(
        "POST",
        "/volumes/create",
        json_response(201, json!({"Name":"unknown"})),
    );
    let client = fixture(vec![named, anonymous, bad]);
    let reply = client
        .execute(&args(&[
            "volume",
            "create",
            "--name=cache",
            "-d",
            "local",
            "--label",
            "org.cache=one=two",
            "--label=keep",
        ]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.stdout, b"cache\n");
    assert_eq!(
        first.await.unwrap(),
        json!({"Driver":"local","Name":"cache","Labels":{"org.cache":"one=two","keep":""}}),
    );
    let anon = args(&["volume", "create"]);
    let reply = client.execute(&anon).await.unwrap().unwrap();
    assert_eq!(reply.stdout, format!("{ID}\n").as_bytes());
    assert_eq!(second.await.unwrap(), json!({"Driver":"local"}));
    assert!(client.execute(&anon).await.is_err());
    assert_eq!(third.await.unwrap(), json!({"Driver":"local"}));
}

#[tokio::test]
async fn a_dropped_mutation_response_is_never_replayed() {
    let (pipe, server) = exchange("POST", "/containers/db/stop?t=2", Vec::new());
    let (second, mut witness) = duplex(8192);
    let client = fixture(vec![pipe, second]);
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.execute(&args(&["stop", "-t", "2", "db"])),
    )
    .await
    .unwrap();
    assert!(got.is_err());
    server.await.unwrap();
    drop(client);
    let mut observed = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut witness, &mut observed)
        .await
        .unwrap();
    assert!(observed.is_empty());
}

#[tokio::test]
async fn exec_keeps_binary_channels_separate_and_checks_the_real_exit() {
    let (create, created) = exchange(
        "POST",
        "/containers/app/exec",
        json_response(201, json!({"Id":ID})),
    );
    let mut bytes = upgrade();
    bytes.extend(frame(1, b"abc\0"));
    bytes.extend(frame(2, b"test\n"));
    bytes.extend(frame(1, &[255]));
    let (start, started) = exchange("POST", format!("/exec/{ID}/start"), bytes);
    let (running, first) = exchange(
        "GET",
        format!("/exec/{ID}/json"),
        json_response(200, json!({"Running":true,"ExitCode":0})),
    );
    let (pending, second) = exchange(
        "GET",
        format!("/exec/{ID}/json"),
        json_response(200, json!({"Running":false,"ExitCode":null})),
    );
    let (inspect, inspected) = exchange(
        "GET",
        format!("/exec/{ID}/json"),
        json_response(200, json!({"Running":false,"ExitCode":23})),
    );
    let got = fixture(vec![create, start, running, pending, inspect])
        .execute(&args(&["exec", "app", "echo", "a b", "--", "-it"]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        created.await.unwrap()["Cmd"],
        json!(["echo", "a b", "--", "-it"]),
    );
    assert_eq!(started.await.unwrap()["Tty"], false);
    first.await.unwrap();
    second.await.unwrap();
    inspected.await.unwrap();
    assert_eq!(got.code, 23);
    assert_eq!(got.stdout, b"abc\0\xff");
    assert_eq!(got.stderr, b"test\n");
}

#[tokio::test]
async fn noninteractive_tty_exec_reads_raw_output_and_checks_the_final_status() {
    for flag in ["-t", "--tty"] {
        let (create, created) = exchange(
            "POST",
            "/containers/app/exec",
            json_response(201, json!({"Id":ID})),
        );
        let mut bytes = upgrade();
        let raw = b"ok\r\n\x1b[31mstderr\x1b[0m\r\n";
        bytes.extend_from_slice(raw);
        let (start, started) = exchange("POST", format!("/exec/{ID}/start"), bytes);
        let (pending, first) = exchange(
            "GET",
            format!("/exec/{ID}/json"),
            json_response(200, json!({"Running":true,"ExitCode":0})),
        );
        let (inspect, inspected) = exchange(
            "GET",
            format!("/exec/{ID}/json"),
            json_response(200, json!({"Running":false,"ExitCode":23})),
        );
        let script = "test -t 1 && echo ok; exit 23";
        let command = args(&["exec", flag, "app", "sh", "-c", script]);
        let got = fixture(vec![create, start, pending, inspect])
            .execute(&command)
            .await
            .unwrap()
            .unwrap();
        let body = created.await.unwrap();
        assert_eq!(body["Tty"], true);
        assert_eq!(body["AttachStdin"], false);
        assert_eq!(body["AttachStdout"], true);
        assert_eq!(body["AttachStderr"], true);
        assert_eq!(body["Cmd"], json!(["sh", "-c", script]));
        assert_eq!(started.await.unwrap(), json!({"Detach":false,"Tty":true}));
        first.await.unwrap();
        inspected.await.unwrap();
        assert_eq!(got.stdout, raw);
        assert!(got.stderr.is_empty());
        assert_eq!(got.code, 23);
        assert!(super::Grouped::parse(&command).is_none());
        assert!(super::command::Pipe::parse(&command).is_none());
        assert!(super::command::Pipe::transfer(&command, false).is_none());
    }
}

#[tokio::test]
async fn tty_output_accepts_the_exact_budget_and_stops_at_the_first_extra_byte() {
    let bytes = vec![b'x'; LIMIT + 2];
    let stream = tokio::io::join(&bytes[..LIMIT], tokio::io::sink());
    let output = super::Channels::Tty
        .exchange(stream, Output::default())
        .await
        .unwrap();
    assert_eq!(output.stdout, bytes[..LIMIT]);

    let mut excess = bytes.as_slice();
    let stream = tokio::io::join(&mut excess, tokio::io::sink());
    let error = super::Channels::Tty
        .exchange(stream, Output::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("4 MiB"));
    assert_eq!(excess.len(), 1);
}

#[tokio::test]
async fn run_attaches_and_subscribes_before_start_and_waits_for_removal() {
    let (create, created) = exchange(
        "POST",
        "/containers/create",
        json_response(201, json!({"Id":ID, "Warnings":["low disk"]})),
    );
    let mut bytes = upgrade();
    bytes.extend(frame(1, b"done\n"));
    let (attach, peer) = duplex(8192);
    let (subscribed, waiting) = tokio::sync::oneshot::channel();
    let attached = tokio::spawn(async move {
        let mut peer = BufReader::new(peer);
        let path = format!("/containers/{ID}/attach?stream=1&stdout=1&stderr=1");
        request(&mut peer, "POST", &path).await;
        // Waiting for the upgrade before sending wait would deadlock here.
        waiting.await.unwrap();
        peer.get_mut().write_all(&bytes).await.unwrap();
    });
    let (wait, peer) = duplex(8192);
    let (start, started) = exchange(
        "POST",
        format!("/containers/{ID}/start"),
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
    );
    let waited = tokio::spawn(async move {
        let mut peer = BufReader::new(peer);
        let path = format!("/containers/{ID}/wait?condition=removed");
        request(&mut peer, "POST", &path).await;
        subscribed.send(()).unwrap();
        peer.get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        started.await.unwrap();
        peer.get_mut()
            .write_all(br#"{"StatusCode":17}"#)
            .await
            .unwrap();
    });
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        fixture(vec![create, attach, wait, start]).execute(&args(&[
            "run",
            "--rm",
            "--pull=never",
            "--network",
            "none",
            "--init",
            "demo",
            "true",
        ])),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    attached.await.unwrap();
    waited.await.unwrap();
    let payload = created.await.unwrap();
    assert_eq!(payload["HostConfig"]["NetworkMode"], "none");
    assert_eq!(payload["HostConfig"]["Init"], true);
    assert_eq!(payload["HostConfig"]["AutoRemove"], true);
    assert_eq!(got.stdout, b"done\n");
    assert!(String::from_utf8_lossy(&got.stderr).contains("low disk"));
    assert_eq!(got.code, 17);
}

#[tokio::test]
async fn a_pre_start_attach_failure_removes_only_the_new_stopped_container() {
    let (create, created) = exchange(
        "POST",
        "/containers/create",
        json_response(201, json!({"Id":ID})),
    );
    let (attach, attached) = exchange(
        "POST",
        format!("/containers/{ID}/attach?stream=1&stdout=1&stderr=1"),
        json_response(500, json!({"message":"attach failed"})),
    );
    let (remove, removed) = exchange(
        "DELETE",
        format!("/containers/{ID}?v=1"),
        "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
    );
    let (wait, _pending_wait) = duplex(8192);
    let (start, mut witness) = duplex(8192);
    let result = fixture(vec![create, attach, wait, start, remove])
        .execute(&args(&["run", "--rm", "--pull=never", "demo", "true"]))
        .await;
    assert!(result.is_err());
    let mut unexpected = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut witness, &mut unexpected)
        .await
        .unwrap();
    assert!(
        unexpected.is_empty(),
        "start submitted after a failed attach",
    );
    created.await.unwrap();
    attached.await.unwrap();
    removed.await.unwrap();
}

#[tokio::test]
async fn a_lost_start_reply_must_not_trigger_cleanup_or_another_start() {
    let (create, created) = exchange(
        "POST",
        "/containers/create",
        json_response(201, json!({"Id":ID})),
    );
    let (attach, attached) = exchange(
        "POST",
        format!("/containers/{ID}/attach?stream=1&stdout=1&stderr=1"),
        upgrade(),
    );
    let (wait, waited) = exchange(
        "POST",
        format!("/containers/{ID}/wait?condition=removed"),
        json_response(200, json!({"StatusCode":0})),
    );
    let (start, started) = exchange("POST", format!("/containers/{ID}/start"), Vec::new());
    let (unused, mut witness) = duplex(8192);
    let client = fixture(vec![create, attach, wait, start, unused]);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        client.execute(&args(&["run", "--rm", "--pull=never", "demo", "true"])),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    created.await.unwrap();
    attached.await.unwrap();
    waited.await.unwrap();
    started.await.unwrap();
    drop(client);
    let mut observed = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut witness, &mut observed)
        .await
        .unwrap();
    assert!(observed.is_empty());
}

#[tokio::test]
async fn stream_errors_and_oversized_frames_never_look_like_a_clean_exit() {
    for bytes in [
        vec![1, 0],
        vec![1, 0, 0, 0, 0, 0, 0, 2, 1],
        vec![2, 0, 0, 0, 255, 255, 255, 255],
        frame(3, b"daemon error"),
        frame(9, b"unknown"),
    ] {
        assert!(
            process::read_output(&bytes[..], Output::default())
                .await
                .is_err(),
        );
    }
}

#[tokio::test]
async fn output_limit_counts_both_channels_before_reading_the_declared_payload() {
    let mut bytes = frame(2, b"warning");
    bytes.extend([1, 0, 0, 0]);
    bytes.extend((LIMIT as u32).to_be_bytes());
    let error = process::read_output(&bytes[..], Output::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("4 MiB"));
}

#[test]
fn list_output_is_compact_and_docker_image_tags_keep_registry_ports() {
    let Command::List(list) = Command::parse(&args(&["image", "ls"])).unwrap() else {
        panic!("expected an image list");
    };
    let data = json!([{
        "Id":format!("sha256:{ID}"),
        "RepoTags":["localhost:5000/app:latest", "app:2"],
        "Size":123,
    }]);
    let out = display::list(&list, &data).unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "REPOSITORY\tTAG\tIMAGE ID\tSIZE (BYTES)\n\
         localhost:5000/app\tlatest\t0123456789ab\t123\n\
         app\t2\t0123456789ab\t123\n",
    );
}

#[test]
fn partial_ids_from_a_malformed_creation_response_cannot_target_another_container() {
    assert!(process::object_id(&json!({"Id":"abcd"})).is_err());
    assert!(process::object_id(&json!({"Id":"f".repeat(63) + "?"})).is_err());
}

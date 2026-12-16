//! Exercise the actual Windows CLI, Moby, containerd and installed Wisp
//! shim using the same private pipe and isolated distro as the relay fixture.

use std::{
    process::{Output, Stdio},
    time::{Duration, Instant},
};

use super::{Docker, wait_with_input, wsl};

#[path = "runtime/peers.rs"]
mod peers;

const LIMIT: Duration = Duration::from_secs(45);
const TASK: &str = "wisp-test-runtime";

struct Client<'a>(&'a Docker);

impl Client<'_> {
    fn request(&self, args: &[&str], input: Option<&[u8]>) -> Output {
        let mut cmd = self.0.command(args);
        if input.is_some() {
            cmd.stdin(Stdio::piped());
        }
        wait_with_input(cmd, input, LIMIT)
            .unwrap_or_else(|error| panic!("docker {args:?}: {error}"))
    }

    fn run(&self, args: &[&str]) -> String {
        let result = self.request(args, None);
        let text = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success(),
            "docker {args:?}: {text}\n{}",
            String::from_utf8_lossy(&result.stderr),
        );
        text.trim().into()
    }

    fn inspect(&self, field: &str) -> String {
        self.run(&["inspect", "--format", field, TASK])
    }

    fn status(&self, args: &[&str], code: i32) -> Output {
        let output = self.request(args, None);
        assert_eq!(
            output.status.code(),
            Some(code),
            "docker {args:?}: {output:?}",
        );
        output
    }
}

fn containers(docker: &Docker, distro: &str) {
    assert!(distro.starts_with("wisp-test-relay-"));
    let cli = Client(docker);
    assert_eq!(
        cli.run(&["info", "--format", "{{.DefaultRuntime}}"]),
        "runc",
    );
    let runtimes = cli.run(&["info", "--format", "{{json .Runtimes}}"]);
    // Moby exposes a type-only runtime as an empty object in /info.
    // Verify the exact worker executable against the running process below.
    let runtimes: serde_json::Value = serde_json::from_str(&runtimes).unwrap();
    assert!(runtimes["wisp"].is_object(), "missing wisp runtime alias");
    assert!(runtimes["crun"].is_object(), "missing crun runtime alias");
    eprintln!("checking the optional crun runtime with the stock supervisor");
    crun(&cli, distro);
    assert_eq!(
        cli.run(&["run", "--rm", "alpine", "echo", "stock"]),
        "stock",
    );
    eprintln!("checking attached commands and FIFO half-close");
    attached(&cli);
    eprintln!("checking lifecycle, process supervision and accounting");
    lifecycle(&cli, distro);
    eprintln!("checking memory-limit enforcement and OOM notification");
    memory_limit(&cli);
    eprintln!("checking Compose and volume I/O");
    compose(&cli);
    eprintln!("checking failed starts and crash recovery");
    recovery(&cli, distro);
    let clean = wsl(
        distro,
        r#"
        for i in $(seq 1 50); do
            test -z "$(ls -A /run/wisp-runtime)" && exit 0
            sleep 0.1
        done
        ls -laR /run/wisp-runtime
        exit 1
    "#,
    );
    assert!(clean.status.success(), "stale runtime state: {clean:?}");
    assert_eq!(
        cli.run(&["run", "--rm", "alpine", "echo", "stock"]),
        "stock",
    );
}

fn crun(cli: &Client<'_>, distro: &str) {
    let id = cli.run(&[
        "run",
        "--network=none",
        "--runtime=crun",
        "--name",
        TASK,
        "-d",
        "alpine",
        "sleep",
        "120",
    ]);
    assert_eq!(cli.inspect("{{.HostConfig.Runtime}}"), "crun");
    check_supervisor(cli, distro, "/usr/local/bin/containerd-shim-runc-v2");
    let output = cli.status(
        &[
            "exec",
            TASK,
            "sh",
            "-c",
            "echo crun; echo failure >&2; exit 27",
        ],
        27,
    );
    assert_eq!(output.stdout, b"crun\n");
    assert!(String::from_utf8_lossy(&output.stderr).contains("failure"));
    cli.run(&["rm", "-f", TASK]);
    assert!(
        cli.run(&["ps", "--all", "--quiet", "--filter", &format!("id={id}")])
            .is_empty(),
    );
    assert_eq!(
        cli.run(&[
            "run",
            "--rm",
            "--network=none",
            "--runtime=crun",
            "alpine",
            "echo",
            "ready",
        ]),
        "ready",
    );
    assert_eq!(cli.run(&["info", "-f", "{{.DefaultRuntime}}"]), "runc");
}

pub(super) async fn run(client: &wisp_ipc::Client, docker: &Docker, distro: &str, pipe: &str) {
    let mut notifications = client.subscribe(wisp_ipc::Topic::Oom).await.unwrap();
    tokio::task::block_in_place(|| containers(docker, distro));
    let received = tokio::time::timeout(Duration::from_secs(10), notifications.recv())
        .await
        .unwrap();
    let Some(wisp_ipc::Event::Oom(event)) = received else {
        panic!("missing OOM event: {received:?}");
    };
    assert_eq!(event.kills, 1);
    assert_eq!(event.scope, wisp_core::resources::OomScope::Container);
    drop(notifications);
    check_default(client, docker, distro, pipe).await;
}

pub(super) async fn fast_tasks(client: &wisp_ipc::Client, docker: &Docker, distro: &str) {
    use wisp_agent_proto::task::{TaskRequest, TaskResult};
    use wisp_ipc::{Method, Reply};

    let cli = Client(docker);
    assert!(
        wisp_platform::wsl::DistroName::new(distro)
            .unwrap()
            .is_fast(),
    );
    let image = tokio::task::block_in_place(|| {
        assert_eq!(cli.run(&["info", "-f", "{{.DefaultRuntime}}"]), "wisp-crun");
        cli.run(&[
            "run",
            "-d",
            "--network=none",
            "--name",
            TASK,
            "alpine",
            "sleep",
            "180",
        ]);
        assert_eq!(cli.inspect("{{.HostConfig.Runtime}}"), "wisp-crun");
        assert_eq!(cli.run(&["exec", TASK, "echo", "ready"]), "ready");
        let id = cli.inspect("{{.Id}}");
        cli.run(&["restart", "-t", "2", TASK]);
        assert_eq!(cli.inspect("{{.Id}}"), id);
        assert_eq!(cli.run(&["exec", TASK, "echo", "again"]), "again");
        concurrent_exec(&cli);
        cli.run(&["pause", TASK]);
        cli.run(&["unpause", TASK]);
        cli.run(&["stop", "-t", "2", TASK]);
        cli.run(&["rm", TASK]);
        cli.run(&["image", "inspect", "-f", "{{.Id}}", "alpine"])
    });
    let invoke = |request| async move {
        let Reply::FastTask(result) = client
            .request_with_timeout(Method::FastTask(request), Duration::from_secs(125))
            .await
            .unwrap()
        else {
            panic!("unexpected task reply");
        };
        result
    };
    let prepared = invoke(TaskRequest::Prepare {
        image: image.clone(),
        slots: 4,
    })
    .await;
    assert_eq!(prepared, TaskResult::default());
    let cached = TaskRequest::RunPrepared {
        image: image.clone(),
        argv: vec!["/bin/echo".into(), "prepared".into()],
    };
    let hit = invoke(cached.clone()).await;
    assert_eq!(hit.code, 0);
    assert_eq!(hit.stdout, b"prepared\n");
    let execute = |script: &str| TaskRequest::Run {
        image: image.clone(),
        argv: vec!["/bin/sh".into(), "-ec".into(), script.into()],
    };
    let first = invoke(execute(
        r#"
        test "$(id -u)" = 65534
        test ! -e /var/run/docker.sock
        test ! -e /mnt/c/Windows
        grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status
        grep -q '^Seccomp:[[:space:]]*2' /proc/self/status
        test ! -e /proc/net/dev_snmp6/eth0
        echo private >/tmp/wisp-task-only
        printf 'first\n'
        printf 'second\n' >&2
        exit 23
    "#,
    ))
    .await;
    assert_eq!(first.code, 23);
    assert_eq!(first.stdout, b"first\n");
    assert_eq!(first.stderr, b"second\n");
    let (a, b, c, d) = tokio::join!(
        invoke(execute("test ! -e /tmp/wisp-task-only && echo a")),
        invoke(execute("test ! -e /tmp/wisp-task-only && echo b")),
        invoke(execute("test ! -e /tmp/wisp-task-only && echo c")),
        invoke(execute("test ! -e /tmp/wisp-task-only && echo d")),
    );
    assert_eq!((a.code, b.code, c.code, d.code), (0, 0, 0, 0));
    assert_eq!(a.stdout, b"a\n");
    assert_eq!(b.stdout, b"b\n");
    assert_eq!(c.stdout, b"c\n");
    assert_eq!(d.stdout, b"d\n");
    let rejected = client
        .request(Method::FastTask(execute("head -c 65537 /dev/zero")))
        .await
        .unwrap_err();
    assert!(rejected.to_string().contains("64 KiB"), "{rejected}");
    let timed_out = client
        .request_with_timeout(
            Method::FastTask(execute("sleep 30")),
            Duration::from_secs(125),
        )
        .await
        .unwrap_err();
    assert!(timed_out.to_string().contains("10 seconds"), "{timed_out}");
    let next = invoke(execute("echo recovered")).await;
    assert_eq!(
        (next.code, next.stdout.as_slice()),
        (0, b"recovered\n".as_slice()),
    );
    peers::check(&cli, client, distro, &image, invoke).await;
    assert_eq!(invoke(TaskRequest::Prune {}).await, TaskResult::default());
    peers::check_reserve(distro, 0);
    let missing = client.request(Method::FastTask(cached)).await.unwrap_err();
    assert!(missing.to_string().contains("not prepared"), "{missing}");
    tokio::task::block_in_place(|| {
        assert!(cli.run(&["ps", "-aq"]).is_empty());
        let result = wsl(
            distro,
            r#"
            set -eu
            cd /var/lib/wisp-fast-v1
            test ! -e pending-export.json
            test -z "$(ls -A jobs images | grep -E '^wf-' || true)"
            test -z "$(ls /sys/fs/cgroup/wisp/containers | grep -E '^wf-' || true)"
            test -z "$(ls oci | grep -E '^wf-' || true)"
        "#,
        );
        assert!(
            result.status.success(),
            "leftover fast task state: {result:?}",
        );
    });
}

async fn check_default(client: &wisp_ipc::Client, docker: &Docker, distro: &str, pipe: &str) {
    let cli = Client(docker);
    let original = client.get_config().await.unwrap();
    let mut invalid = original.clone();
    invalid
        .docker
        .daemon
        .extra
        .insert("default-runtime".into(), serde_json::json!("missing-alias"));
    let error = client.set_config(invalid).await.unwrap_err();
    assert!(error.to_string().contains("missing-alias"), "{error}");
    assert_eq!(client.get_config().await.unwrap(), original);
    for selected in ["wisp", "runc"] {
        let mut config = client.get_config().await.unwrap();
        config
            .docker
            .daemon
            .extra
            .insert("default-runtime".into(), serde_json::json!(selected));
        client.set_config(config).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while tokio::task::block_in_place(|| cli.run(&["info", "-f", "{{.DefaultRuntime}}"]))
            != selected
        {
            assert!(
                Instant::now() < deadline,
                "default runtime did not change to {selected}",
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if selected == "wisp" {
            client.restart_engine().await.unwrap();
        }
        tokio::task::block_in_place(|| {
            cli.run(&["run", "-dt", "--name", TASK, "alpine", "sleep", "120"]);
            assert_eq!(cli.inspect("{{.HostConfig.Runtime}}"), selected);
            if selected == "wisp" {
                supervisor(&cli, distro);
                build_image(&cli);
            }
        });
        if selected == "wisp" {
            resize(&cli, pipe).await;
        }
        tokio::task::block_in_place(|| cli.run(&["rm", "-f", TASK]));
    }
    check_restart(client, &cli).await;
}

async fn check_restart(client: &wisp_ipc::Client, cli: &Client<'_>) {
    eprintln!("checking saved containers and volume data across an engine restart");
    let volume = "wisp-test-runtime-persist";
    let mount = format!("{volume}:/data");
    tokio::task::block_in_place(|| {
        cli.run(&["volume", "create", volume]);
        cli.run(&[
            "run",
            "--rm",
            "-v",
            &mount,
            "alpine",
            "sh",
            "-c",
            "echo kept >/data/value",
        ]);
        cli.run(&[
            "create",
            "--runtime=wisp",
            "--name",
            TASK,
            "-v",
            &mount,
            "alpine",
            "cat",
            "/data/value",
        ]);
    });
    let mut config = client.get_config().await.unwrap();
    config.engine.transport = wisp_core::config::EngineTransport::Stdio;
    client.set_config(config).await.unwrap();
    client.restart_engine().await.unwrap();
    tokio::task::block_in_place(|| {
        assert_eq!(cli.inspect("{{.HostConfig.Runtime}}"), "wisp");
        assert_eq!(cli.run(&["start", "-a", TASK]), "kept");
        assert_eq!(cli.run(&["wait", TASK]), "0");
        cli.run(&["rm", TASK]);
        cli.run(&["volume", "rm", volume]);
    });
}

async fn resize(cli: &Client<'_>, pipe: &str) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut socket = super::follow_until_ready(pipe).await;
    let request = format!(
        "POST /v1.47/containers/{TASK}/resize?h=35&w=91 HTTP/1.1\r\nHost: docker\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut status = String::new();
    tokio::time::timeout(LIMIT, BufReader::new(socket).read_line(&mut status))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.trim(), "HTTP/1.1 200 OK");
    let dimensions = tokio::task::block_in_place(|| {
        cli.run(&["exec", TASK, "sh", "-c", "stty size </proc/1/fd/1"])
    });
    assert_eq!(dimensions, "35 91");
}

fn build_image(cli: &Client<'_>) {
    let context = tempfile::tempdir().unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        "FROM alpine\nRUN echo from-buildx >/built\n",
    )
    .unwrap();
    let tag = "wisp-test-runtime-build:latest";
    cli.run(&[
        "buildx",
        "build",
        "--load",
        "--pull=false",
        "-t",
        tag,
        context.path().to_str().unwrap(),
    ]);
    assert_eq!(
        cli.run(&["run", "--rm", tag, "cat", "/built"]),
        "from-buildx",
    );
    cli.run(&["rmi", tag]);
}

fn memory_limit(cli: &Client<'_>) {
    // The test writes only to the container's 64 MiB tmpfs. Set memory and
    // swap together so the charge cannot escape the 24 MiB task limit.
    cli.status(
        &[
            "run",
            "--name",
            TASK,
            "--runtime=wisp",
            "--memory=24m",
            "--memory-swap=24m",
            "alpine",
            "dd",
            "if=/dev/zero",
            "of=/dev/shm/task-limit",
            "bs=1M",
            "count=48",
        ],
        137,
    );
    assert_eq!(cli.inspect("{{.State.OOMKilled}}"), "true");
    cli.run(&["rm", TASK]);
}

fn attached(cli: &Client<'_>) {
    let output = cli.status(
        &[
            "run",
            "--rm",
            "--runtime=wisp",
            "alpine",
            "sh",
            "-c",
            "printf stdout; printf stderr >&2; exit 37",
        ],
        37,
    );
    assert_eq!(output.stdout, b"stdout");
    assert!(String::from_utf8_lossy(&output.stderr).contains("stderr"));
    let data: Vec<u8> = (0..196_608).map(|i| (i % 251) as u8).collect();
    let result = cli.request(
        &["run", "--rm", "--runtime=wisp", "-i", "alpine", "cat"],
        Some(&data),
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr),
    );
    assert!(
        result.stdout == data,
        "received {} bytes",
        result.stdout.len(),
    );
    let tty = cli.status(
        &[
            "run",
            "--rm",
            "--runtime=wisp",
            "-t",
            "alpine",
            "sh",
            "-c",
            "test -t 1 && echo pty",
        ],
        0,
    );
    assert_eq!(tty.stdout, b"pty\r\n");
}

fn supervisor(cli: &Client<'_>, distro: &str) -> u32 {
    check_supervisor(cli, distro, "/usr/local/bin/containerd-shim-wisp-v2")
}

fn check_supervisor(cli: &Client<'_>, distro: &str, expected: &str) -> u32 {
    let pid: u32 = cli.inspect("{{.State.Pid}}").parse().unwrap();
    assert!(pid > 1);
    let check = wsl(
        distro,
        &format!(
            r#"parent=$(awk '/^PPid:/ {{print $2}}' /proc/{pid}/status)
               echo "$parent"
               readlink /proc/$parent/exe"#,
        ),
    );
    assert!(check.status.success(), "wrong supervisor: {check:?}");
    let text = String::from_utf8(check.stdout).unwrap();
    let mut fields = text.lines();
    let parent = fields.next().unwrap().trim().parse::<u32>().unwrap();
    assert!(parent > 1);
    assert_eq!(
        fields.next(),
        Some(expected),
        "wrong supervisor for container PID {pid}: {text}",
    );
    parent
}

fn lifecycle(cli: &Client<'_>, distro: &str) {
    cli.run(&[
        "run",
        "-d",
        "--name",
        TASK,
        "--runtime=wisp",
        "--memory=64m",
        "--pids-limit=64",
        "--security-opt=no-new-privileges",
        "alpine",
        "sh",
        "-c",
        "trap 'exit 23' TERM; echo ready; while :; do sleep 0.1; done",
    ]);
    assert_eq!(cli.inspect("{{.HostConfig.Runtime}}"), "wisp");
    supervisor(cli, distro);
    assert_eq!(cli.run(&["logs", TASK]), "ready");
    let missing = cli.request(&["exec", TASK, "/missing-command"], None);
    assert!(!missing.status.success(), "{missing:?}");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("missing-command"),
        "{missing:?}",
    );
    assert_eq!(cli.inspect("{{.State.Running}}"), "true");
    assert_eq!(
        cli.run(&["exec", "--user", "65534", TASK, "id", "-u"]),
        "65534",
    );
    assert_eq!(
        cli.run(&[
            "exec",
            TASK,
            "awk",
            "/^NoNewPrivs:/ {print $2}",
            "/proc/self/status"
        ]),
        "1",
    );
    let echo = cli.request(&["exec", "-i", TASK, "cat"], Some(b"end-of-input\n"));
    assert!(echo.status.success(), "{echo:?}");
    assert_eq!(echo.stdout, b"end-of-input\n");
    let tty = cli.status(
        &["exec", "-t", TASK, "sh", "-c", "test -t 1 && echo term"],
        0,
    );
    assert_eq!(tty.stdout, b"term\r\n");
    let output = cli.status(&["exec", TASK, "sh", "-c", "echo failed >&2; exit 19"], 19);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed"));
    concurrent_exec(cli);
    let stats = cli.run(&[
        "stats",
        "--no-stream",
        "--format",
        "{{.PIDs}} {{.MemUsage}}",
        TASK,
    ]);
    let pids: u32 = stats.split_whitespace().next().unwrap().parse().unwrap();
    assert!(pids >= 1 && stats.contains("64MiB"), "{stats}");
    let top = cli.run(&["top", TASK, "-o", "pid,comm"]);
    assert!(top.contains("sh"), "{top}");
    cli.run(&["update", "--pids-limit=42", TASK]);
    assert_eq!(
        cli.run(&["exec", TASK, "cat", "/sys/fs/cgroup/pids.max"]),
        "42",
    );
    cli.run(&["pause", TASK]);
    assert_eq!(cli.inspect("{{.State.Paused}}"), "true");
    cli.run(&["unpause", TASK]);
    assert_eq!(cli.inspect("{{.State.Paused}}"), "false");
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| cli.run(&["wait", TASK]));
        cli.run(&["stop", "-t", "4", TASK]);
        assert_eq!(waiting.join().unwrap(), "23");
    });
    assert_eq!(cli.inspect("{{.State.ExitCode}}"), "23");
    cli.run(&["start", TASK]);
    supervisor(cli, distro);
    cli.run(&["kill", TASK]);
    assert_eq!(cli.run(&["wait", TASK]), "137");
    cli.run(&["rm", TASK]);
}

fn concurrent_exec(cli: &Client<'_>) {
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let barrier = &barrier;
        for code in 1..=8 {
            scope.spawn(move || {
                barrier.wait();
                if code == 8 {
                    let result = cli.request(&["exec", TASK, "/missing-in-batch"], None);
                    assert!(!result.status.success());
                    assert!(
                        String::from_utf8_lossy(&result.stderr).contains("missing-in-batch"),
                        "{result:?}",
                    );
                } else if code % 2 == 0 {
                    let script = format!("test -t 1 && echo tty-{code}; exit {code}");
                    let result = cli.status(&["exec", "-t", TASK, "sh", "-c", &script], code);
                    assert_eq!(result.stdout, format!("tty-{code}\r\n").as_bytes());
                } else {
                    let script = format!("echo out-{code}; echo err-{code} >&2; exit {code}");
                    let result = cli.status(&["exec", TASK, "sh", "-c", &script], code);
                    assert_eq!(result.stdout, format!("out-{code}\n").as_bytes());
                    let stderr = String::from_utf8_lossy(&result.stderr);
                    assert!(stderr.contains(&format!("err-{code}")), "{stderr}");
                }
            });
        }
    });
    assert_eq!(cli.run(&["exec", TASK, "echo", "alive"]), "alive");
}

fn compose(cli: &Client<'_>) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("compose.yaml");
    std::fs::write(
        &path,
        r#"services:
  job:
    image: alpine
    runtime: wisp
    command: sleep 120
    volumes:
      - example:/data
volumes:
  example: {}
"#,
    )
    .unwrap();
    let file = path.to_str().unwrap();
    let project = "wisp-test-runtime-compose";
    let args = ["compose", "-p", project, "-f", file];
    let compose = |command: &[&str]| cli.run(&[args.as_slice(), command].concat());
    compose(&["up", "-d", "--pull", "never"]);
    let id = compose(&["ps", "-q", "job"]);
    assert_eq!(
        cli.run(&["inspect", "-f", "{{.HostConfig.Runtime}}", &id]),
        "wisp",
    );
    compose(&["exec", "-T", "job", "sh", "-c", "echo stored >/data/value"]);
    assert_eq!(
        compose(&["exec", "-T", "job", "cat", "/data/value"]),
        "stored",
    );
    compose(&["down", "-v", "-t", "1"]);
}

fn recovery(cli: &Client<'_>, distro: &str) {
    let failed = cli.request(
        &[
            "run",
            "--runtime=wisp",
            "--rm",
            "alpine",
            "/missing-command",
        ],
        None,
    );
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("missing-command"),
        "{failed:?}",
    );
    cli.run(&[
        "run",
        "--runtime=wisp",
        "--name",
        TASK,
        "-d",
        "alpine",
        "sleep",
        "120",
    ]);
    let pid = supervisor(cli, distro);
    // Kill only the shim proven to be supervising this disposable task.
    let killed = wsl(
        distro,
        &format!(
            r#"test "$(readlink /proc/{pid}/exe)" = /usr/local/bin/containerd-shim-wisp-v2 && kill -KILL {pid}"#,
        ),
    );
    assert!(killed.status.success(), "{killed:?}");
    let deadline = Instant::now() + Duration::from_secs(15);
    while cli.inspect("{{.State.Running}}") == "true" {
        assert!(
            Instant::now() < deadline,
            "containerd failed to reap lost task",
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    cli.run(&["rm", TASK]);
    cli.run(&[
        "run",
        "--runtime=wisp",
        "--name",
        TASK,
        "-d",
        "alpine",
        "sleep",
        "120",
    ]);
    cli.run(&["rm", "-f", TASK]);
}

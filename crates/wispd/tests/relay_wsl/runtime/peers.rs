use tokio::task::block_in_place;
use wisp_agent_proto::task::{TaskRequest, TaskResult};
use wisp_ipc::Method;

use super::{Client, TASK, wsl};

// Publish only on the disposable engine's private loopback. Each listener
// identifies itself so a successful connection to the wrong service fails.
fn start(cli: &Client<'_>) {
    cli.run(&[
        "run",
        "-d",
        "--init",
        "--pull=never",
        "--name",
        TASK,
        "-p",
        "127.0.0.1:18181:18181",
        "-p",
        "127.0.0.1:18182:18182",
        "alpine",
        "sh",
        "-ec",
        r#"
        cat >/tmp/reply <<'SH'
#!/bin/sh
cr=$(printf '\r')
while IFS= read -r line && [ "$line" != "$cr" ]; do :; done
printf 'HTTP/1.0 200 OK\r\nContent-Length: %s\r\n\r\n%s' "${#port}" "$port"
SH
        chmod +x /tmp/reply
        for port in 18181 18182; do
            export port
            nc -n -lk -p "$port" -e /tmp/reply &
        done
        wait
        "#,
    ]);
    let ready = r#"
        for p in 18181 18182; do
            for i in 1 2 3 4 5; do
                reply=$(wget -T 2 -qO- "http://127.0.0.1:$p/") && break
                sleep 0.1
            done
            test "$reply" = "$p"
        done
    "#;
    cli.run(&["exec", TASK, "sh", "-ec", ready]);
}

pub(super) fn check_reserve(distro: &str, expected: usize) {
    let inspect = r#"
        set -eu
        pid=$(pidof wisp-agent)
        ns=$(readlink /proc/$pid/ns/net)
        test "$(readlink /proc/self/ns/net)" != "$ns"
        test "$(readlink /proc/$(pidof dockerd)/ns/net)" = "$ns"
        ls -l /proc/$pid/fd | grep -c ' -> net:\[' || true
    "#;
    let result = block_in_place(|| wsl(distro, inspect));
    assert!(result.status.success(), "agent network state: {result:?}");
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).trim(),
        expected.to_string(),
    );
}

pub(super) async fn check(
    cli: &Client<'_>,
    client: &wisp_ipc::Client,
    distro: &str,
    image: &str,
    invoke: impl AsyncFn(TaskRequest) -> TaskResult,
) {
    check_reserve(distro, 0);
    block_in_place(|| start(cli));
    let peer = |port: u16, bridge: bool, fresh, prepared| TaskRequest::RunPeer {
        image: image.into(),
        argv: vec![
            "/bin/sh".into(),
            "-ec".into(),
            r#"
            test "$WISP_PEER" = "192.0.2.1:$1"
            test "$(grep -c 'eth0:' /proc/net/dev)" = "$2"
            awk '$2 == "00000000" { exit 1 }' /proc/net/route
            if wget -T 2 -qO- "http://192.0.2.1:$3/"; then exit 31; fi
            if wget -T 2 -qO- "http://127.0.0.1:$1/"; then exit 32; fi
            exec wget -T 2 -qO- "http://$WISP_PEER/"
            "#
            .into(),
            "peer".into(),
            port.to_string(),
            u8::from(bridge).to_string(),
            if port == 18181 { "18182" } else { "18181" }.into(),
        ],
        prepared,
        port,
        bridge,
        fresh,
    };
    // Swap ports when taking the first replacement networks.
    for (fresh, a, b) in [
        (true, 18181, 18182),
        (false, 18181, 18182),
        (false, 18182, 18181),
    ] {
        let (local, bridge) = tokio::join!(
            invoke(peer(a, false, fresh, true)),
            invoke(peer(b, true, fresh, true)),
        );
        for (port, result) in [(a, local), (b, bridge)] {
            assert_eq!(result.code, 0, "peer {port}, fresh={fresh}: {result:?}");
            assert_eq!(result.stdout, port.to_string().as_bytes());
        }
        // One loopback namespace plus both ends of a private bridge.
        check_reserve(distro, if fresh { 0 } else { 3 });
    }
    let offline = invoke(TaskRequest::RunPrepared {
        image: image.into(),
        argv: vec![
            "/bin/sh".into(),
            "-ec".into(),
            r#"
            test -z "${WISP_PEER+x}"
            if wget -T 2 -qO- http://192.0.2.1:18181/; then exit 33; fi
            "#
            .into(),
        ],
    })
    .await;
    assert_eq!(offline.code, 0);
    assert_eq!(invoke(TaskRequest::Prune {}).await, TaskResult::default());
    check_reserve(distro, 0);
    let miss = client
        .request(Method::FastTask(peer(18181, true, false, true)))
        .await
        .unwrap_err();
    assert!(miss.to_string().contains("not prepared"), "{miss}");
    let cold = invoke(peer(18181, true, false, false)).await;
    assert_eq!(cold.code, 0);
    assert_eq!(cold.stdout, b"18181");
    check_reserve(distro, 2);
    block_in_place(|| cli.run(&["rm", "-f", TASK]));
}

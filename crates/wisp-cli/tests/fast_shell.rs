//! Exercise the public PowerShell commands and real resident client against
//! private fixtures. No registered distro, running Docker or WSL is required.
#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::NamedPipeServer,
    sync::mpsc,
    time::timeout,
};
use wisp_agent_proto::task::{TaskRequest, TaskResult};
use wisp_engine::relay::http::{parse_request, read_body, read_head};
use wisp_ipc::{
    Endpoint, ErrorPayload, EventBus, Handler, Instance, Method, PeerInfo, Reply, Server,
    docker_pipe::DockerPipeListener,
};
use wisp_platform::wsl::KillOnCloseJob;

struct Control(mpsc::UnboundedSender<&'static str>);

impl Handler for Control {
    async fn handle(&self, method: Method) -> Result<Reply, ErrorPayload> {
        self.0.send(method.name()).unwrap();
        if let Method::FastTask(task) = method {
            assert_eq!(
                task,
                TaskRequest::RunPeer {
                    image: format!("sha256:{}", "a".repeat(64)),
                    argv: vec!["/bin/echo".into(), "--peer".into(), "90".into()],
                    prepared: true,
                    port: 5432,
                    bridge: true,
                    fresh: true,
                },
            );
            return Ok(Reply::FastTask(TaskResult {
                stdout: b"peer-ok\n".to_vec(),
                ..TaskResult::default()
            }));
        }
        Ok(Reply::Ok)
    }
}

async fn request(pipe: &mut BufReader<NamedPipeServer>, method: &str, path: &str) {
    let head = read_head(pipe).await.unwrap().unwrap();
    let request = parse_request(&head).unwrap();
    assert_eq!(request.method, method);
    assert_eq!(request.target, format!("/v1.52{path}"));
    read_body(request.framing().unwrap(), pipe, 4096)
        .await
        .unwrap();
}

async fn answer(pipe: &mut BufReader<NamedPipeServer>, status: u16, body: serde_json::Value) {
    let body = body.to_string();
    let answer = format!(
        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    pipe.get_mut().write_all(answer.as_bytes()).await.unwrap();
}

async fn listing(pipe: &mut BufReader<NamedPipeServer>, id: &str) {
    request(pipe, "GET", "/containers/json?all=1").await;
    answer(
        pipe,
        200,
        serde_json::json!([{"Id": format!("{id}abcdef")}]),
    )
    .await;
}

async fn docker_requests(mut listener: DockerPipeListener) {
    let mut pipe = BufReader::new(listener.accept().await.unwrap());
    listing(&mut pipe, "123456789abc").await;
    let id = "a".repeat(64);
    request(&mut pipe, "POST", "/containers/app/exec").await;
    answer(&mut pipe, 201, serde_json::json!({"Id":id})).await;
    request(&mut pipe, "POST", &format!("/exec/{id}/start")).await;
    pipe.get_mut()
        .write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
        )
        .await
        .unwrap();
    let mut input = Vec::new();
    pipe.read_to_end(&mut input).await.unwrap();
    assert_eq!(input.len(), 4 * 1024 * 1024);
    for (channel, bytes) in [(1, input.as_slice()), (2, &b"\0\xff\r\n"[..])] {
        let stream = pipe.get_mut();
        stream.write_all(&[channel, 0, 0, 0]).await.unwrap();
        stream.write_u32(bytes.len() as u32).await.unwrap();
        stream.write_all(bytes).await.unwrap();
    }
    pipe.get_mut().flush().await.unwrap();
    drop(pipe);
    let mut pipe = BufReader::new(listener.accept().await.unwrap());
    request(&mut pipe, "GET", &format!("/exec/{id}/json")).await;
    answer(
        &mut pipe,
        200,
        serde_json::json!({"Running":false,"ExitCode":23}),
    )
    .await;
    listing(&mut pipe, "abcdef012345").await;
    assert!(read_head(&mut pipe).await.unwrap().is_none());
}

fn shell(dir: &Path, id: &str) -> Command {
    let home = dir.join("home with spaces");
    let resources = dir.join("dist");
    let exe = dir.join("wisp.exe");
    fs::create_dir_all(home.join("config")).unwrap();
    fs::create_dir_all(home.join("docker")).unwrap();
    fs::create_dir_all(resources.join("bin")).unwrap();
    // If the fake control endpoint is unavailable the launcher cannot start
    // a real daemon from this location.
    fs::copy(env!("CARGO_BIN_EXE_wisp"), exe).unwrap();
    fs::write(dir.join("wispd.exe"), b"fixture").unwrap();
    fs::write(dir.join("invalid.exe"), b"fixture").unwrap();
    fs::write(dir.join("bundle.tar.gz"), b"fixture").unwrap();
    fs::write(resources.join("bin/docker.exe"), b"fixture").unwrap();
    fs::write(home.join("config/config.toml"), "").unwrap();
    let client = serde_json::json!({"cliPluginsExtraDirs": [resources.join("cli-plugins")]});
    fs::write(home.join("docker/config.json"), client.to_string()).unwrap();
    let profile = serde_json::json!({
        "root": home, "id": id, "resources": resources,
        "runtime": "wisp-crun", "firewall": "nftables", "egress": false,
    });
    fs::write(home.join("fast-profile.json"), profile.to_string()).unwrap();
    fs::write(
        dir.join("Wisp.Fast.psm1"),
        include_bytes!("../src/fast/Wisp.Fast.psm1"),
    )
    .unwrap();

    let mut command = Command::new("pwsh.exe");
    command
        .current_dir(dir)
        .env("WISP_HOME", &home)
        .env("DOCKER_CONTEXT", "unrelated-fixture")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(r#"
            $ErrorActionPreference = 'Stop'
            Import-Module .\Wisp.Fast.psm1
            & (Get-Module Wisp.Fast) {
                $malformed = @{
                    '57465032' = 'header'
                    '5746503100' = '' # EndOfStreamException is localized.
                    '57465031FFFFFFFF0000000000000000' = 'status or size'
                    '57465031000000000000800001000000' = 'status or size' # 8 MiB + 1
                    '5746503100000000FFFFFFFF01000000' = 'status or size' # 32-bit sum would wrap
                    '57465031000000000200000000000000FF' = 'truncated'
                    '57465031000000000100000001000000FF' = 'truncated'
                }
                foreach ($case in $malformed.GetEnumerator()) {
                    $stream = [IO.MemoryStream]::new([Convert]::FromHexString($case.Key))
                    $failed = $false
                    try { $null = Read-WispFastPipeReply $stream }
                    catch { $failed = $_.Exception.Message -like "*outcome unknown*$($case.Value)*" }
                    finally { $stream.Dispose() }
                    if (!$failed) { throw "invalid response handling for $($case.Key)" }
                }
            }
            $failed = $false
            try {
                Start-WispFast -Wisp .\invalid.exe -Bundle .\bundle.tar.gz -Resources .\dist -ProfileDirectory $env:WISP_HOME
            }
            catch { $failed = $true }
            if (!$failed) { throw 'invalid executable unexpectedly started' }
            $failed = $false
            try {
                Start-WispFast -Wisp .\wisp.exe -Bundle .\bundle.tar.gz -Resources .\dist -ProfileDirectory $env:WISP_HOME -EphemeralStorageMiB 832
            }
            catch { $failed = $_.Exception.Message -like '*original -EphemeralStorageMiB*' }
            if (!$failed) { throw 'legacy profile accepted a disposable store' }
            Start-WispFast -Wisp .\wisp.exe -Bundle .\bundle.tar.gz -Resources .\dist -ProfileDirectory $env:WISP_HOME
            try {
                & (Get-Module Wisp.Fast) {
                    if (!$script:FastProfile.BinaryPipe) { throw 'binary replies were not negotiated' }
                    $script:FastProfile.BinaryPipe = $false
                    $r = Invoke-WispFastPipe -InputBytes ([byte[]]::new(0)) -Command @('exec','-it','app','cat')
                    if ($r.ExitCode -ne 125 -or $r.Stderr.Length -eq 0) { throw 'legacy empty pipe' }
                    $script:FastProfile.BinaryPipe = $true
                }
                $image = 'sha256:' + ('a' * 64)
                $peer = Invoke-WispFast task run --bridge --peer 5432 --fresh-network --prepared $image '--' /bin/echo '--peer' 90
                if ($LASTEXITCODE -ne 0 -or $peer -cne 'peer-ok') { throw 'prepared peer task' }
                if ((Invoke-WispFast ps -aq) -cne '123456789abc') { throw 'first listing' }
                $r = Invoke-WispFastPipe -InputBytes ([byte[]](0, 10, 255)) -Command @('exec','-it','app','cat')
                if ($r.ExitCode -ne 125 -or $r.Stderr.Length -eq 0) { throw 'binary framing' }
                $payload = [byte[]]::new(4MB)
                [Random]::new(123).NextBytes($payload)
                $digest = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($payload))
                $r = Invoke-WispFastPipe -InputBytes $payload -Command @('exec','-i','app','cat')
                if ($LASTEXITCODE -ne 23 -or $r.ExitCode -ne 23) { throw 'binary exit status' }
                if ($r.Stdout -isnot [byte[]] -or $r.Stderr -isnot [byte[]]) { throw 'binary types' }
                if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($r.Stdout)) -cne $digest) { throw 'binary stdout' }
                if ([Convert]::ToHexString($r.Stderr) -cne '00FF0D0A') { throw 'binary stderr' }
                if ((Invoke-WispFast ps -aq) -cne 'abcdef012345') { throw 'second listing' }
                if ($LASTEXITCODE -ne 0) { throw 'stale process status' }
            }
            finally { Stop-WispFast }
            if ($env:DOCKER_CONTEXT -cne 'unrelated-fixture') { throw 'context changed' }
            'done'
        "#)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
#[ignore = "requires PowerShell 7.2 or newer"]
fn installed_module_selects_a_separate_persistent_home_and_sibling_payload() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bin = root.join("Wisp/bin");
    fs::create_dir_all(bin.join("cli-plugins")).unwrap();
    fs::write(
        bin.join("Wisp.Fast.psm1"),
        include_bytes!("../src/fast/Wisp.Fast.psm1"),
    )
    .unwrap();
    for leaf in [
        "wisp.exe",
        "wispd.exe",
        "wisp-fast.tar.gz",
        "wisp-fast.vhdx",
        "docker.exe",
        "cli-plugins/docker-buildx.exe",
        "cli-plugins/docker-compose.exe",
    ] {
        fs::write(bin.join(leaf), []).unwrap();
    }
    // Intercept the process launch after real path resolution and marker
    // creation. A malformed installation must fail before this boundary.
    let output = Command::new("pwsh.exe")
        .current_dir(root)
        .env("LOCALAPPDATA", root)
        .env("WISP_HOME", root.join("ignored"))
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(r#"
            $ErrorActionPreference = 'Stop'
            Import-Module .\Wisp\bin\Wisp.Fast.psm1
            & (Get-Module Wisp.Fast) {
                function script:New-WispFastProcess {
                    $script:captured = $script:FastProfile
                    throw 'fixture intercepted'
                }
            }
            $bin = (Get-Item .\Wisp\bin).FullName
            $homeDir = Join-Path $env:LOCALAPPDATA Wisp-Fast-Installed
            try { Start-WispFast -FastDisk; throw 'incomplete installation accepted' }
            catch { if ($_.Exception.Message -notlike 'Missing installed Fast files*') { throw } }
            if (Test-Path -LiteralPath $homeDir) { throw 'incomplete install created a profile' }
            [IO.File]::WriteAllText((Join-Path $bin 'wisp-fast.vhdx.sha256'), 'test')
            try { Start-WispFast -FastDisk; throw 'unexpected start' }
            catch { if ($_.Exception.Message -cne 'fixture intercepted') { throw } }
            $cap = & (Get-Module Wisp.Fast) { $script:captured }
            if ($cap.Exe -ne (Join-Path $bin wisp.exe) -or
                $cap.Env.WISP_RESOURCES -ne $bin -or
                $cap.Env.WISP_DISTRO_BUNDLE -ne (Join-Path $bin wisp-fast.tar.gz) -or
                $cap.Env.WISP_FAST_DISK -ne '1' -or $cap.Env.WISP_FAST_EPHEMERAL_MIB -ne '0' -or
                $cap.Env.WISP_HOME -ne $homeDir) { throw 'wrong launch settings' }
            $profile = Get-Content -Raw (Join-Path $homeDir fast-profile.json) | ConvertFrom-Json
            if (!$profile.fastDisk -or $profile.egress -or $profile.resources -ne $bin -or
                $profile.runtime -cne 'wisp-crun' -or $profile.ephemeralStorageMiB) { throw 'wrong marker' }
            if (Test-Path (Join-Path $env:LOCALAPPDATA Wisp-Fast-Disk)) { throw 'source profile used' }
        "#)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "installed module failed: {output:?}",
    );
}

#[tokio::test]
#[ignore = "requires PowerShell 7.2 or newer"]
async fn public_module_keeps_one_client_across_text_and_binary_requests() {
    let dir = tempfile::tempdir().unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let id = format!("{:032x}", (stamp << 32) | u128::from(std::process::id()));
    let name = format!("wisp-test-fast-{id}");
    let command = shell(dir.path(), &id);
    let endpoint = Endpoint::named(&format!("{name}-control")).unwrap();
    let Instance::Primary(listener) = wisp_ipc::acquire(&endpoint, PeerInfo::new("mock"))
        .await
        .unwrap()
    else {
        panic!("busy control fixture");
    };
    let docker = DockerPipeListener::bind(&format!("{name}-docker")).unwrap();
    let (tx, mut calls) = mpsc::unbounded_channel();
    let service = Server::new(listener, Control(tx), EventBus::new()).run(async {
        for method in ["start_engine", "fast_task", "stop_engine", "shutdown"] {
            assert_eq!(calls.recv().await, Some(method));
        }
    });
    let (child, job) = KillOnCloseJob::spawn(command).unwrap();
    let output = tokio::task::spawn_blocking(move || child.wait_with_output());
    let shell = async {
        let output = output.await.unwrap().unwrap();
        // Report shell startup errors even when neither fixture saw a call.
        assert!(output.status.success(), "shell failed: {output:?}");
        output
    };
    let result = timeout(Duration::from_secs(30), async {
        tokio::join!(shell, service, docker_requests(docker)).0
    })
    .await;
    drop(job);
    let output = result.unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "done");
}

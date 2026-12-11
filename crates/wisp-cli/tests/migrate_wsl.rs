//! GH-57 end to end: `wisp migrate` copies images and volumes from a second Wisp engine that
//! stands in for Docker Desktop's (both speak the Docker API), into a test Wisp engine.

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;
use wisp_ipc::{Client, Endpoint, PeerInfo};

const TARBALL_ENV: &str = "WISP_TEST_DISTRO_TARBALL";
const CONFIG: &str = "[resources]\nmemory_max = \"1GiB\"\n\n[docker]\nmanage_context = false\n";
const IMAGES: [&str; 3] = ["alpine:3.21", "busybox:1.37", "hello-world:latest"];
const DATA_VOLUME: &str = "wisp-test-mig-data";
const PERM_VOLUME: &str = "wisp-test-mig-perm";
const BUSY_VOLUME: &str = "wisp-test-mig-busy";
const BIG_VOLUME: &str = "wisp-test-mig-big";
const BIG_IMAGE: &str = "wisp-test-mig-big:latest";
/// Directory sizes are left out: ext4 sizes a directory by how its entries were added.
const CHECKSUM_SCRIPT: &str = "cd /v && find . -exec stat -c '%n %F %a %u:%g %N' {} + | sort \
                               && find . -type f -exec sha256sum {} + | sort";

/// One wispd with its own home, control endpoint, Docker pipe and `wisp-test-mig-*` distro.
struct Instance {
    home: tempfile::TempDir,
    endpoint_name: String,
    pipe: String,
    distro: String,
    child: Child,
}

impl Instance {
    fn spawn(role: &str, suffix: &str, tarball: &Path, docker_config: &Path) -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("config")).unwrap();
        std::fs::write(home.path().join("config/config.toml"), CONFIG).unwrap();
        let endpoint_name = format!("wisp-test-mig-{role}-ipc-{suffix}");
        let pipe = format!("wisp-test-mig-{role}-{suffix}");
        let distro = format!("wisp-test-mig-{role}-{suffix}");
        let child = Command::new(wispd())
            .args(["--endpoint", &endpoint_name])
            .env("WISP_HOME", home.path())
            .env("WISP_DISTRO", &distro)
            .env("WISP_DISTRO_BUNDLE", tarball)
            .env("WISP_DOCKER_PIPE", &pipe)
            .env("DOCKER_CONFIG", docker_config)
            .env("WISP_LOG", "info,wisp_agent=warn")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            home,
            endpoint_name,
            pipe,
            distro,
            child,
        }
    }

    fn host(&self) -> String {
        format!("npipe:////./pipe/{}", self.pipe)
    }

    async fn client(&self) -> Client {
        let endpoint = Endpoint::named(&self.endpoint_name).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match Client::connect(&endpoint, PeerInfo::new("test")).await {
                Ok(client) => return client,
                Err(e) => assert!(Instant::now() < deadline, "wispd did not come up: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn stop(&mut self) {
        if let Ok(client) = Client::connect(
            &Endpoint::named(&self.endpoint_name).unwrap(),
            PeerInfo::new("test"),
        )
        .await
        {
            let _ = tokio::time::timeout(Duration::from_secs(60), client.shutdown()).await;
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let listed = Command::new("wsl.exe")
            .args(["--list", "--quiet"])
            .env("WSL_UTF8", "1")
            .output()
            .unwrap();
        let names = wisp_platform::wsl::decode_output(&listed.stdout);
        if wisp_platform::wsl::parse_distro_list(&names).contains(&self.distro) {
            let _ = Command::new("wsl.exe")
                .args(["--unregister", &self.distro])
                .stdout(Stdio::null())
                .status();
            eprintln!("unregistered {}", self.distro);
        }
    }
}

fn wispd() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_wisp")).with_file_name("wispd.exe");
    assert!(
        path.exists(),
        "{} is missing; run `cargo build -p wispd` first",
        path.display(),
    );
    path
}

fn dist() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist")
}

fn wait(child: Child, limit: Duration) -> Output {
    let id = child.id();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait_with_output());
    });
    match finished.recv_timeout(limit) {
        Ok(output) => output.unwrap(),
        Err(_) => {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &id.to_string()])
                .status();
            panic!("a command did not finish within {limit:?}");
        }
    }
}

struct Docker<'a> {
    host: String,
    config: &'a Path,
}

impl Docker<'_> {
    fn run(&self, args: &[&str]) -> String {
        let child = Command::new(dist().join("bin/docker.exe"))
            .args(args)
            .env("DOCKER_HOST", &self.host)
            .env("DOCKER_CONFIG", self.config)
            .env_remove("DOCKER_CONTEXT")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = wait(child, Duration::from_secs(600));
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "docker {args:?} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        stdout
    }

    fn sh(&self, volume: &str, script: &str) -> String {
        self.run(&[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &format!("{volume}:/v"),
            "alpine:3.21",
            "sh",
            "-c",
            script,
        ])
    }

    fn checksums(&self, volume: &str) -> String {
        self.sh(volume, CHECKSUM_SCRIPT)
    }

    fn image_ids(&self) -> BTreeSet<String> {
        self.run(&[
            "image",
            "ls",
            "--no-trunc",
            "--format",
            "{{.ID}} {{.Repository}}:{{.Tag}}",
        ])
        .lines()
        .map(str::to_owned)
        .collect()
    }

    fn lines(&self, args: &[&str]) -> BTreeSet<String> {
        self.run(args).lines().map(str::to_owned).collect()
    }

    fn helpers_left(&self) -> String {
        let containers = self.run(&[
            "ps",
            "-a",
            "--filter",
            "label=dev.wisp.migration",
            "--format",
            "{{.ID}}",
        ]);
        let images = self.run(&[
            "image",
            "ls",
            "--filter",
            "label=dev.wisp.migration",
            "--format",
            "{{.ID}}",
        ]);
        format!("{containers}{images}").trim().to_owned()
    }
}

struct Wisp<'a> {
    target: &'a Instance,
    source_host: String,
    docker_config: &'a Path,
    fixtures: PathBuf,
}

impl Wisp<'_> {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wisp"));
        cmd.arg("migrate")
            .args(["--from", &self.source_host])
            .arg("--desktop-settings")
            .arg(self.fixtures.join("settings-4.26.1.json"))
            .arg("--daemon-json")
            .arg(self.fixtures.join("daemon-owner.json"))
            .args(args)
            .env("WISP_HOME", self.target.home.path())
            .env("WISP_IPC_ENDPOINT", &self.target.endpoint_name)
            .env("WISP_DOCKER_PIPE", &self.target.pipe)
            .env("WISP_DISTRO", &self.target.distro)
            .env("DOCKER_CONFIG", self.docker_config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let output = wait(
            self.command(&full).spawn().unwrap(),
            Duration::from_secs(900),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "wisp migrate {args:?} failed ({:?}): {stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        serde_json::from_str(&stdout).unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        let output = wait(
            self.command(args).spawn().unwrap(),
            Duration::from_secs(900),
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "wisp migrate {args:?} failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        stdout
    }
}

fn mb_per_s(totals: &Value) -> f64 {
    let bytes = totals["bytes"].as_f64().unwrap();
    let seconds = totals["elapsed"].as_f64().unwrap();
    bytes / 1e6 / seconds.max(1e-9)
}

fn seed(source: &Docker) {
    for image in IMAGES {
        source.run(&["pull", "-q", image]);
    }
    let context = tempfile::tempdir().unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        "FROM alpine:3.21\nRUN head -c 268435456 /dev/urandom > /blob\n",
    )
    .unwrap();
    source.run(&[
        "build",
        "-q",
        "-t",
        BIG_IMAGE,
        context.path().to_str().unwrap(),
    ]);
    source.run(&[
        "volume",
        "create",
        "--label",
        "com.docker.compose.project=demo",
        "--label",
        "a=b",
        DATA_VOLUME,
    ]);
    source.sh(
        DATA_VOLUME,
        "head -c 67108864 /dev/urandom > /v/blob.bin && mkdir -p /v/many && \
         for i in $(seq 1 500); do echo $i > /v/many/f$i.txt; done && \
         ln -s blob.bin /v/link && ln /v/many/f1.txt /v/hardlink && echo ok",
    );
    source.sh(
        PERM_VOLUME,
        "chown 999:999 /v && chmod 0700 /v && printf '#!/bin/sh\\necho hi\\n' > /v/setuid && \
         chmod 4755 /v/setuid && echo secret > /v/private && chown 1000:1001 /v/private && \
         chmod 0600 /v/private && mkdir /v/sticky && chmod 1777 /v/sticky && echo ok",
    );
    source.run(&[
        "run",
        "-d",
        "--name",
        "wisp-test-mig-busy",
        "-v",
        &format!("{BUSY_VOLUME}:/data"),
        "alpine:3.21",
        "sleep",
        "3600",
    ]);
    source.run(&[
        "create",
        "--name",
        "wisp-test-mig-web",
        "--label",
        "com.docker.compose.project=demo",
        "--label",
        "com.docker.compose.project.working_dir=C:\\src\\demo",
        "busybox:1.37",
        "true",
    ]);
}

fn source_snapshot(
    source: &Docker,
) -> (
    BTreeSet<String>,
    BTreeSet<String>,
    BTreeSet<String>,
    Vec<String>,
) {
    (
        source.image_ids(),
        source.lines(&["volume", "ls", "--format", "{{.Name}}"]),
        source.lines(&["ps", "-a", "--format", "{{.ID}} {{.Names}} {{.State}}"]),
        [DATA_VOLUME, PERM_VOLUME]
            .into_iter()
            .map(|v| source.checksums(v))
            .collect(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, wispd built, dist/bin/docker.exe and network access"]
async fn migrate_between_two_test_engines() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV).map(PathBuf::from) else {
        eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
        return;
    };
    let suffix = format!(
        "{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos(),
    );
    let docker_config = tempfile::tempdir().unwrap();
    let plugins = docker_config.path().join("cli-plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::copy(
        dist().join("cli-plugins/docker-buildx.exe"),
        plugins.join("docker-buildx.exe"),
    )
    .unwrap();
    let mut source = Instance::spawn("src", &suffix, &tarball, docker_config.path());
    let mut target = Instance::spawn("dst", &suffix, &tarball, docker_config.path());
    source.client().await;
    target.client().await;
    let src = Docker {
        host: source.host(),
        config: docker_config.path(),
    };
    let dst = Docker {
        host: target.host(),
        config: docker_config.path(),
    };
    let started = Instant::now();
    seed(&src);
    eprintln!("seeded the source in {:?}", started.elapsed());
    let before = source_snapshot(&src);

    let wisp = Wisp {
        target: &target,
        source_host: source.host(),
        docker_config: docker_config.path(),
        fixtures: Path::new(env!("CARGO_MANIFEST_DIR")).join("../wisp-migrate/fixtures"),
    };

    let plan = wisp.json(&["--dry-run"]);
    let actions: Vec<(String, String)> = plan["plan"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["volume"]["name"].as_str().unwrap().to_owned(),
                v["action"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(
        actions.contains(&(DATA_VOLUME.to_owned(), "copy".to_owned())),
        "{actions:?}"
    );
    assert!(
        actions.contains(&(BUSY_VOLUME.to_owned(), "skip".to_owned())),
        "{actions:?}"
    );
    assert_eq!(plan["plan"]["images"].as_array().unwrap().len(), 4);
    assert_eq!(plan["plan"]["compose_projects"][0]["name"], "demo");
    eprintln!("dry run:\n{}", wisp.text(&["--dry-run"]));

    let volumes_only = wisp.json(&["--yes", "--no-images", "--no-settings"]);
    assert_eq!(
        volumes_only["report"]["volumes"]["items"], 2,
        "{volumes_only:#}"
    );
    assert_eq!(volumes_only["report"]["images"]["items"], 0);
    eprintln!(
        "volumes onto an empty engine: {:.1} MB/s",
        mb_per_s(&volumes_only["report"]["volumes"]),
    );

    let full = wisp.json(&["--yes"]);
    assert_eq!(full["report"]["images"]["items"], 4, "{full:#}");
    assert_eq!(full["report"]["volumes"]["items"], 0, "{full:#}");
    assert_eq!(
        full["settings_changed"],
        serde_json::json!(["docker.daemon.builder"])
    );
    eprintln!(
        "images: {} bytes, {:.1} MB/s",
        full["report"]["images"]["bytes"],
        mb_per_s(&full["report"]["images"]),
    );

    assert_eq!(dst.image_ids(), src.image_ids(), "image IDs and tags match");
    for volume in [DATA_VOLUME, PERM_VOLUME] {
        assert_eq!(dst.checksums(volume), src.checksums(volume), "{volume}");
    }
    let root = dst.sh(PERM_VOLUME, "stat -c '%a %u:%g' /v");
    assert_eq!(
        root.trim(),
        "700 999:999",
        "the volume root keeps its owner and mode"
    );
    let labels = dst.run(&[
        "volume",
        "inspect",
        "--format",
        "{{json .Labels}}",
        DATA_VOLUME,
    ]);
    assert!(
        labels.contains("\"a\":\"b\"") && labels.contains("demo"),
        "{labels}"
    );
    assert!(
        dst.run(&["run", "--rm", "hello-world"])
            .contains("Hello from Docker!")
    );
    let config = std::fs::read_to_string(target.home.path().join("config/config.toml")).unwrap();
    assert!(config.contains("defaultKeepStorage = \"20GB\""), "{config}");

    let again = wisp.json(&["--dry-run"]);
    for image in again["plan"]["images"].as_array().unwrap() {
        assert_eq!(image["action"], "skip", "{image}");
    }
    for volume in again["plan"]["volumes"].as_array().unwrap() {
        assert_eq!(volume["action"], "skip", "{volume}");
    }

    src.sh(
        BIG_VOLUME,
        "head -c 402653184 /dev/urandom > /v/big.bin && echo ok",
    );
    let mut interrupted = wisp
        .command(&[
            "--yes",
            "--volume",
            BIG_VOLUME,
            "--no-images",
            "--no-settings",
        ])
        .spawn()
        .unwrap();
    let state_path = target.home.path().join("data/migration/state.json");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let state = std::fs::read_to_string(&state_path).unwrap_or_default();
        if state.contains(BIG_VOLUME) {
            break;
        }
        assert!(Instant::now() < deadline, "the big volume never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &interrupted.id().to_string()])
        .status();
    let _ = interrupted.wait();
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    eprintln!("state after the kill: {}", state["volumes"][BIG_VOLUME]);
    assert_eq!(state["volumes"][BIG_VOLUME]["status"], "in_progress");

    let resumed = wisp.json(&[
        "--yes",
        "--volume",
        BIG_VOLUME,
        "--no-images",
        "--no-settings",
    ]);
    assert_eq!(resumed["report"]["volumes"]["items"], 1, "{resumed:#}");
    assert!(
        resumed["report"]["removed_leftovers"].as_u64().unwrap() >= 1,
        "{resumed:#}"
    );
    eprintln!(
        "resumed {BIG_VOLUME}: {:.1} MB/s",
        mb_per_s(&resumed["report"]["volumes"]),
    );
    assert_eq!(dst.checksums(BIG_VOLUME), src.checksums(BIG_VOLUME));
    assert_eq!(
        dst.lines(&["volume", "ls", "-q"])
            .iter()
            .filter(|v| v.as_str() == BIG_VOLUME)
            .count(),
        1,
    );
    assert_eq!(src.helpers_left(), "", "no helpers left on the source");
    assert_eq!(dst.helpers_left(), "", "no helpers left on the target");

    src.run(&["volume", "rm", BIG_VOLUME]);
    let after = source_snapshot(&src);
    assert_eq!(after, before, "the source engine is unchanged");

    src.run(&["rm", "-f", "wisp-test-mig-busy", "wisp-test-mig-web"]);
    source.stop().await;
    target.stop().await;
}

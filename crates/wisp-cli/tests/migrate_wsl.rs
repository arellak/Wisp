//! GH-57 end to end: `wisp migrate` copies images and volumes from a second Wisp engine that
//! stands in for Docker Desktop's (both speak the Docker API), into a test Wisp engine.
//! GH-95: the source's image, volume and container lists stay byte-identical, also when its
//! only image declares a `VOLUME` (TC-1) and when it has no image at all (TC-3).

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::{
    collections::{BTreeMap, BTreeSet},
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
const NO_IMAGE_VOLUME: &str = "wisp-test-mig-tc3";
const VOLUME_IMAGE_VOLUME: &str = "wisp-test-mig-tc1";
const VOLUME_IMAGE: &str = "wisp-test-mig-volimg:latest";
const CONTRACT_CONTAINER: &str = "wisp-test-mig-contract";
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

    /// `docker image ls`, `volume ls` and `ps -a` in formats without relative times, so two
    /// snapshots of an unchanged engine are byte-identical.
    fn lists(&self) -> String {
        [
            self.run(&[
                "image",
                "ls",
                "-a",
                "--no-trunc",
                "--digests",
                "--format",
                "{{.ID}} {{.Repository}}:{{.Tag}} {{.Digest}} {{.Size}}",
            ]),
            self.run(&[
                "volume",
                "ls",
                "--format",
                "{{.Driver}} {{.Name}} {{.Scope}}",
            ]),
            self.run(&[
                "ps",
                "-a",
                "--no-trunc",
                "--format",
                "{{.ID}} {{.Names}} {{.Image}} {{.State}} {{.Mounts}}",
            ]),
        ]
        .join("---\n")
    }

    fn volume_names(&self) -> BTreeSet<String> {
        self.lines(&["volume", "ls", "-q"])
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

/// A source and a target engine. Fields drop in order: the engines go before their config.
struct Pair {
    source: Instance,
    target: Instance,
    docker_config: tempfile::TempDir,
}

impl Pair {
    async fn start() -> Option<Self> {
        let Some(tarball) = std::env::var_os(TARBALL_ENV).map(PathBuf::from) else {
            eprintln!("skipped: set {TARBALL_ENV} to a tarball from `cargo xtask build-distro`");
            return None;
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
        let source = Instance::spawn("src", &suffix, &tarball, docker_config.path());
        let target = Instance::spawn("dst", &suffix, &tarball, docker_config.path());
        source.client().await;
        target.client().await;
        Some(Self {
            source,
            target,
            docker_config,
        })
    }

    fn src(&self) -> Docker<'_> {
        Docker {
            host: self.source.host(),
            config: self.docker_config.path(),
        }
    }

    fn dst(&self) -> Docker<'_> {
        Docker {
            host: self.target.host(),
            config: self.docker_config.path(),
        }
    }

    fn wisp(&self) -> Wisp<'_> {
        Wisp {
            target: &self.target,
            source_host: self.source.host(),
            docker_config: self.docker_config.path(),
            fixtures: Path::new(env!("CARGO_MANIFEST_DIR")).join("../wisp-migrate/fixtures"),
        }
    }

    async fn stop(&mut self) {
        self.source.stop().await;
        self.target.stop().await;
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

fn source_snapshot(source: &Docker) -> (String, Vec<String>) {
    (
        source.lists(),
        [DATA_VOLUME, PERM_VOLUME]
            .into_iter()
            .map(|v| source.checksums(v))
            .collect(),
    )
}

/// TC-3: a source without images. Its volume is skipped, and no image is added to it.
fn source_without_images(src: &Docker, wisp: &Wisp) {
    src.run(&["volume", "create", NO_IMAGE_VOLUME]);
    let before = src.lists();
    assert_eq!(src.run(&["image", "ls", "-aq"]).trim(), "");
    let plan = wisp.json(&["--dry-run", "--no-settings"]);
    let volume = plan["plan"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["volume"]["name"] == NO_IMAGE_VOLUME)
        .unwrap()
        .clone();
    assert_eq!(volume["action"], "skip", "{volume}");
    assert_eq!(volume["reason"]["kind"], "no_source_image", "{volume}");
    let run = wisp.json(&["--yes", "--no-settings", "--volume", NO_IMAGE_VOLUME]);
    assert_eq!(run["report"]["volumes"]["items"], 0, "{run:#}");
    let after = src.lists();
    assert_eq!(after, before, "TC-3: the source lists are byte-identical");
    assert_eq!(
        src.run(&["image", "ls", "-aq"]).trim(),
        "",
        "TC-3: still no image",
    );
    eprintln!("TC-3 source lists before and after:\n{after}");
    src.run(&["volume", "rm", NO_IMAGE_VOLUME]);
}

/// TC-1: the source's only image declares a `VOLUME`. First moby's own behavior that the fix
/// relies on, then a migration that leaves both engines without an anonymous volume.
fn source_with_a_volume_image(src: &Docker, dst: &Docker, wisp: &Wisp, scratch: &Path) {
    src.run(&["pull", "-q", "alpine:3.21"]);
    src.sh(
        VOLUME_IMAGE_VOLUME,
        "echo hi > /v/a && mkdir /v/d && chown 999:999 /v/d && chmod 0750 /v/d && echo ok",
    );
    let checksums = src.checksums(VOLUME_IMAGE_VOLUME);
    src.run(&["image", "rm", "alpine:3.21"]);
    let empty_tar = scratch.join("empty.tar");
    std::fs::write(&empty_tar, [0u8; 1024]).unwrap();
    src.run(&[
        "import",
        "--change",
        "VOLUME /data",
        empty_tar.to_str().unwrap(),
        VOLUME_IMAGE,
    ]);

    let volumes = src.volume_names();
    let mount = format!("type=volume,src={VOLUME_IMAGE_VOLUME},dst=/wisp-vol,readonly");
    src.run(&[
        "create",
        "--name",
        CONTRACT_CONTAINER,
        "--mount",
        &mount,
        VOLUME_IMAGE,
        "/none",
    ]);
    let with_anonymous = src.volume_names();
    assert_eq!(
        with_anonymous.len(),
        volumes.len() + 1,
        "moby creates an anonymous volume for an uncovered VOLUME: {with_anonymous:?}",
    );
    src.run(&["rm", "-v", CONTRACT_CONTAINER]);
    assert_eq!(
        src.volume_names(),
        volumes,
        "v=true removes the anonymous volume and keeps the one mounted by name",
    );
    src.run(&[
        "create",
        "--name",
        CONTRACT_CONTAINER,
        "--tmpfs",
        "/data",
        "--mount",
        &mount,
        VOLUME_IMAGE,
        "/none",
    ]);
    assert_eq!(
        src.volume_names(),
        volumes,
        "a tmpfs over the VOLUME path creates no anonymous volume",
    );
    src.run(&["rm", CONTRACT_CONTAINER]);

    let before = src.lists();
    let target_volumes = dst.volume_names();
    let started = Instant::now();
    let run = wisp.json(&[
        "--yes",
        "--no-settings",
        "--no-images",
        "--volume",
        VOLUME_IMAGE_VOLUME,
    ]);
    assert_eq!(run["report"]["volumes"]["items"], 1, "{run:#}");
    eprintln!("TC-1 migrated one volume in {:?}", started.elapsed());
    let after = src.lists();
    assert_eq!(after, before, "TC-1: the source lists are byte-identical");
    eprintln!("TC-1 source lists before and after:\n{after}");
    let mut expected = target_volumes;
    expected.insert(VOLUME_IMAGE_VOLUME.to_owned());
    assert_eq!(
        dst.volume_names(),
        expected,
        "TC-1: the target only gained the migrated volume",
    );
    assert_eq!(src.helpers_left(), "");
    assert_eq!(dst.helpers_left(), "");
    assert_eq!(dst.checksums(VOLUME_IMAGE_VOLUME), checksums);
    dst.run(&["image", "rm", "alpine:3.21"]);
    src.run(&["image", "rm", VOLUME_IMAGE]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, wispd built, dist/bin/docker.exe and network access"]
async fn migrate_between_two_test_engines() {
    let Some(mut pair) = Pair::start().await else {
        return;
    };
    let (src, dst, wisp) = (pair.src(), pair.dst(), pair.wisp());
    let target = &pair.target;
    source_without_images(&src, &wisp);
    let scratch = tempfile::tempdir().unwrap();
    source_with_a_volume_image(&src, &dst, &wisp, scratch.path());

    let started = Instant::now();
    seed(&src);
    eprintln!("seeded the source in {:?}", started.elapsed());
    let before = source_snapshot(&src);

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
        "{actions:?}",
    );
    assert!(
        actions.contains(&(BUSY_VOLUME.to_owned(), "skip".to_owned())),
        "{actions:?}",
    );
    assert_eq!(plan["plan"]["images"].as_array().unwrap().len(), 4);
    assert_eq!(plan["plan"]["compose_projects"][0]["name"], "demo");
    eprintln!("dry run:\n{}", wisp.text(&["--dry-run"]));

    let volumes_only = wisp.json(&["--yes", "--no-images", "--no-settings"]);
    assert_eq!(
        volumes_only["report"]["volumes"]["items"], 2,
        "{volumes_only:#}",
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
        serde_json::json!(["docker.daemon.builder"]),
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
        "the volume root keeps its owner and mode",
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
        "{labels}",
    );
    assert!(
        dst.run(&["run", "--rm", "hello-world"])
            .contains("Hello from Docker!"),
    );
    let config = std::fs::read_to_string(target.home.path().join("config/config.toml")).unwrap();
    assert!(config.contains("defaultKeepStorage = \"20GB\""), "{config}");

    let again = wisp.json(&["--dry-run"]);
    for image in again["plan"]["images"].as_array().unwrap() {
        assert_eq!(image["action"], "skip", "{image}");
    }
    for volume in again["plan"]["volumes"].as_array().unwrap() {
        assert_eq!(volume["action"], "skip", "{volume}");
        if [DATA_VOLUME, PERM_VOLUME, VOLUME_IMAGE_VOLUME]
            .contains(&volume["volume"]["name"].as_str().unwrap())
        {
            assert_eq!(
                volume["reason"]["kind"], "already_migrated",
                "the CreatedAt recorded at creation still matches: {volume}",
            );
        }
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
        "{resumed:#}",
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
    pair.stop().await;
}

const ANON_IMAGE: &str = "wisp-test-mig-anon:latest";
const ANON_CONTAINER: &str = "wisp-test-mig-anon";
const ANON_SCRIPT: &str = "echo gh-170 > /var/lib/postgresql/marker && echo cache > /cache/marker";

/// Two images built in the same second list in either order.
fn sorted_lines(text: &str) -> BTreeSet<String> {
    text.lines().map(str::to_owned).collect()
}

/// Destination to volume name of every volume mount of a container.
fn volume_mounts(docker: &Docker, container: &str) -> BTreeMap<String, String> {
    docker
        .run(&[
            "inspect",
            "--format",
            "{{range .Mounts}}{{.Type}} {{.Destination}} {{.Name}}\n{{end}}",
            container,
        ])
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            (parts.next()? == "volume").then_some(())?;
            Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
        })
        .collect()
}

fn assert_markers(dst: &Docker, mounts: &BTreeMap<String, String>) {
    for (destination, volume) in mounts {
        let expected = if destination == "/cache" {
            "cache"
        } else {
            "gh-170"
        };
        assert_eq!(
            dst.sh(volume, "cat /v/marker").trim(),
            expected,
            "{destination} on Wisp holds the source's data",
        );
    }
}

/// Turns the copy on the target into what a run before the fix left: a container with new,
/// empty anonymous volumes, and a record that says it is done.
fn break_copy(dst: &Docker, state_path: &Path, source_id: &str, copied: &BTreeMap<String, String>) {
    dst.run(&["rm", ANON_CONTAINER]);
    for volume in copied.values() {
        dst.run(&["volume", "rm", volume]);
    }
    let broken = dst
        .run(&[
            "create",
            "--name",
            ANON_CONTAINER,
            "--network",
            "none",
            "-v",
            "/cache",
            ANON_IMAGE,
            "sh",
            "-c",
            ANON_SCRIPT,
        ])
        .trim()
        .to_owned();
    let mut state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path).unwrap()).unwrap();
    state["containers"][source_id]["target_id"] = Value::String(broken);
    for volume in copied.values() {
        state["volumes"].as_object_mut().unwrap().remove(volume);
    }
    std::fs::write(state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
}

/// GH-170: a container whose image declares a `VOLUME` and that has a `-v /path` volume is
/// recreated with copies of both anonymous volumes; a copy made before the fix is repaired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs WSL 2, a distro tarball in WISP_TEST_DISTRO_TARBALL, wispd built, dist/bin/docker.exe and network access"]
async fn a_recreated_container_keeps_its_anonymous_volumes() {
    let Some(mut pair) = Pair::start().await else {
        return;
    };
    let (src, dst, wisp) = (pair.src(), pair.dst(), pair.wisp());
    let state_path = pair.target.home.path().join("data/migration/state.json");
    src.run(&["pull", "-q", "alpine:3.21"]);
    let context = tempfile::tempdir().unwrap();
    std::fs::write(
        context.path().join("Dockerfile"),
        "FROM alpine:3.21\nVOLUME /var/lib/postgresql\n",
    )
    .unwrap();
    src.run(&[
        "build",
        "-q",
        "-t",
        ANON_IMAGE,
        context.path().to_str().unwrap(),
    ]);
    src.run(&[
        "run",
        "--name",
        ANON_CONTAINER,
        "--network",
        "none",
        "-v",
        "/cache",
        ANON_IMAGE,
        "sh",
        "-c",
        ANON_SCRIPT,
    ]);
    let source_id = src
        .run(&["inspect", "--format", "{{.Id}}", ANON_CONTAINER])
        .trim()
        .to_owned();
    let source_mounts = volume_mounts(&src, ANON_CONTAINER);
    assert_eq!(
        source_mounts.keys().map(String::as_str).collect::<Vec<_>>(),
        ["/cache", "/var/lib/postgresql"],
    );
    assert!(
        source_mounts.values().all(|name| name.len() == 64),
        "{source_mounts:?}",
    );
    let before = sorted_lines(&src.lists());

    let select = ["--no-settings", "--container", ANON_CONTAINER];
    let plan = wisp.json(&[&["--dry-run"][..], &select].concat());
    for volume in source_mounts.values() {
        let item = plan["plan"]["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["volume"]["name"] == volume.as_str())
            .unwrap();
        assert_eq!(item["action"], "copy", "{item}");
        assert_eq!(
            item["used_by"],
            serde_json::json!([ANON_CONTAINER]),
            "{item}",
        );
    }
    let text = wisp.text(&[&["--dry-run"][..], &select].concat());
    assert!(
        text.contains(&format!("used by {ANON_CONTAINER}")),
        "{text}",
    );
    eprintln!("GH-170 dry run:\n{text}");

    let run = wisp.json(&[&["--yes"][..], &select].concat());
    assert_eq!(run["report"]["volumes"]["items"], 2, "{run:#}");
    assert!(
        run["report"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == ANON_CONTAINER && item["outcome"] == "created"),
        "{run:#}",
    );
    assert_eq!(volume_mounts(&dst, ANON_CONTAINER), source_mounts);
    assert_markers(&dst, &source_mounts);
    assert_eq!(
        sorted_lines(&src.lists()),
        before,
        "the source is unchanged",
    );
    dst.run(&["start", "-a", ANON_CONTAINER]);
    eprintln!("GH-170: {ANON_CONTAINER} on Wisp mounts {source_mounts:?} with the markers");

    break_copy(&dst, &state_path, &source_id, &source_mounts);
    let broken_mounts = volume_mounts(&dst, ANON_CONTAINER);
    let no_images = [
        "--no-settings",
        "--no-images",
        "--container",
        ANON_CONTAINER,
    ];
    let plan = wisp.json(&[&["--dry-run"][..], &no_images].concat());
    let container = plan["plan"]["containers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["container"]["name"] == ANON_CONTAINER)
        .unwrap();
    assert_eq!(
        container["action"]["reason"]["kind"], "recreated_without_data",
        "{container}",
    );
    eprintln!(
        "GH-170 dry run against a copy made before the fix:\n{}",
        wisp.text(&[&["--dry-run"][..], &no_images].concat()),
    );
    let mut overwrite = no_images.to_vec();
    overwrite.push("--overwrite");
    for volume in source_mounts.values() {
        overwrite.extend(["--volume", volume.as_str()]);
    }
    let run = wisp.json(&[&["--yes"][..], &overwrite].concat());
    assert_eq!(run["report"]["volumes"]["items"], 2, "{run:#}");
    assert_eq!(volume_mounts(&dst, ANON_CONTAINER), source_mounts);
    assert_markers(&dst, &source_mounts);
    let left = dst.volume_names();
    assert!(
        broken_mounts.values().all(|v| left.contains(v)),
        "the replaced copy's volumes stay: {left:?}",
    );
    eprintln!("GH-170: --overwrite replaced the copy made before the fix");

    break_copy(&dst, &state_path, &source_id, &source_mounts);
    dst.run(&["rm", ANON_CONTAINER]);
    let run = wisp.json(&[&["--yes"][..], &no_images].concat());
    assert_eq!(run["report"]["volumes"]["items"], 2, "{run:#}");
    assert_eq!(volume_mounts(&dst, ANON_CONTAINER), source_mounts);
    assert_markers(&dst, &source_mounts);
    eprintln!("GH-170: removing the copy and running again recreated it with its data");

    assert_eq!(
        sorted_lines(&src.lists()),
        before,
        "the source is unchanged",
    );
    assert_eq!(src.helpers_left(), "");
    assert_eq!(dst.helpers_left(), "");
    src.run(&["rm", ANON_CONTAINER]);
    pair.stop().await;
}

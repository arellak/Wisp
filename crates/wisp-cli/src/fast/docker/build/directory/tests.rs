use std::{
    io::Read,
    time::{Duration, UNIX_EPOCH},
};

use serde_json::json;
use tokio::io::{AsyncWriteExt, BufReader, duplex};
use wisp_engine::relay::http::{parse_request, read_body, read_head};

use super::*;
use crate::fast::docker::tests::{args, exchange, fixture, json_response};

const SOURCE: &[u8] =
    b"FROM alpine\r\nWORKDIR /app\r\nRUN echo hello > hello\r\nCMD [\"cat\", \"hello\"]\r\n";

fn plan(cwd: &Path) -> Plan {
    Plan::parse(
        cwd.to_str().unwrap(),
        &args(&["--no-cache", "-q", "-t", "demo:dev", "."]),
    )
    .unwrap()
}

fn base() -> Value {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    json!({"Os": "linux", "Architecture": arch, "RepoTags": ["alpine:latest"], "Config": {}})
}

#[test]
fn quiet_build_has_one_tag_one_directory_and_only_supported_options() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().to_str().unwrap();
    let valid = args(&[
        "--quiet",
        "--tag",
        "demo:dev",
        "--network",
        "none",
        "--load",
        "my dir",
    ]);
    let local = Plan::parse(cwd, &valid).unwrap();
    assert_eq!(local.root, temp.path().join("my dir"));
    assert_eq!(
        local.target.path(),
        "/build?version=2&t=demo:dev&networkmode=none",
    );
    let other = tempfile::tempdir().unwrap();
    let absolute = args(&["-q", "-t", "demo", other.path().to_str().unwrap()]);
    assert_eq!(Plan::parse(cwd, &absolute).unwrap().root, other.path());
    assert!(Plan::parse(".", &valid).is_none());
    for words in [
        &["-q", "."][..],
        &["-t", "demo", "."],
        &["-q", "-t", "demo", "-t", "second", "."],
        &["-q", "-t", "demo", "--quiet", "."],
        &["-q", "-t", "demo", "--network", "host", "."],
        &["-q", "-t", "demo", "--network=none", "--network=none", "."],
        &["-q", "-t", "demo", "--no-cache", "--no-cache", "."],
        &["-q", "-t", "demo", "--load", "--load", "."],
        &["-q", "-t", "demo&pull=1", "."],
        &["-q", "-t", "demo", "--builder", "other", "."],
        &["-q", "-t", "demo", "--pull", "."],
        &["-q", "-t", "demo", "-f", "File", "."],
        &["-q", "-t", "demo", "https://example.test/context.tar"],
        &["-q", "-t", "demo", "github.com/example/repo"],
        &["-q", "-t", "demo", r"\\server\share"],
        &["-q", "-t", "demo", "-"],
    ] {
        assert!(Plan::parse(cwd, &args(words)).is_none(), "{words:?}");
    }
}

#[test]
fn delegates_dockerfiles_that_could_require_a_different_context_or_session() {
    assert_eq!(inputs(SOURCE), Some(("alpine", vec![])));
    assert_eq!(
        inputs(b"FROM scratch\nLABEL key=value"),
        Some(("scratch", vec![])),
    );
    for text in [
        "# syntax=docker/dockerfile:1\nFROM alpine",
        "FROM registry.test/image",
        "FROM $BASE",
        "FROM alpine AS a\nFROM a",
        "FROM alpine\nCOPY Dockerfile /tmp/",
        "FROM alpine\nADD https://example.test/data /tmp/",
        "FROM alpine\nRUN --mount=type=secret,id=key cat /run/secrets/key",
        "FROM alpine\nRUN --network=host echo hi",
        "FROM alpine\nRUN <<EOF\nRUN hi\nEOF",
        "FROM alpine\nRUN echo \\\nRUN next",
        "FROM alpine\nRUN echo hi\0",
    ] {
        assert!(inputs(text.as_bytes()).is_none(), "{text:?}");
    }
}

#[test]
fn copy_accepts_only_explicit_top_level_inputs_with_simple_destinations() {
    for spec in [
        ". /src",
        "*.bin /payload",
        "./payload /dst",
        "../payload /dst",
        "dir/payload /dst",
        r"dir\payload /dst",
        "payload:stream /dst",
        "payload. /dst",
        "NUL.txt /dst",
        "com1 /dst",
        "DockerFile /dst",
        ".dockerignore /dst",
        "Dockerfile.DOCKERIGNORE /dst",
        "Dockerfile.rego /dst",
        "dockerFILE.ReGo /dst",
        "Dockerfile.extra /dst",
        ".env /dst",
        "$SOURCE /dst",
        "payload $DEST",
        "payload /../dst",
        "payload another /dst",
        r#"["payload", "/dst"]"#,
        "--chown=1000 payload /dst",
        "--from=build payload /dst",
        "payload /dst\nCOPY Payload /other",
    ] {
        let text = format!("FROM alpine\nCOPY {spec}\n");
        assert!(inputs(text.as_bytes()).is_none(), "{spec:?}");
    }
    let mut recipe = String::from("FROM scratch\n");
    for i in 0..=MAX_SOURCES {
        recipe.push_str(&format!("COPY item{i} /dir/dst{i}\n"));
        assert_eq!(inputs(recipe.as_bytes()).is_some(), i < MAX_SOURCES);
    }
}

#[test]
fn copy_requires_no_cache_exact_names_and_a_bounded_total() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let recipe = "FROM alpine\nCOPY payload.bin /payload\n";
    fs::write(root.join("Dockerfile"), recipe).unwrap();
    assert!(plan(root).pack().is_none());
    fs::write(root.join("Payload.bin"), "case").unwrap();
    assert!(plan(root).pack().is_none());
    fs::remove_file(root.join("Payload.bin")).unwrap();
    let payload = root.join("payload.bin");
    fs::create_dir(&payload).unwrap();
    assert!(plan(root).pack().is_none());
    fs::remove_dir(&payload).unwrap();
    let limit = MAX_CONTEXT - recipe.len() as u64;
    fs::File::create(&payload)
        .unwrap()
        .set_len(limit + 1)
        .unwrap();
    assert!(plan(root).pack().is_none());
    fs::File::create(&payload).unwrap().set_len(limit).unwrap();
    assert!(plan(root).pack().is_some());
    let cached = Plan::parse(root.to_str().unwrap(), &args(&["-q", "-t", "demo", "."])).unwrap();
    assert!(cached.pack().is_none());
    for name in [".env", ".dockerignore", "Dockerfile.dockerignore", "other"] {
        fs::write(root.join(name), "extra").unwrap();
        assert!(plan(root).pack().is_none(), "{name}");
        fs::remove_file(root.join(name)).unwrap();
    }
}

#[test]
fn copy_keeps_binary_data_windows_permissions_and_fractional_mtime() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let recipe = b"FROM alpine\r\nCOPY payload.bin /payload\r\nCOPY ro.txt /dir/ro\r\n";
    fs::write(root.join("Dockerfile"), recipe).unwrap();
    let binary = [0, 0xff, 13, 10, 0];
    let files = [
        ("payload.bin", 0o755, binary.as_slice()),
        ("ro.txt", 0o555, b"one\r\ntwo".as_slice()),
    ];
    let modified = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_700);
    for (name, _, bytes) in files {
        let path = root.join(name);
        fs::write(&path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }
    let ro = root.join("ro.txt");
    let original = fs::metadata(&ro).unwrap().permissions();
    let mut protected = original.clone();
    protected.set_readonly(true);
    fs::set_permissions(&ro, protected).unwrap();
    let build = plan(root).pack();
    fs::set_permissions(&ro, original).unwrap();
    let body = build.unwrap().archive.first.unwrap();
    let mut archive = tar::Archive::new(body.as_ref());
    let mut entries = archive.entries().unwrap();
    let mut dockerfile = entries.next().unwrap().unwrap();
    let mut original = Vec::new();
    dockerfile.read_to_end(&mut original).unwrap();
    assert_eq!(original, recipe);
    for (name, mode, bytes) in files {
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().as_ref(), Path::new(name));
        assert_eq!(entry.header().mode().unwrap(), mode);
        assert_eq!(entry.header().uid().unwrap(), 0);
        assert_eq!(entry.header().gid().unwrap(), 0);
        assert_eq!(entry.header().mtime().unwrap(), 1_700_000_000);
        let mut pax = entry.pax_extensions().unwrap().unwrap();
        let stamp = pax.next().unwrap().unwrap();
        assert_eq!(stamp.key().unwrap(), "mtime");
        assert_eq!(stamp.value().unwrap(), "1700000000.123456700");
        assert!(pax.next().is_none());
        let mut actual = Vec::new();
        entry.read_to_end(&mut actual).unwrap();
        assert_eq!(actual, bytes);
    }
    assert!(entries.next().is_none());
}

#[test]
fn extra_files_ignore_rules_and_oversized_dockerfiles_always_delegate() {
    for name in [".env", ".dockerignore", "Dockerfile.dockerignore", "nested"] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("Dockerfile"), SOURCE).unwrap();
        if name == "nested" {
            fs::create_dir(dir.join(name)).unwrap();
            fs::write(dir.join("nested/.dockerignore"), "*").unwrap();
        } else {
            fs::write(dir.join(name), "private").unwrap();
        }
        assert!(plan(dir).pack().is_none(), "{name}");
    }
    let temp = tempfile::tempdir().unwrap();
    let mut large = SOURCE.to_vec();
    large.resize(MAX_FILE as usize + 1, b' ');
    fs::write(temp.path().join("Dockerfile"), large).unwrap();
    assert!(plan(temp.path()).pack().is_none());
}

#[cfg(unix)]
#[test]
fn redirected_dockerfile_and_ancestors_delegate() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = root.join("context");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("Dockerfile"), SOURCE).unwrap();
    symlink(&dir, root.join("alias")).unwrap();
    assert!(plan(&root.join("alias")).pack().is_none());
    fs::create_dir(root.join("other")).unwrap();
    symlink(dir.join("Dockerfile"), root.join("other/Dockerfile")).unwrap();
    assert!(plan(&root.join("other")).pack().is_none());
    fs::write(dir.join("Dockerfile"), "FROM scratch\nCOPY payload /dst").unwrap();
    fs::write(root.join("private"), "private").unwrap();
    symlink(root.join("private"), dir.join("payload")).unwrap();
    assert!(plan(&dir).pack().is_none());
}

#[test]
fn only_original_offline_profile_settings_are_eligible() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let resources = home.join("resources");
    let plugins = resources.join("cli-plugins");
    fs::create_dir_all(&plugins).unwrap();
    fs::create_dir(resources.join("bin")).unwrap();
    fs::create_dir(home.join("docker")).unwrap();
    fs::write(plugins.join("docker-buildx.exe"), []).unwrap();
    fs::write(resources.join("bin/docker.exe"), []).unwrap();
    let profile = home.join("fast-profile.json");
    let config = home.join("docker/config.json");
    let mut marker = json!({"resources": resources, "egress": false});
    let mut settings = json!({"cliPluginsExtraDirs": [plugins]});
    fs::write(&profile, marker.to_string()).unwrap();
    fs::write(&config, settings.to_string()).unwrap();
    let exe = home.join("wisp.exe");
    let installed = resources.join("wisp.exe");
    assert!(original_profile(home, &resources, &exe).is_some());
    assert!(original_profile(home, &resources, &installed).is_none());
    fs::write(resources.join("docker.exe"), []).unwrap();
    assert!(original_profile(home, &resources, &installed).is_some());
    marker["egress"] = true.into();
    fs::write(&profile, marker.to_string()).unwrap();
    assert!(original_profile(home, &resources, &exe).is_none());
    marker["egress"] = false.into();
    fs::write(&profile, marker.to_string()).unwrap();
    settings["auths"] = json!({"example.test": {}});
    fs::write(&config, settings.to_string()).unwrap();
    assert!(original_profile(home, &resources, &installed).is_none());
}

#[tokio::test]
async fn explicit_buildx_and_unmarked_builds_never_take_the_shortcut() {
    let client = fixture(vec![]);
    for words in [
        &["buildx", "build", "-q", "-t", "demo", "."][..],
        &["build", "-q", "-t", "demo", "."],
        &["build", "--wisp-shell-v1", ".", "-q", "-t", "demo", "."],
    ] {
        assert!(client.execute(&args(words)).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn unverified_base_delegates_after_only_an_inspect() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("Dockerfile"), SOURCE).unwrap();
    let mut triggered = base();
    triggered["Config"]["OnBuild"] = json!(["COPY . /src"]);
    let mut foreign = base();
    foreign["Architecture"] = "other".into();
    let mut retagged = base();
    retagged["RepoTags"] = json!(["other:latest"]);
    for (status, data) in [
        (404, json!({})),
        (500, json!({"message":"inspection failed"})),
        (200, triggered),
        (200, foreign),
        (200, retagged),
    ] {
        let (client, inspected) = exchange(
            "GET",
            "/images/alpine:latest/json",
            json_response(status, data),
        );
        let build = plan(temp.path()).pack().unwrap();
        assert!(
            build
                .submit(&Engine::fixture(vec![client]))
                .await
                .unwrap()
                .is_none(),
        );
        inspected.await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn uploads_only_the_original_dockerfile_and_never_retries_failure() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("Dockerfile"), SOURCE).unwrap();
    let image = format!("sha256:{}", "a".repeat(64));
    let export = json!({"id": "moby.image.id", "aux": {"ID": image}});
    for (reply, code) in [(export, 0), (json!({"error": "failed RUN"}), 1)] {
        let (inspect, inspected) = exchange(
            "GET",
            "/images/alpine:latest/json",
            json_response(200, base()),
        );
        let (client, peer) = duplex(1024);
        let server = tokio::spawn(async move {
            let mut peer = BufReader::new(peer);
            let raw = read_head(&mut peer).await.unwrap().unwrap();
            let head = parse_request(&raw).unwrap();
            assert_eq!(head.method, "POST");
            assert_eq!(head.target, "/v1.52/build?version=2&t=demo:dev&nocache=1");
            let body = read_body(head.framing().unwrap(), &mut peer, super::super::CHUNK)
                .await
                .unwrap();
            let response = json_response(200, reply);
            let offset = response.find("\r\n\r\n").unwrap() + 4;
            let (headers, export) = response.as_bytes().split_at(offset);
            // Both the first byte and the export can arrive after the
            // explicit archive deadlines. No wall time passes in this test.
            tokio::time::sleep(Duration::from_secs(191)).await;
            peer.get_mut().write_all(headers).await.unwrap();
            tokio::time::sleep(Duration::from_secs(901)).await;
            peer.get_mut().write_all(export).await.unwrap();
            body
        });
        let build = plan(temp.path()).pack().unwrap();
        let result = build
            .submit(&Engine::fixture(vec![inspect, client]))
            .await
            .unwrap()
            .unwrap();
        inspected.await.unwrap();
        assert_eq!(result.code, code);
        if code == 0 {
            assert_eq!(result.stdout, format!("{image}\n").as_bytes());
        } else {
            assert!(String::from_utf8_lossy(&result.stderr).contains("failed RUN"));
        }
        let body = server.await.unwrap();
        let mut archive = tar::Archive::new(body.as_slice());
        let mut entries = archive.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().as_ref(), Path::new("Dockerfile"));
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, SOURCE);
        assert!(entries.next().is_none());
    }
}

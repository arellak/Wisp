//! GH-101 TC-1 against a fake engine on a loopback port. It models the moby behavior the
//! volume helper relies on: creating a container gives every image `VOLUME` that no mount or
//! tmpfs covers an anonymous volume, and only `v=true` removes those with the container.

#![allow(clippy::unwrap_used)]

use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::{Arc, Mutex},
};

use bollard::{API_DEFAULT_VERSION, Docker};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use wisp_gui::services::docker::archive::VolumeArchive;

const EMPTY_TAR: [u8; 1024] = [0; 1024];

#[derive(Debug, Clone)]
struct FakeImage {
    id: String,
    size: i64,
    volumes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct FakeVolume {
    name: String,
    anonymous: bool,
    labels: BTreeMap<String, String>,
    options: BTreeMap<String, String>,
    generation: u64,
    tar: Vec<u8>,
}

#[derive(Debug, Clone)]
struct FakeContainer {
    id: String,
    volume: String,
    anonymous: Vec<String>,
}

#[derive(Debug, Default)]
enum MountedInspect {
    #[default]
    Original,
    Replaced,
    Unavailable,
}

#[derive(Debug, Default)]
struct State {
    fail_archive: bool,
    in_use: std::collections::BTreeSet<String>,
    mounted_inspect: MountedInspect,
    mounted_inspections: usize,
    competing_create: Option<FakeVolume>,
    archive_reads: usize,
    archive_writes: usize,
    mount_read_only: Vec<bool>,
    images: Vec<FakeImage>,
    volumes: Vec<FakeVolume>,
    containers: Vec<FakeContainer>,
    next: u64,
    frozen_clock: bool,
}

impl State {
    fn tick(&mut self) -> u64 {
        if self.frozen_clock {
            return self.next;
        }
        self.next += 1;
        self.next
    }

    fn volume_mut(&mut self, name: &str) -> Option<&mut FakeVolume> {
        self.volumes.iter_mut().find(|v| v.name == name)
    }

    fn anonymous_volumes(&self) -> Vec<String> {
        self.volumes
            .iter()
            .filter(|v| v.anonymous)
            .map(|v| v.name.clone())
            .collect()
    }
}

struct FakeEngine {
    state: Arc<Mutex<State>>,
    address: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl FakeEngine {
    async fn start(state: State) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(state));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let state = Arc::clone(&state);
                        async move { Ok::<_, Infallible>(handle(&state, request).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            state,
            address,
            task,
        }
    }

    fn archive(&self) -> VolumeArchive {
        let docker =
            Docker::connect_with_http(&format!("http://{}", self.address), 30, API_DEFAULT_VERSION)
                .unwrap();
        VolumeArchive::new(docker)
    }

    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
}

impl Drop for FakeEngine {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn reply(status: StatusCode, body: &Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn raw(status: StatusCode, body: Vec<u8>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/x-tar")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn not_found(what: &str) -> Response<Full<Bytes>> {
    reply(
        StatusCode::NOT_FOUND,
        &json!({"message": format!("No such {what}")}),
    )
}

fn volume_json(volume: &FakeVolume) -> Value {
    json!({
        "Name": volume.name,
        "Driver": "local",
        "Mountpoint": "",
        "CreatedAt": format!("2026-10-15T12:00:{:02}Z", volume.generation),
        "Labels": volume.labels,
        "Scope": "local",
        "Options": volume.options,
    })
}

fn query(request: &Request<Incoming>) -> BTreeMap<String, String> {
    request
        .uri()
        .query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

async fn handle(state: &Mutex<State>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let path = match path.strip_prefix("/v1.") {
        Some(rest) => rest
            .split_once('/')
            .map_or(String::new(), |(_, p)| format!("/{p}")),
        None => path,
    };
    let query = query(&request);
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let mut state = state.lock().unwrap();
    route(&mut state, &method, &path, &query, &body)
}

fn route(
    state: &mut State,
    method: &Method,
    path: &str,
    query: &BTreeMap<String, String>,
    body: &Bytes,
) -> Response<Full<Bytes>> {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method.clone(), segments.as_slice()) {
        (Method::GET, ["images", "json"]) => {
            let images: Vec<Value> = state
                .images
                .iter()
                .map(|image| {
                    json!({
                        "Id": image.id,
                        "ParentId": "",
                        "RepoTags": [],
                        "RepoDigests": [],
                        "Created": 0,
                        "Size": image.size,
                        "SharedSize": -1,
                        "Labels": {},
                        "Containers": -1,
                    })
                })
                .collect();
            reply(StatusCode::OK, &Value::Array(images))
        }
        (Method::GET, ["images", id, "json"]) => {
            let Some(image) = state.images.iter().find(|image| image.id == *id) else {
                return not_found("image");
            };
            let volumes: BTreeMap<&str, Value> = image
                .volumes
                .iter()
                .map(|path| (path.as_str(), json!({})))
                .collect();
            reply(
                StatusCode::OK,
                &json!({"Id": image.id, "Size": image.size, "Config": {"Volumes": volumes}}),
            )
        }
        (Method::POST, ["images", "create"]) => {
            let id = format!("{}:{}", query["repo"], query["tag"]);
            state.images.push(FakeImage {
                id: id.clone(),
                size: 0,
                volumes: Vec::new(),
            });
            reply(StatusCode::OK, &json!({"status": id}))
        }
        (Method::DELETE, ["images", id]) => {
            state.images.retain(|image| image.id != *id);
            reply(StatusCode::OK, &json!([{"Deleted": id}]))
        }
        (Method::GET, ["volumes", name]) => {
            let Some(volume) = state.volume_mut(name) else {
                return not_found("volume");
            };
            let mut details = volume_json(volume);
            if state.containers.iter().any(|c| c.volume == *name) {
                state.mounted_inspections += 1;
                match state.mounted_inspect {
                    MountedInspect::Original => {}
                    MountedInspect::Replaced => {
                        details["CreatedAt"] = json!("2026-10-16T12:00:00Z")
                    }
                    MountedInspect::Unavailable => return not_found("volume"),
                }
            }
            reply(StatusCode::OK, &details)
        }
        (Method::POST, ["volumes", "create"]) => {
            let request: Value = serde_json::from_slice(body).unwrap();
            let name = request["Name"].as_str().unwrap().to_owned();
            if let Some(competing) = state.competing_create.take() {
                state.volumes.push(competing);
            }
            // Docker returns an existing volume with its original labels.
            if let Some(existing) = state.volume_mut(&name) {
                return reply(StatusCode::CREATED, &volume_json(existing));
            }
            let volume = FakeVolume {
                name,
                anonymous: false,
                labels: serde_json::from_value(request["Labels"].clone()).unwrap_or_default(),
                options: serde_json::from_value(request["DriverOpts"].clone()).unwrap_or_default(),
                generation: state.tick(),
                tar: EMPTY_TAR.to_vec(),
            };
            let response = reply(StatusCode::CREATED, &volume_json(&volume));
            state.volumes.push(volume);
            response
        }
        (Method::DELETE, ["volumes", name]) => {
            if state.containers.iter().any(|c| c.volume == *name) || state.in_use.contains(*name) {
                return reply(
                    StatusCode::CONFLICT,
                    &json!({"message": format!("remove {name}: volume is in use")}),
                );
            }
            let before = state.volumes.len();
            state.volumes.retain(|v| v.name != *name);
            if state.volumes.len() == before {
                return not_found("volume");
            }
            raw(StatusCode::NO_CONTENT, Vec::new())
        }
        (Method::POST, ["containers", "create"]) => create_container(state, body),
        (Method::DELETE, ["containers", id]) => {
            let Some(index) = state.containers.iter().position(|c| c.id == *id) else {
                return not_found("container");
            };
            let container = state.containers.remove(index);
            if query.get("v").map(String::as_str) == Some("true") {
                state
                    .volumes
                    .retain(|v| !container.anonymous.contains(&v.name));
            }
            raw(StatusCode::NO_CONTENT, Vec::new())
        }
        (Method::GET, ["containers", _, "archive"]) if state.fail_archive => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({"message": "the archive broke off"}),
        ),
        (Method::GET, ["containers", id, "archive"]) => {
            state.archive_reads += 1;
            let Some(container) = state.containers.iter().find(|c| c.id == *id).cloned() else {
                return not_found("container");
            };
            let tar = state.volume_mut(&container.volume).unwrap().tar.clone();
            raw(StatusCode::OK, tar)
        }
        (Method::PUT, ["containers", id, "archive"]) => {
            state.archive_writes += 1;
            let Some(container) = state.containers.iter().find(|c| c.id == *id).cloned() else {
                return not_found("container");
            };
            state.volume_mut(&container.volume).unwrap().tar = body.to_vec();
            raw(StatusCode::OK, Vec::new())
        }
        _ => reply(
            StatusCode::NOT_IMPLEMENTED,
            &json!({"message": format!("{method} {path} is not faked")}),
        ),
    }
}

fn create_container(state: &mut State, body: &Bytes) -> Response<Full<Bytes>> {
    let request: Value = serde_json::from_slice(body).unwrap();
    let reference = request["Image"].as_str().unwrap();
    let Some(image) = state
        .images
        .iter()
        .find(|image| image.id == reference)
        .cloned()
    else {
        return not_found("image");
    };
    let host = &request["HostConfig"];
    let mounts = host["Mounts"].as_array().cloned().unwrap_or_default();
    state.mount_read_only.push(mounts[0]["ReadOnly"] == true);
    let tmpfs: Vec<String> = host["Tmpfs"]
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    let mut anonymous = Vec::new();
    for path in &image.volumes {
        let mounted = mounts.iter().any(|m| m["Target"].as_str() == Some(path));
        if mounted || tmpfs.contains(path) {
            continue;
        }
        let name = format!("{:064x}", state.tick());
        state.volumes.push(FakeVolume {
            name: name.clone(),
            anonymous: true,
            labels: BTreeMap::new(),
            tar: EMPTY_TAR.to_vec(),
            ..Default::default()
        });
        anonymous.push(name);
    }
    let id = format!("c{:063x}", state.tick());
    state.containers.push(FakeContainer {
        id: id.clone(),
        volume: mounts[0]["Source"].as_str().unwrap().to_owned(),
        anonymous,
    });
    reply(StatusCode::CREATED, &json!({"Id": id, "Warnings": []}))
}

fn data_volume() -> FakeVolume {
    let mut tar = b"wisp volume data".to_vec();
    tar.resize(2048, 0);
    FakeVolume {
        name: "data".to_owned(),
        anonymous: false,
        labels: BTreeMap::new(),
        tar,
        ..Default::default()
    }
}

fn image(seed: char, size: i64, volumes: &[&str]) -> FakeImage {
    FakeImage {
        id: format!("sha256:{}", seed.to_string().repeat(64)),
        size,
        volumes: volumes.iter().map(|v| (*v).to_owned()).collect(),
    }
}

async fn export_and_import(engine: &FakeEngine) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.tar");
    let archive = engine.archive();
    let exported = archive.export("data", &file, false).await.unwrap();
    assert_eq!(exported, 2048);
    let imported = archive.import("copy", &file).await.unwrap();
    assert_eq!(imported, 2048);
    engine.with(|state| {
        let copy = state.volume_mut("copy").unwrap().tar.clone();
        assert_eq!(
            copy,
            data_volume().tar,
            "the import holds what was exported",
        );
        assert!(state.containers.is_empty(), "no helper is left");
    });
}

/// GH-101 TC-1: the only local image declares `VOLUME /data`, as redis and postgres do.
#[tokio::test]
async fn tc1_a_helper_image_with_volumes_leaves_no_anonymous_volume() {
    let engine = FakeEngine::start(State {
        images: vec![image('a', 100, &["/data"])],
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    export_and_import(&engine).await;
    engine.with(|state| {
        assert_eq!(state.anonymous_volumes(), Vec::<String>::new());
        let names: Vec<&str> = state.volumes.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["data", "copy"]);
    });
}

#[tokio::test]
async fn readers_stop_before_copying_when_the_mounted_volume_changes_or_inspection_fails() {
    for mounted_inspect in [MountedInspect::Replaced, MountedInspect::Unavailable] {
        let engine = FakeEngine::start(State {
            mounted_inspect,
            volumes: vec![data_volume()],
            ..State::default()
        })
        .await;
        let folder = tempfile::tempdir().unwrap();
        let archive = engine.archive();
        assert!(archive.clone_volume("data", "copy").await.is_err());
        assert!(
            archive
                .backup("data", &folder.path().join("backup.tar"), 2048, None)
                .await
                .is_err(),
        );
        assert!(
            archive
                .export("data", &folder.path().join("export.tar"), false)
                .await
                .is_err(),
        );
        assert!(archive.contents("data").await.is_err());
        assert!(archive.snapshot("data").await.is_err());
        assert!(folder_entries(folder.path()).is_empty());
        engine.with(|state| {
            assert_eq!(state.mount_read_only, [true; 5]);
            assert_eq!(state.mounted_inspections, 5);
            assert_eq!(state.archive_reads, 0);
            assert!(state.images.is_empty() && state.containers.is_empty());
            assert_eq!(state.volumes.len(), 1, "no clone target was created");
            assert_eq!(state.volumes[0].name, "data");
            assert_eq!(state.volumes[0].tar, data_volume().tar);
        });
    }
}

#[tokio::test]
async fn clone_is_independent_and_a_second_clone_cannot_overwrite_it() {
    let engine = FakeEngine::start(State {
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    let archive = engine.archive();
    assert_eq!(archive.clone_volume("data", "copy").await.unwrap(), 2048);
    engine.with(|state| {
        assert_eq!(state.volume_mut("copy").unwrap().tar, data_volume().tar);
        assert!(state.images.is_empty() && state.containers.is_empty());
        state.volume_mut("data").unwrap().tar = EMPTY_TAR.to_vec();
    });
    assert!(archive.clone_volume("data", "copy").await.is_err());
    engine.with(|state| {
        assert_eq!(state.volumes.len(), 2);
        assert_eq!(state.volume_mut("data").unwrap().tar, EMPTY_TAR);
        assert_eq!(state.volume_mut("copy").unwrap().tar, data_volume().tar);
        assert_eq!(state.mount_read_only, [true, false, true]);
        assert_eq!(state.archive_reads, 1);
        assert!(state.images.is_empty() && state.containers.is_empty());
    });
}

#[tokio::test]
async fn restore_stops_when_the_mounted_target_changes_or_inspection_fails() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("restore.tar");
    std::fs::write(&file, EMPTY_TAR).unwrap();
    for mounted_inspect in [MountedInspect::Replaced, MountedInspect::Unavailable] {
        let engine = FakeEngine::start(State {
            mounted_inspect,
            volumes: vec![data_volume()],
            ..State::default()
        })
        .await;
        assert!(engine.archive().import("data", &file).await.is_err());
        engine.with(|state| {
            assert_eq!(state.mount_read_only, [false]);
            assert_eq!(state.mounted_inspections, 1);
            assert_eq!(state.archive_writes, 0);
            assert_eq!(state.volume_mut("data").unwrap().tar, data_volume().tar);
            assert!(state.images.is_empty() && state.containers.is_empty());
        });
    }
}

#[tokio::test]
async fn restore_never_mounts_a_target_created_first_by_another_client() {
    let engine = FakeEngine::start(State {
        competing_create: Some(data_volume()),
        ..State::default()
    })
    .await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("restore.tar");
    std::fs::write(&file, EMPTY_TAR).unwrap();
    assert!(engine.archive().import("data", &file).await.is_err());
    engine.with(|state| {
        assert!(state.competing_create.is_none());
        assert!(state.mount_read_only.is_empty());
        assert_eq!(state.archive_writes, 0);
        assert_eq!(state.volume_mut("data").unwrap().tar, data_volume().tar);
        assert!(state.images.is_empty() && state.containers.is_empty());
    });
}

#[tokio::test]
async fn restore_writes_to_a_stable_target_and_marks_each_new_target_individually() {
    let engine = FakeEngine::start(State {
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("restore.tar");
    let restored = [0u8; 1536];
    std::fs::write(&file, restored).unwrap();
    let archive = engine.archive();
    for name in ["data", "first", "second"] {
        assert_eq!(archive.import(name, &file).await.unwrap(), 1536);
    }
    engine.with(|state| {
        assert_eq!(state.mount_read_only, [false; 3]);
        assert_eq!(state.archive_writes, 3);
        assert_eq!(state.volumes.len(), 3);
        assert!(state.volumes.iter().all(|v| v.tar == restored));
        let first = &state.volumes[1].labels["dev.wisp.restore-id"];
        let second = &state.volumes[2].labels["dev.wisp.restore-id"];
        assert!(!first.is_empty() && !second.is_empty());
        assert_ne!(first, second);
        assert!(state.images.is_empty() && state.containers.is_empty());
    });
}

#[tokio::test]
async fn browsing_mounts_read_only_and_releases_helpers_on_success_and_failure() {
    let engine = FakeEngine::start(State {
        volumes: vec![FakeVolume {
            tar: EMPTY_TAR.to_vec(),
            ..data_volume()
        }],
        ..State::default()
    })
    .await;
    let archive = engine.archive();
    assert!(archive.contents("missing").await.is_err());
    let view = archive.contents("data").await.unwrap();
    assert!(view.entries[0].children.is_empty());
    engine.with(|state| {
        assert_eq!(state.volumes.len(), 1);
        assert_eq!(state.volumes[0].tar, EMPTY_TAR);
        assert!(state.images.is_empty() && state.containers.is_empty());
        state.fail_archive = true;
    });
    assert!(archive.contents("data").await.is_err());
    engine.with(|state| {
        assert_eq!(state.mount_read_only, [true, true]);
        assert!(state.images.is_empty() && state.containers.is_empty());
        assert_eq!(state.volumes.len(), 1);
        assert_eq!(state.volumes[0].tar, EMPTY_TAR);
    });
}

#[tokio::test]
async fn explorer_uses_a_read_only_mount_and_releases_the_helper_even_on_failure() {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(5);
    header.set_cksum();
    tar.append_data(&mut header, "db/message", &b"hello"[..])
        .unwrap();
    let bytes = tar.into_inner().unwrap();
    let engine = FakeEngine::start(State {
        images: vec![image('a', 100, &[])],
        volumes: vec![FakeVolume {
            tar: bytes.clone(),
            ..data_volume()
        }],
        ..State::default()
    })
    .await;
    let view = engine.archive().snapshot("data").await.unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(view.path()).unwrap()).unwrap();
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name("db/message").unwrap(), &mut body).unwrap();
    assert_eq!(body, b"hello");
    engine.with(|state| {
        assert!(state.containers.is_empty());
        assert_eq!(state.volumes[0].tar, bytes);
        state.volumes[0].tar.truncate(514);
    });
    assert!(engine.archive().snapshot("data").await.is_err());
    engine.with(|state| {
        assert!(state.containers.is_empty());
        assert_eq!(state.mount_read_only, [true, true]);
        assert!(state.anonymous_volumes().is_empty());
    });
}

#[tokio::test]
async fn a_larger_image_without_volumes_is_preferred() {
    let engine = FakeEngine::start(State {
        images: vec![image('a', 100, &["/data"]), image('b', 900, &[])],
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    export_and_import(&engine).await;
    engine.with(|state| assert!(state.anonymous_volumes().is_empty()));
}

#[tokio::test]
async fn an_engine_without_images_gets_its_imported_image_removed_again() {
    let engine = FakeEngine::start(State {
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    export_and_import(&engine).await;
    engine.with(|state| {
        assert!(state.images.is_empty(), "{:?}", state.images);
        assert!(state.anonymous_volumes().is_empty());
    });
}

fn folder_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn scheduled_exports_retry_safely_and_restore_into_a_new_volume() {
    let engine = FakeEngine::start(State {
        images: vec![image('a', 100, &[])],
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("backup.tar");
    let archive = engine.archive();
    assert!(
        archive
            .backup("data", &path, 2048, Some("different"))
            .await
            .is_err(),
    );
    assert!(archive.backup("data", &path, 1024, None).await.is_err());
    engine.with(|s| s.fail_archive = true);
    assert!(archive.backup("data", &path, 2048, None).await.is_err());
    engine.with(|s| {
        s.fail_archive = false;
        s.volumes[0].tar.truncate(1024);
    });
    assert!(archive.backup("data", &path, 2048, None).await.is_err());
    assert!(folder_entries(folder.path()).is_empty());
    engine.with(|s| s.volumes[0] = data_volume());
    let saved = archive.backup("data", &path, 2048, None).await.unwrap();
    assert_eq!(saved.size, 2048);
    assert_eq!(saved.digest.len(), 64);
    assert!(archive.backup("data", &path, 2048, None).await.is_err());
    archive.import("restored", &path).await.unwrap();
    engine.with(|s| {
        assert_eq!(s.volume_mut("restored").unwrap().tar, data_volume().tar);
        assert!(s.containers.is_empty());
    });
}

/// GH-179: an export never replaces a backup without consent, and never touches a `.part` file
/// it did not create.
#[tokio::test]
async fn an_export_keeps_existing_files_unless_replacing_is_allowed() {
    let engine = FakeEngine::start(State {
        images: vec![image('a', 100, &[])],
        volumes: vec![data_volume()],
        ..State::default()
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let backup = dir.path().join("data.tar");
    let part = dir.path().join("data.tar.part");
    std::fs::write(&backup, b"old backup").unwrap();
    std::fs::write(&part, b"someone else's file").unwrap();
    let archive = engine.archive();

    let refused = archive.export("data", &backup, false).await.unwrap_err();
    assert!(refused.to_string().contains("exists"), "{refused}");
    assert_eq!(std::fs::read(&backup).unwrap(), b"old backup");
    assert_eq!(std::fs::read(&part).unwrap(), b"someone else's file");

    engine.with(|state| state.fail_archive = true);
    assert!(archive.export("data", &backup, true).await.is_err());
    assert_eq!(std::fs::read(&backup).unwrap(), b"old backup");
    assert_eq!(std::fs::read(&part).unwrap(), b"someone else's file");
    assert_eq!(folder_entries(dir.path()), ["data.tar", "data.tar.part"]);

    engine.with(|state| state.fail_archive = false);
    let bytes = archive.export("data", &backup, true).await.unwrap();
    assert_eq!(bytes, 2048);
    assert_eq!(std::fs::read(&backup).unwrap(), data_volume().tar);
    assert_eq!(std::fs::read(&part).unwrap(), b"someone else's file");
    assert_eq!(folder_entries(dir.path()), ["data.tar", "data.tar.part"]);
    engine.with(|state| assert!(state.containers.is_empty(), "no helper is left"));
}

fn created(engine: &FakeEngine, name: &str) -> String {
    engine.with(|state| {
        let generation = state.volume_mut(name).unwrap().generation;
        format!("2026-10-15T12:00:{generation:02}Z")
    })
}

#[tokio::test]
async fn emptying_recreates_an_unused_local_volume_with_its_labels() {
    let mut volume = data_volume();
    volume
        .labels
        .insert("com.docker.compose.project".to_owned(), "shop".to_owned());
    let engine = FakeEngine::start(State {
        volumes: vec![volume],
        ..State::default()
    })
    .await;
    let seen = created(&engine, "data");
    engine.archive().empty_volume("data", &seen).await.unwrap();
    engine.with(|state| {
        let data = state.volume_mut("data").unwrap();
        assert_eq!(data.tar, EMPTY_TAR);
        assert_eq!(data.labels["com.docker.compose.project"], "shop");
        assert!(data.generation > 0);
        assert!(state.containers.is_empty() && state.images.is_empty());
    });
}

/// The engine's CreatedAt has whole seconds, so a volume emptied right after its creation
/// comes back with the same timestamp. Found by the live run against a disposable engine.
#[tokio::test]
async fn emptying_works_within_the_volume_s_first_second() {
    let engine = FakeEngine::start(State {
        volumes: vec![data_volume()],
        frozen_clock: true,
        ..State::default()
    })
    .await;
    let seen = created(&engine, "data");
    engine.archive().empty_volume("data", &seen).await.unwrap();
    engine.with(|state| {
        let data = state.volume_mut("data").unwrap();
        assert_eq!(data.tar, EMPTY_TAR);
        assert_eq!(data.generation, 0);
    });
    assert_eq!(created(&engine, "data"), seen);
}

#[tokio::test]
async fn emptying_refuses_a_volume_in_use_changed_or_with_driver_options() {
    let engine = FakeEngine::start(State {
        volumes: vec![data_volume()],
        in_use: ["data".to_owned()].into(),
        ..State::default()
    })
    .await;
    let archive = engine.archive();
    let seen = created(&engine, "data");
    assert!(matches!(
        archive.empty_volume("data", &seen).await,
        Err(wisp_gui::services::docker::api::ApiError::VolumeInUse),
    ));
    assert!(matches!(
        archive.empty_volume("data", "2026-01-01T00:00:00Z").await,
        Err(wisp_gui::services::docker::api::ApiError::VolumeChanged),
    ));
    engine.with(|state| {
        state.in_use.clear();
        state
            .volume_mut("data")
            .unwrap()
            .options
            .insert("device".to_owned(), "/srv/data".to_owned());
    });
    assert!(matches!(
        archive.empty_volume("data", &seen).await,
        Err(wisp_gui::services::docker::api::ApiError::VolumeNotEmptiable),
    ));
    assert!(archive.empty_volume("missing", "").await.is_err());
    engine.with(|state| {
        assert_eq!(state.volume_mut("data").unwrap().tar, data_volume().tar);
        assert_eq!(state.volumes.len(), 1);
    });
}

fn live_tar(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    out.append_data(&mut header, name, data).unwrap();
    out.into_inner().unwrap()
}

fn live_names(path: &std::path::Path) -> Vec<String> {
    let mut archive = tar::Archive::new(std::fs::File::open(path).unwrap());
    archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .filter(|name| name != "./" && name != ".")
        .collect()
}

/// GH-226 against a real engine: `WISP_TEST_ENGINE_PIPE` names a disposable test engine's pipe
/// that holds `busybox:1.37`; see tests/integration/README.md.
#[tokio::test]
#[ignore = "requires a disposable Wisp engine"]
async fn live_clone_and_empty_against_a_disposable_engine() {
    let pipe = std::env::var("WISP_TEST_ENGINE_PIPE").unwrap();
    assert!(pipe.starts_with("wisp-test-"));
    let docker =
        Docker::connect_with_named_pipe(&format!(r"\\.\pipe\{pipe}"), 120, API_DEFAULT_VERSION)
            .unwrap();
    let archive = VolumeArchive::new(docker.clone());
    let temp = tempfile::tempdir().unwrap();
    let (source, copy) = ("wisp-test-live-source", "wisp-test-live-copy");
    let seed = temp.path().join("seed.tar");
    std::fs::write(&seed, live_tar("note.txt", b"hello")).unwrap();
    archive.import(source, &seed).await.unwrap();
    docker
        .create_volume(bollard::models::VolumeCreateRequest {
            name: Some("wisp-test-live-labelled".to_owned()),
            labels: Some([("com.docker.compose.project".to_owned(), "shop".to_owned())].into()),
            ..Default::default()
        })
        .await
        .unwrap();
    archive
        .import("wisp-test-live-labelled", &seed)
        .await
        .unwrap();

    archive.clone_volume(source, copy).await.unwrap();
    let cloned = temp.path().join("copy.tar");
    archive.export(copy, &cloned, false).await.unwrap();
    assert!(
        live_names(&cloned)
            .iter()
            .any(|name| name.ends_with("note.txt")),
    );

    let holder = docker
        .create_container(
            Some(bollard::query_parameters::CreateContainerOptions {
                name: Some("wisp-test-live-holder".to_owned()),
                platform: String::new(),
            }),
            bollard::models::ContainerCreateBody {
                image: Some("busybox:1.37".to_owned()),
                cmd: Some(vec!["true".to_owned()]),
                host_config: Some(bollard::models::HostConfig {
                    binds: Some(vec![format!("{copy}:/data")]),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let seen = docker
        .inspect_volume(copy)
        .await
        .unwrap()
        .created_at
        .unwrap_or_default();
    assert!(matches!(
        archive.empty_volume(copy, &seen).await,
        Err(wisp_gui::services::docker::api::ApiError::VolumeInUse),
    ));
    docker
        .remove_container(
            &holder.id,
            None::<bollard::query_parameters::RemoveContainerOptions>,
        )
        .await
        .unwrap();
    archive.empty_volume(copy, &seen).await.unwrap();
    let emptied = temp.path().join("emptied.tar");
    archive.export(copy, &emptied, false).await.unwrap();
    assert!(
        live_names(&emptied).is_empty(),
        "{:?}",
        live_names(&emptied),
    );

    let labelled = docker
        .inspect_volume("wisp-test-live-labelled")
        .await
        .unwrap();
    archive
        .empty_volume(
            "wisp-test-live-labelled",
            labelled.created_at.as_deref().unwrap_or_default(),
        )
        .await
        .unwrap();
    let after = docker
        .inspect_volume("wisp-test-live-labelled")
        .await
        .unwrap();
    assert_eq!(after.labels["com.docker.compose.project"], "shop");
    let source_copy = temp.path().join("source.tar");
    archive.export(source, &source_copy, false).await.unwrap();
    assert!(
        live_names(&source_copy)
            .iter()
            .any(|name| name.ends_with("note.txt")),
    );

    for volume in [source, copy, "wisp-test-live-labelled"] {
        docker
            .remove_volume(
                volume,
                None::<bollard::query_parameters::RemoveVolumeOptions>,
            )
            .await
            .unwrap();
    }
}

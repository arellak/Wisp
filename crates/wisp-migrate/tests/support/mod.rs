//! A fake Docker engine on a loopback TCP port. It models the parts of moby the migration
//! relies on: anonymous volumes for an image's `VOLUME`s that no mount or tmpfs covers,
//! `v=true` removing only those, idempotent volume creation, loads that move tags, and the
//! archive endpoints of never-started containers. Every request is logged.

#![allow(dead_code, clippy::unwrap_used)]

use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    io::Read,
    sync::{Arc, Mutex},
};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use wisp_migrate::{Engine, Host};

const ANONYMOUS_LABEL: &str = "com.docker.volume.anonymous";
const MOUNT_DIR: &str = "wisp-vol";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeImage {
    pub id: String,
    /// The ID the image gets when it is loaded elsewhere; differs for containerd's store.
    pub config_id: String,
    pub tags: Vec<String>,
    pub volumes: Vec<String>,
    pub layers: Vec<String>,
    pub created: String,
    pub size: i64,
    pub labels: BTreeMap<String, String>,
}

impl FakeImage {
    pub fn new(seed: char, tags: &[&str], size: i64) -> Self {
        let id = format!("sha256:{}", seed.to_string().repeat(64));
        Self {
            config_id: id.clone(),
            id,
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
            volumes: Vec::new(),
            layers: vec![format!("sha256:layer-{seed}")],
            created: format!("2026-01-0{}T00:00:00Z", (seed as u32 % 9) + 1),
            size,
            labels: BTreeMap::new(),
        }
    }

    pub fn with_volumes(mut self, volumes: &[&str]) -> Self {
        self.volumes = volumes.iter().map(|v| (*v).to_owned()).collect();
        self
    }

    fn summary(&self) -> Value {
        json!({
            "Id": self.id,
            "ParentId": "",
            "RepoTags": self.tags,
            "RepoDigests": [],
            "Created": 0,
            "Size": self.size,
            "SharedSize": -1,
            "VirtualSize": self.size,
            "Labels": self.labels,
            "Containers": -1,
        })
    }

    fn inspect(&self) -> Value {
        let volumes: BTreeMap<&str, Value> = self
            .volumes
            .iter()
            .map(|v| (v.as_str(), json!({})))
            .collect();
        json!({
            "Id": self.id,
            "RepoTags": self.tags,
            "RepoDigests": [],
            "Created": self.created,
            "Architecture": "amd64",
            "Os": "linux",
            "Size": self.size,
            "Config": {"Volumes": if volumes.is_empty() { Value::Null } else { json!(volumes) }},
            "RootFS": {"Type": "layers", "Layers": self.layers},
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeFile {
    pub dir: bool,
    pub mode: u32,
    pub uid: u64,
    pub data: Vec<u8>,
}

impl FakeFile {
    pub fn file(mode: u32, uid: u64, data: &[u8]) -> Self {
        Self {
            dir: false,
            mode,
            uid,
            data: data.to_vec(),
        }
    }

    pub fn dir(mode: u32, uid: u64) -> Self {
        Self {
            dir: true,
            mode,
            uid,
            data: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeVolume {
    pub name: String,
    pub created_at: String,
    pub labels: BTreeMap<String, String>,
    pub options: BTreeMap<String, String>,
    /// The volume root, keyed `""`, and everything below it by relative path.
    pub files: BTreeMap<String, FakeFile>,
}

impl FakeVolume {
    pub fn new(name: &str, created_at: &str) -> Self {
        Self {
            name: name.to_owned(),
            created_at: created_at.to_owned(),
            labels: BTreeMap::new(),
            options: BTreeMap::new(),
            files: BTreeMap::from([(String::new(), FakeFile::dir(0o755, 0))]),
        }
    }

    pub fn with_file(mut self, path: &str, file: FakeFile) -> Self {
        self.files.insert(path.to_owned(), file);
        self
    }

    pub fn is_anonymous(&self) -> bool {
        self.labels.contains_key(ANONYMOUS_LABEL)
    }

    fn json(&self) -> Value {
        json!({
            "Name": self.name,
            "Driver": "local",
            "Mountpoint": format!("/var/lib/docker/volumes/{}/_data", self.name),
            "CreatedAt": self.created_at,
            "Labels": self.labels,
            "Scope": "local",
            "Options": self.options,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeMount {
    pub volume: String,
    pub target: String,
    pub read_only: bool,
    /// Mounted by name; moby's `v=true` keeps such volumes.
    pub named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeContainer {
    pub id: String,
    pub name: String,
    pub image: String,
    pub labels: BTreeMap<String, String>,
    pub mounts: Vec<FakeMount>,
    pub running: bool,
    /// The create request, as `POST /containers/create` got it; inspect answers from it.
    pub spec: Value,
}

#[derive(Debug, Clone, Default)]
pub struct EngineState {
    pub id: String,
    pub operating_system: String,
    pub api_version: String,
    pub containerd: bool,
    pub images: Vec<FakeImage>,
    pub volumes: Vec<FakeVolume>,
    pub containers: Vec<FakeContainer>,
    /// `METHOD path?query` of every request, in order.
    pub requests: Vec<String>,
    /// A broken load: it answers success but adds nothing.
    pub load_adds_nothing: bool,
    /// GET requests whose path contains one of these never get an answer, like a source
    /// that died mid-copy.
    pub stall: Vec<String>,
    /// PUT requests whose path contains one of these read the whole body and never answer,
    /// like a target that died before it confirmed an upload.
    pub stall_writes: Vec<String>,
    /// User-defined networks, besides the built-in ones.
    pub networks: Vec<String>,
    /// What `/system/df` reports per volume; without any it is not answered.
    pub volume_sizes: BTreeMap<String, u64>,
    clock: u64,
}

impl EngineState {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            operating_system: "Docker Desktop".to_owned(),
            api_version: "1.43".to_owned(),
            ..Self::default()
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    pub fn volume(&self, name: &str) -> Option<&FakeVolume> {
        self.volumes.iter().find(|v| v.name == name)
    }

    pub fn image(&self, reference: &str) -> Option<&FakeImage> {
        let position = self.find_image(reference)?;
        Some(&self.images[position])
    }

    fn find_image(&self, reference: &str) -> Option<usize> {
        let tagged = if reference
            .rsplit('/')
            .next()
            .is_some_and(|l| l.contains(':'))
        {
            reference.to_owned()
        } else {
            format!("{reference}:latest")
        };
        self.images.iter().position(|image| {
            image.id == reference
                || image.id.strip_prefix("sha256:") == Some(reference)
                || image.tags.contains(&tagged)
        })
    }

    /// The three lists `docker image ls`, `volume ls` and `ps -a` show, as the API answers.
    pub fn lists(&self) -> String {
        let images: Vec<Value> = self.images.iter().map(FakeImage::summary).collect();
        let volumes: Vec<Value> = self.volumes.iter().map(FakeVolume::json).collect();
        let containers: Vec<Value> = self.containers.iter().map(container_json).collect();
        format!(
            "{}\n{}\n{}",
            Value::Array(images),
            Value::Array(volumes),
            Value::Array(containers),
        )
    }

    /// Requests that change something.
    pub fn writes(&self) -> Vec<&str> {
        self.requests
            .iter()
            .map(String::as_str)
            .filter(|r| !r.starts_with("GET ") && !r.starts_with("HEAD "))
            .collect()
    }

    fn move_tag(&mut self, tag: &str, to: usize) {
        for (index, image) in self.images.iter_mut().enumerate() {
            if index != to {
                image.tags.retain(|t| t != tag);
            }
        }
        if !self.images[to].tags.iter().any(|t| t == tag) {
            self.images[to].tags.push(tag.to_owned());
        }
    }
}

fn container_json(container: &FakeContainer) -> Value {
    json!({
        "Id": container.id,
        "Names": [format!("/{}", container.name)],
        "Image": container.image,
        "State": if container.running { "running" } else { "created" },
        "Labels": container.labels,
        "Mounts": container.mounts.iter().map(|m| json!({
            "Type": "volume",
            "Name": m.volume,
            "Destination": m.target,
            "RW": !m.read_only,
        })).collect::<Vec<_>>(),
    })
}

fn container_inspect(state: &EngineState, container: &FakeContainer) -> Value {
    let spec = container.spec.as_object().cloned().unwrap_or_default();
    let mut config = spec.clone();
    config.remove("HostConfig");
    config.remove("NetworkingConfig");
    config
        .entry("Image")
        .or_insert_with(|| json!(container.image));
    let image_id = state
        .image(&container.image)
        .map_or_else(|| container.image.clone(), |image| image.id.clone());
    let mode = spec
        .get("HostConfig")
        .and_then(|h| h.get("NetworkMode"))
        .and_then(Value::as_str)
        .unwrap_or("bridge");
    let networks = spec
        .get("NetworkingConfig")
        .and_then(|n| n.get("EndpointsConfig"))
        .cloned()
        .unwrap_or_else(|| json!({ mode: {} }));
    json!({
        "Id": container.id,
        "Name": format!("/{}", container.name),
        "Image": image_id,
        "State": {"Running": container.running, "Status": if container.running { "running" } else { "created" }},
        "Config": config,
        "HostConfig": spec.get("HostConfig").cloned().unwrap_or_else(|| json!({})),
        "NetworkSettings": {"Networks": networks},
        "Mounts": container.mounts.iter().map(|m| json!({
            "Type": "volume",
            "Name": m.volume,
            "Source": format!("/var/lib/docker/volumes/{}/_data", m.volume),
            "Destination": m.target,
            "Driver": "local",
            "Mode": "",
            "RW": !m.read_only,
            "Propagation": "",
        })).collect::<Vec<_>>(),
    })
}

pub struct FakeEngine {
    pub state: Arc<Mutex<EngineState>>,
    pub host: Host,
    task: tokio::task::JoinHandle<()>,
}

impl FakeEngine {
    pub async fn start(state: EngineState) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(state));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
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
            host: format!("tcp://{address}").parse().unwrap(),
            task,
        }
    }

    pub fn engine(&self) -> Engine {
        Engine::connect(&self.host).unwrap()
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut EngineState) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }
}

impl Drop for FakeEngine {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn reply(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn raw(status: StatusCode, content_type: &str, body: Vec<u8>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("Content-Type", content_type)
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

fn not_found(what: &str) -> Response<Full<Bytes>> {
    reply(
        StatusCode::NOT_FOUND,
        json!({"message": format!("No such {what}")}),
    )
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

fn query(request: &Request<Incoming>) -> Vec<(String, String)> {
    request
        .uri()
        .query()
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
        .collect()
}

fn param<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

async fn handle(state: &Mutex<EngineState>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let method = request.method().clone();
    let path = decode(request.uri().path());
    let path = match path.strip_prefix("/v1.") {
        Some(rest) => rest
            .split_once('/')
            .map_or(String::new(), |(_, p)| format!("/{p}")),
        None => path,
    };
    let query = query(&request);
    let line = match request.uri().query() {
        Some(q) => format!("{method} {path}?{}", decode(q)),
        None => format!("{method} {path}"),
    };
    let Ok(body) = request
        .into_body()
        .collect()
        .await
        .map(|body| body.to_bytes())
    else {
        return raw(StatusCode::BAD_REQUEST, "text/plain", Vec::new());
    };
    let stalled = {
        let mut state = state.lock().unwrap();
        state.requests.push(line);
        let stall: &[String] = match method {
            Method::GET => &state.stall,
            Method::PUT => &state.stall_writes,
            _ => &[],
        };
        stall.iter().any(|stall| path.contains(stall.as_str()))
    };
    if stalled {
        std::future::pending::<()>().await;
    }
    let mut state = state.lock().unwrap();
    route(&mut state, &method, &path, &query, &body)
}

fn route(
    state: &mut EngineState,
    method: &Method,
    path: &str,
    query: &[(String, String)],
    body: &Bytes,
) -> Response<Full<Bytes>> {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method.clone(), segments.as_slice()) {
        (Method::GET, ["_ping"]) => raw(StatusCode::OK, "text/plain", b"OK".to_vec()),
        (Method::GET, ["info"]) => {
            let driver_status = if state.containerd {
                json!([["driver-type", "io.containerd.snapshotter.v1"]])
            } else {
                json!([["Backing Filesystem", "extfs"]])
            };
            reply(
                StatusCode::OK,
                json!({
                    "ID": state.id,
                    "Name": "fake",
                    "OperatingSystem": state.operating_system,
                    "OSType": "linux",
                    "ServerVersion": "24.0.7",
                    "Driver": if state.containerd { "overlayfs" } else { "overlay2" },
                    "DriverStatus": driver_status,
                }),
            )
        }
        (Method::GET, ["version"]) => reply(
            StatusCode::OK,
            json!({"ApiVersion": state.api_version, "Arch": "amd64", "Os": "linux", "Version": "24.0.7"}),
        ),
        (Method::GET, ["system", "df"]) if state.volume_sizes.is_empty() => not_found("endpoint"),
        (Method::GET, ["system", "df"]) => {
            let volumes: Vec<Value> = state
                .volume_sizes
                .iter()
                .map(|(name, size)| json!({"Name": name, "UsageData": {"Size": size, "RefCount": 1}}))
                .collect();
            reply(StatusCode::OK, json!({"Volumes": volumes}))
        }
        (Method::GET, ["images", "json"]) => {
            let label = label_filter(query);
            let images: Vec<Value> = state
                .images
                .iter()
                .filter(|i| label.as_ref().is_none_or(|l| i.labels.contains_key(l)))
                .map(FakeImage::summary)
                .collect();
            reply(StatusCode::OK, Value::Array(images))
        }
        (Method::GET, ["images", "get"]) => export(state, query),
        (Method::POST, ["images", "load"]) => load(state, body),
        (Method::POST, ["images", "create"]) => import(state, query),
        (Method::GET, ["images", name @ .., "json"]) => match state.image(&name.join("/")) {
            Some(image) => reply(StatusCode::OK, image.inspect()),
            None => not_found("image"),
        },
        (Method::POST, ["images", name @ .., "tag"]) => {
            let Some(index) = state.find_image(&name.join("/")) else {
                return not_found("image");
            };
            let tag = format!(
                "{}:{}",
                param(query, "repo").unwrap_or_default(),
                param(query, "tag").unwrap_or("latest"),
            );
            state.move_tag(&tag, index);
            reply(StatusCode::CREATED, json!({}))
        }
        (Method::DELETE, ["images", name @ ..]) => match state.find_image(&name.join("/")) {
            Some(index) => {
                state.images.remove(index);
                reply(StatusCode::OK, json!([]))
            }
            None => not_found("image"),
        },
        (Method::GET, ["volumes"]) => reply(
            StatusCode::OK,
            json!({"Volumes": state.volumes.iter().map(FakeVolume::json).collect::<Vec<_>>(), "Warnings": []}),
        ),
        (Method::POST, ["volumes", "create"]) => {
            let request: Value = serde_json::from_slice(body).unwrap();
            let name = request["Name"].as_str().unwrap().to_owned();
            if state.volume(&name).is_none() {
                let created_at = format!("2026-12-11T00:00:{:02}Z", state.tick());
                let mut volume = FakeVolume::new(&name, &created_at);
                volume.labels =
                    serde_json::from_value(request["Labels"].clone()).unwrap_or_default();
                volume.options =
                    serde_json::from_value(request["DriverOpts"].clone()).unwrap_or_default();
                state.volumes.push(volume);
            }
            reply(StatusCode::CREATED, state.volume(&name).unwrap().json())
        }
        (Method::GET, ["volumes", name]) => match state.volume(name) {
            Some(volume) => reply(StatusCode::OK, volume.json()),
            None => not_found("volume"),
        },
        (Method::DELETE, ["volumes", name]) => {
            if state.volume(name).is_none() {
                return not_found("volume");
            }
            if state
                .containers
                .iter()
                .any(|c| c.mounts.iter().any(|m| m.volume == *name))
            {
                return reply(StatusCode::CONFLICT, json!({"message": "volume is in use"}));
            }
            state.volumes.retain(|v| v.name != *name);
            raw(StatusCode::NO_CONTENT, "text/plain", Vec::new())
        }
        (Method::GET, ["containers", "json"]) => {
            let label = label_filter(query);
            let containers: Vec<Value> = state
                .containers
                .iter()
                .filter(|c| label.as_ref().is_none_or(|l| c.labels.contains_key(l)))
                .map(container_json)
                .collect();
            reply(StatusCode::OK, Value::Array(containers))
        }
        (Method::POST, ["containers", "create"]) => create_container(state, query, body),
        (Method::GET, ["containers", id, "json"]) => match state
            .containers
            .iter()
            .find(|c| c.id == *id || c.name == *id)
        {
            Some(container) => reply(StatusCode::OK, container_inspect(state, container)),
            None => not_found("container"),
        },
        (Method::GET, ["networks", name]) => {
            if ["bridge", "host", "none"].contains(name) || state.networks.iter().any(|n| n == name)
            {
                reply(StatusCode::OK, json!({"Name": name}))
            } else {
                not_found("network")
            }
        }
        (Method::DELETE, ["containers", id]) => {
            let Some(index) = state.containers.iter().position(|c| c.id == *id) else {
                return not_found("container");
            };
            let container = state.containers.remove(index);
            if param(query, "v") == Some("true") {
                for mount in container.mounts.iter().filter(|m| !m.named) {
                    state.volumes.retain(|v| v.name != mount.volume);
                }
            }
            raw(StatusCode::NO_CONTENT, "text/plain", Vec::new())
        }
        (Method::GET, ["containers", id, "archive"]) => read_archive(state, id),
        (Method::PUT, ["containers", id, "archive"]) => write_archive(state, id, body),
        _ => reply(
            StatusCode::NOT_IMPLEMENTED,
            json!({"message": format!("{method} {path} is not faked")}),
        ),
    }
}

fn label_filter(query: &[(String, String)]) -> Option<String> {
    param(query, "filters")
        .and_then(|filters| serde_json::from_str::<Value>(filters).ok())
        .and_then(|filters| filters["label"][0].as_str().map(str::to_owned))
}

fn create_container(
    state: &mut EngineState,
    query: &[(String, String)],
    body: &Bytes,
) -> Response<Full<Bytes>> {
    let request: Value = serde_json::from_slice(body).unwrap();
    let Some(image) = state.image(request["Image"].as_str().unwrap()).cloned() else {
        return not_found("image");
    };
    let host = &request["HostConfig"];
    let mut mounts = Vec::new();
    for mount in host["Mounts"].as_array().into_iter().flatten() {
        let volume = mount["Source"].as_str().unwrap().to_owned();
        if state.volume(&volume).is_none() {
            let created_at = format!("2026-12-11T00:01:{:02}Z", state.tick());
            state.volumes.push(FakeVolume::new(&volume, &created_at));
        }
        mounts.push(FakeMount {
            volume,
            target: mount["Target"].as_str().unwrap().to_owned(),
            read_only: mount["ReadOnly"].as_bool().unwrap_or(false),
            named: true,
        });
    }
    let tmpfs: Vec<String> = host["Tmpfs"]
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    for path in &image.volumes {
        if mounts.iter().any(|m| &m.target == path) || tmpfs.contains(path) {
            continue;
        }
        let tick = state.tick();
        let name = format!("{tick:064x}");
        let mut volume = FakeVolume::new(&name, &format!("2026-12-11T00:02:{tick:02}Z"));
        volume
            .labels
            .insert(ANONYMOUS_LABEL.to_owned(), String::new());
        state.volumes.push(volume);
        mounts.push(FakeMount {
            volume: name,
            target: path.clone(),
            read_only: false,
            named: false,
        });
    }
    let tick = state.tick();
    let id = format!("{tick:064x}").replacen('0', "c", 1);
    let name = param(query, "name").map_or_else(|| format!("helper_{tick}"), str::to_owned);
    if state.containers.iter().any(|c| c.name == name) {
        return reply(
            StatusCode::CONFLICT,
            json!({"message": format!("Conflict. The container name \"/{name}\" is already in use")}),
        );
    }
    state.containers.push(FakeContainer {
        id: id.clone(),
        name,
        image: image.id.clone(),
        labels: serde_json::from_value(request["Labels"].clone()).unwrap_or_default(),
        mounts,
        running: false,
        spec: request,
    });
    reply(StatusCode::CREATED, json!({"Id": id, "Warnings": []}))
}

fn mounted_volume<'a>(state: &'a EngineState, id: &str) -> Option<(&'a FakeMount, usize)> {
    let container = state.containers.iter().find(|c| c.id == id)?;
    let mount = container
        .mounts
        .iter()
        .find(|m| m.target == format!("/{MOUNT_DIR}"))?;
    let index = state.volumes.iter().position(|v| v.name == mount.volume)?;
    Some((mount, index))
}

fn read_archive(state: &EngineState, id: &str) -> Response<Full<Bytes>> {
    let Some((_, index)) = mounted_volume(state, id) else {
        return not_found("container");
    };
    let mut builder = tar::Builder::new(Vec::new());
    for (path, file) in &state.volumes[index].files {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(if file.dir {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_mode(file.mode);
        header.set_uid(file.uid);
        header.set_gid(file.uid);
        header.set_size(file.data.len() as u64);
        let name = if path.is_empty() {
            format!("{MOUNT_DIR}/")
        } else {
            format!("{MOUNT_DIR}/{path}")
        };
        builder
            .append_data(&mut header, name, file.data.as_slice())
            .unwrap();
    }
    raw(
        StatusCode::OK,
        "application/x-tar",
        builder.into_inner().unwrap(),
    )
}

fn write_archive(state: &mut EngineState, id: &str, body: &Bytes) -> Response<Full<Bytes>> {
    let Some((mount, index)) = mounted_volume(state, id) else {
        return not_found("container");
    };
    if mount.read_only {
        return reply(StatusCode::FORBIDDEN, json!({"message": "read-only mount"}));
    }
    let mut archive = tar::Archive::new(body.as_ref());
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let path = entry.path().unwrap().to_string_lossy().replace('\\', "/");
        let relative = path
            .strip_prefix(MOUNT_DIR)
            .unwrap_or(&path)
            .trim_matches('/')
            .to_owned();
        let header = entry.header().clone();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        state.volumes[index].files.insert(
            relative,
            FakeFile {
                dir: header.entry_type().is_dir(),
                mode: header.mode().unwrap(),
                uid: header.uid().unwrap(),
                data,
            },
        );
    }
    raw(StatusCode::OK, "text/plain", Vec::new())
}

/// `docker save` reduced to what the fake needs: one JSON document per requested name.
fn export(state: &mut EngineState, query: &[(String, String)]) -> Response<Full<Bytes>> {
    let mut exported = Vec::new();
    for (_, name) in query.iter().filter(|(k, _)| k == "names") {
        let Some(image) = state.image(name) else {
            return not_found("image");
        };
        let tag = (!image.id.ends_with(name.trim_start_matches("sha256:"))).then(|| {
            if name.rsplit('/').next().is_some_and(|l| l.contains(':')) {
                name.clone()
            } else {
                format!("{name}:latest")
            }
        });
        exported.push(json!({
            "config_id": image.config_id,
            "tag": tag,
            "volumes": image.volumes,
            "layers": image.layers,
            "created": image.created,
            "size": image.size,
        }));
    }
    let document = Value::Array(exported).to_string();
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(document.len() as u64);
    header.set_mode(0o644);
    builder
        .append_data(&mut header, "fake-images.json", document.as_bytes())
        .unwrap();
    raw(
        StatusCode::OK,
        "application/x-tar",
        builder.into_inner().unwrap(),
    )
}

fn load(state: &mut EngineState, body: &Bytes) -> Response<Full<Bytes>> {
    let mut archive = tar::Archive::new(body.as_ref());
    let mut document = String::new();
    for entry in archive.entries().unwrap() {
        entry.unwrap().read_to_string(&mut document).unwrap();
    }
    let exported: Vec<Value> = serde_json::from_str(&document).unwrap();
    let mut messages = String::new();
    for item in exported {
        let id = item["config_id"].as_str().unwrap().to_owned();
        let tag = item["tag"].as_str().map(str::to_owned);
        match &tag {
            Some(tag) => {
                messages.push_str(&json!({"stream": format!("Loaded image: {tag}\n")}).to_string())
            }
            None => messages
                .push_str(&json!({"stream": format!("Loaded image ID: {id}\n")}).to_string()),
        }
        messages.push('\n');
        if state.load_adds_nothing {
            continue;
        }
        let index = match state.images.iter().position(|image| image.id == id) {
            Some(index) => index,
            None => {
                state.images.push(FakeImage {
                    id: id.clone(),
                    config_id: id.clone(),
                    tags: Vec::new(),
                    volumes: serde_json::from_value(item["volumes"].clone()).unwrap(),
                    layers: serde_json::from_value(item["layers"].clone()).unwrap(),
                    created: item["created"].as_str().unwrap().to_owned(),
                    size: item["size"].as_i64().unwrap(),
                    labels: BTreeMap::new(),
                });
                state.images.len() - 1
            }
        };
        if let Some(tag) = tag {
            state.move_tag(&tag, index);
        }
    }
    raw(StatusCode::OK, "application/json", messages.into_bytes())
}

fn import(state: &mut EngineState, query: &[(String, String)]) -> Response<Full<Bytes>> {
    let tick = state.tick();
    let labels: HashMap<String, String> = query
        .iter()
        .filter(|(k, _)| k == "changes")
        .flat_map(|(_, changes)| changes.lines())
        .filter_map(|change| change.strip_prefix("LABEL "))
        .filter_map(|label| label.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let id = format!("sha256:{tick:064x}");
    state.images.push(FakeImage {
        id: id.clone(),
        config_id: id.clone(),
        tags: vec![format!(
            "{}:{}",
            param(query, "repo").unwrap_or_default(),
            param(query, "tag").unwrap_or("latest"),
        )],
        volumes: Vec::new(),
        layers: Vec::new(),
        created: "2026-12-11T00:00:00Z".to_owned(),
        size: 0,
        labels: labels.into_iter().collect(),
    });
    reply(StatusCode::OK, json!({"status": id}))
}

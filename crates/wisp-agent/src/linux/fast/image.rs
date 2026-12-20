//! Import a *flattened* image through Moby's public API on cache miss only.
//! The temporary container never starts. Nothing here opens Docker's data-root.

use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixStream,
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use wisp_agent_proto::daemon::DOCKER_SOCKET;

use super::cache;

const MAX_DATA: u64 = 256 << 20;
const MAX_ARCHIVE: u64 = MAX_DATA + (64 << 20);
const MAX_ENTRIES: usize = 32768;
const MAX_METADATA: u64 = 1 << 20;
const LABEL: &str = "io.wisp.fast.export";
const JOURNAL: &str = "pending-export.json";

fn invalid(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

pub(super) fn headers(reader: &mut impl BufRead, max: u64) -> io::Result<(u16, Option<u64>)> {
    let mut limited = reader.take(16 * 1024);
    let mut line = String::new();
    limited.read_line(&mut line)?;
    let mut words = line.split_ascii_whitespace();
    if !matches!(words.next(), Some("HTTP/1.0" | "HTTP/1.1")) {
        return Err(invalid("invalid Docker response"));
    }
    let status = words
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("invalid Docker status"))?;
    let mut length = None;
    loop {
        line.clear();
        limited.read_line(&mut line)?;
        if line == "\r\n" {
            return Ok((status, length));
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid Docker headers"))?;
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(invalid("unexpected transfer encoding on HTTP/1.0 export"));
        }
        if key.eq_ignore_ascii_case("content-length") {
            let bytes = value
                .trim()
                .parse::<u64>()
                .map_err(|_| invalid("invalid length"))?;
            if length.is_some() || bytes > max {
                return Err(invalid("invalid or excessive Docker response length"));
            }
            length = Some(bytes);
        }
    }
}

struct Body {
    reader: BufReader<UnixStream>,
    length: Option<u64>,
    consumed: u64,
    limit: u64,
    deadline: Instant,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.length == Some(self.consumed) || buf.is_empty() {
            return Ok(0);
        }
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let remaining = self.length.unwrap_or(self.limit + 1) - self.consumed;
        let size = buf.len().min(remaining as usize);
        let n = self.reader.read(&mut buf[..size])?;
        self.consumed += n as u64;
        if self.consumed > self.limit || (n == 0 && self.length.is_some()) {
            return Err(invalid("truncated or oversized Docker response"));
        }
        Ok(n)
    }
}

fn request(method: &str, uri: &str, data: &[u8], limit: u64) -> io::Result<(u16, Body)> {
    let mut stream = UnixStream::connect(DOCKER_SOCKET)?;
    let timeout = Some(Duration::from_secs(8));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    write!(
        stream,
        "{method} /v1.57{uri} HTTP/1.0\r\nHost: docker\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        data.len(),
    )?;
    stream.write_all(data)?;
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let (status, length) = headers(&mut reader, limit)?;
    Ok((
        status,
        Body {
            reader,
            length,
            consumed: 0,
            limit,
            deadline: Instant::now() + Duration::from_secs(45),
        },
    ))
}

fn json_body(mut body: Body) -> io::Result<Value> {
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn container_id(value: &Value) -> io::Result<&str> {
    value["Id"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| invalid("invalid Docker container ID"))
}

/// Recovery uses a random, journaled name plus a matching ownership label. Never force-delete
/// or remove anything a Docker user has started, renamed or replaced.
pub(super) fn recover(base: &Path, allow_missing: bool) -> io::Result<()> {
    let path = base.join(JOURNAL);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let (token, image): (String, String) =
        serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !cache::valid_id(&token) {
        return Err(invalid("invalid export journal"));
    }
    let name = format!("wisp-export-{token}");
    let (status, body) = request(
        "GET",
        &format!("/containers/{name}/json"),
        &[],
        MAX_METADATA,
    )?;
    match status {
        404 if allow_missing => {}
        // A timed-out POST can still be creating this container. Do not lose
        // its only ownership record, or overwrite it with another import.
        404 => {
            return Err(invalid(
                "export creation outcome unknown, retry or restart the fast engine",
            ));
        }
        200 => {
            let value = json_body(body)?;
            if value["Name"] != format!("/{name}")
                || value["Config"]["Labels"][LABEL] != token
                || value["State"]["Status"] != "created"
                || value["Image"] != image
            {
                return Err(invalid(
                    "the pending export container has changed, left untouched",
                ));
            }
            let id = container_id(&value)?;
            let (removed, _) = request(
                "DELETE",
                &format!("/containers/{id}?v=1"),
                &[],
                MAX_METADATA,
            )?;
            if !matches!(removed, 204 | 404) {
                return Err(io::Error::other(format!(
                    "Docker export cleanup returned {removed}",
                )));
            }
        }
        _ => {
            return Err(io::Error::other(format!(
                "Docker export inspection returned {status}",
            )));
        }
    }
    fs::remove_file(path)
}

pub(super) fn native_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    }
}

pub(super) fn check_image(metadata: &Value, id: &str) -> io::Result<()> {
    if metadata["Id"] != id
        || metadata["Os"] != "linux"
        || metadata["Architecture"] != native_arch()
    {
        return Err(invalid("fast tasks require the exact native Linux image"));
    }
    if metadata["Size"].as_u64().is_none_or(|n| n > MAX_DATA) {
        return Err(invalid("task image size is missing or exceeds 256 MiB"));
    }
    // Docker can populate anonymous volumes during create, before the export
    // byte limit has any effect. Do not allocate them in the first place.
    let config = &metadata["Config"];
    let volumes = &config["Volumes"];
    if !config.is_object()
        || !(volumes.is_null() || volumes.as_object().is_some_and(|v| v.is_empty()))
    {
        return Err(invalid(
            "fast tasks require an image without declared volumes",
        ));
    }
    Ok(())
}

fn check_stop(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        return Err(io::Error::other("image preparation cancelled"));
    }
    Ok(())
}

// tar can consume an entire file, extended header or trailer between entries.
// Interrupted would make io::copy retry indefinitely on a cancelled transfer.
struct Export<'a, R> {
    reader: R,
    stop: &'a AtomicBool,
}

impl<R: Read> Read for Export<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_stop(self.stop)?;
        self.reader.read(buf)
    }
}

pub(super) fn inspect(image: &str) -> io::Result<()> {
    let (status, body) = request("GET", &format!("/images/{image}/json"), &[], MAX_METADATA)?;
    if status != 200 {
        return Err(io::Error::other(format!(
            "cannot inspect local image (Docker {status})",
        )));
    }
    check_image(&json_body(body)?, image)
}

pub(super) fn import(base: &Path, root: &Path, image: &str, stop: &AtomicBool) -> io::Result<()> {
    recover(base, false)?;
    check_stop(stop)?;
    inspect(image)?;
    check_stop(stop)?;
    let token = cache::new_id()?;
    let data = json!({
        "Image": image,
        "Entrypoint": ["/bin/true"],
        "Cmd": [],
        "Labels": { (LABEL): token },
        "HostConfig": { "NetworkMode": "none", "Runtime": "runc" }
    });
    let encoded = serde_json::to_vec(&data).map_err(io::Error::other)?;
    let temporary = base.join("export.tmp");
    let mut journal = File::create(&temporary)?;
    serde_json::to_writer(&mut journal, &(&token, image)).map_err(io::Error::other)?;
    journal.sync_all()?;
    fs::rename(temporary, base.join(JOURNAL))?;
    File::open(base)?.sync_all()?;
    let uri = format!("/containers/create?name=wisp-export-{token}");
    // A transport failure here leaves the journal for a later recovery.
    let (status, body) = request("POST", &uri, &encoded, MAX_METADATA)?;
    let exported = (|| {
        if status != 201 {
            return Err(io::Error::other(format!(
                "cannot prepare local image (Docker {status})",
            )));
        }
        let metadata = json_body(body)?;
        let id = container_id(&metadata)?;
        check_stop(stop)?;
        let (status, body) = request("GET", &format!("/containers/{id}/export"), &[], MAX_ARCHIVE)?;
        if status != 200 {
            return Err(io::Error::other(format!(
                "cannot export local image (Docker {status})",
            )));
        }
        extract(body, root, stop)
    })();
    recover(base, true)?;
    exported
}

fn relative(path: &Path) -> io::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for (depth, part) in path.components().enumerate() {
        if depth > 64 {
            return Err(invalid("image path too deep"));
        }
        match part {
            Component::CurDir => {}
            Component::Normal(name) => clean.push(name),
            _ => return Err(invalid("non-relative image path")),
        }
    }
    Ok(clean)
}

fn parents(root: &Path, path: &Path, count: &mut usize) -> io::Result<()> {
    let mut directory = root.to_path_buf();
    for name in path.iter() {
        directory.push(name);
        match fs::symlink_metadata(&directory) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(invalid("non-directory parent in image")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                *count += 1;
                if *count > MAX_ENTRIES {
                    return Err(invalid("too many image directories"));
                }
                fs::create_dir(&directory)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Materialize files in an empty private directory. Symlinks are inert until all regular files
/// and hard links have been placed. No host paths are resolved through image-provided links.
pub(super) fn extract(reader: impl Read, root: &Path, stop: &AtomicBool) -> io::Result<()> {
    let mut archive = tar::Archive::new(Export { reader, stop });
    let mut regular = std::collections::HashSet::new();
    let mut dirs = Vec::new();
    let mut links = Vec::new();
    let mut bytes = 0u64;
    let mut directories = 0;
    for (index, item) in archive.entries()?.enumerate() {
        check_stop(stop)?;
        if index >= MAX_ENTRIES {
            return Err(invalid("too many entries in image"));
        }
        let mut item = item?;
        let name = relative(&item.path()?)?;
        let kind = item.header().entry_type();
        let mode = item.header().mode()? & 0o777;
        if name.as_os_str().is_empty() {
            if kind.is_dir() {
                continue;
            }
            return Err(invalid("empty image filename"));
        }
        if ["dev", "proc", "tmp"].iter().any(|d| name == Path::new(d)) && !kind.is_dir() {
            return Err(invalid("unsafe mount target in task image"));
        }
        let target = root.join(&name);
        parents(
            root,
            name.parent().unwrap_or(Path::new("")),
            &mut directories,
        )?;
        if kind.is_dir() {
            parents(root, &name, &mut directories)?;
            dirs.push((target, mode));
        } else if kind.is_file() {
            bytes = bytes.saturating_add(item.size());
            if bytes > MAX_DATA {
                return Err(invalid("expanded image exceeds 256 MiB"));
            }
            let mut file = File::create_new(&target)?;
            if io::copy(&mut item, &mut file)? != item.size() {
                return Err(invalid("truncated image file"));
            }
            file.set_permissions(fs::Permissions::from_mode(mode))?;
            regular.insert(name);
        } else if kind.is_symlink() || kind.is_hard_link() {
            let to = item
                .link_name()?
                .ok_or_else(|| invalid("missing link target"))?
                .into_owned();
            if to.as_os_str().is_empty() || to.as_os_str().len() > 4096 {
                return Err(invalid("invalid image link"));
            }
            links.push((target, to, kind.is_hard_link()));
        } else {
            return Err(invalid("unsupported special file in task image"));
        }
    }
    // tar also accepts EOF at a header boundary. Require Docker's second end block and reject
    // any trailing error text so an interrupted export can never enter the cache.
    let mut tail = archive.into_inner().take(65537);
    let mut padding = Vec::new();
    tail.read_to_end(&mut padding)?;
    if regular.is_empty()
        || !(512..=65536).contains(&padding.len())
        || padding.len() % 512 != 0
        || padding.iter().any(|b| *b != 0)
    {
        return Err(invalid("incomplete or empty Docker export"));
    }
    for (target, to, hard) in &links {
        check_stop(stop)?;
        if *hard {
            let source = relative(to)?;
            if !regular.contains(&source) {
                return Err(invalid("unknown hardlink target in image"));
            }
            fs::hard_link(root.join(source), target)?;
        }
    }
    for (target, to, hard) in links {
        check_stop(stop)?;
        if !hard {
            symlink(to, target)?;
        }
    }
    for name in ["dev", "proc", "tmp"] {
        parents(root, Path::new(name), &mut directories)?;
    }
    for (directory, mode) in dirs.into_iter().rev() {
        check_stop(stop)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
    }
    fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

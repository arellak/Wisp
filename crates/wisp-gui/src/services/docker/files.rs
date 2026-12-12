//! Container archives work without a running process or utilities in the image.
pub mod explorer;
pub mod inspect;

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use bollard::{
    Docker, body_try_stream,
    query_parameters::{DownloadFromContainerOptions, UploadToContainerOptions},
};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use tokio::{io::AsyncReadExt, runtime::Handle};

const MAX_BYTES: u64 = 1 << 30;
const MAX_ENTRIES: usize = 100_000;
const LIMIT: &str = "Archive too large (1 GiB or 100,000 entries). Choose a smaller directory.";
type Modes = HashMap<PathBuf, u32>;

#[derive(Debug)]
pub struct Item {
    pub name: String,
    pub directory: bool,
    pub regular: bool,
    pub mode: u32,
}

pub enum Action {
    Browse,
    Explore,
    Download { directory: PathBuf },
    Upload(PathBuf),
    Inspect(inspect::Task),
}

pub enum Response {
    List(Vec<Item>),
    Snapshot(explorer::Snapshot),
    Saved(PathBuf),
    Uploaded,
    Inspected(inspect::View),
}

#[derive(Default)]
pub struct Files {
    // Windows cannot represent POSIX modes. Retain them for a round trip in this session.
    modes: Modes,
}

impl Files {
    pub async fn run(
        &mut self,
        docker: Docker,
        id: String,
        path: String,
        action: Action,
    ) -> io::Result<Response> {
        if let Action::Inspect(task) = action {
            return inspect::run(&docker, &id, &path, task)
                .await
                .map(Response::Inspected);
        }
        if let Action::Upload(source) = action {
            let modes = std::mem::take(&mut self.modes);
            let (archive, modes) =
                tokio::task::spawn_blocking(move || (pack(&source, &modes), modes)).await?;
            self.modes = modes;
            let file = tokio::fs::File::from_std(archive?);
            let chunks = stream::try_unfold(file, |mut file| async move {
                let mut buf = vec![0; 128 * 1024];
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    return Ok(None);
                }
                buf.truncate(n);
                Ok(Some((Bytes::from(buf), file)))
            });
            let options = UploadToContainerOptions {
                path,
                no_overwrite_dir_non_dir: Some("true".into()),
                copy_uidgid: None,
            };
            docker
                .upload_to_container(&id, Some(options), body_try_stream(chunks))
                .await
                .map_err(io::Error::other)?;
            return Ok(Response::Uploaded);
        }
        let (response, modes) = tokio::task::spawn_blocking(move || {
            let path = if matches!(action, Action::Browse | Action::Explore) {
                format!("{}/.", path.trim_end_matches('/'))
            } else {
                path
            };
            let reader = archive_reader(&docker, &id, path, None);
            let mut limited = reader.take(MAX_BYTES);
            let result = read_archive(&mut limited, action);
            if limited.limit() == 0 {
                return Err(io::Error::other(LIMIT));
            }
            result
        })
        .await??;
        if !modes.is_empty() {
            if self.modes.len() + modes.len() > MAX_ENTRIES {
                self.modes.clear();
            }
            self.modes.extend(modes);
        }
        Ok(response)
    }
}

// Only call on a blocking worker, so the async runtime continues serving the GUI.
pub(super) fn archive_reader<'a>(
    docker: &'a Docker,
    id: &'a str,
    path: String,
    deadline: Option<tokio::time::Instant>,
) -> impl Read + 'a {
    let mut chunks =
        docker.download_from_container(id, Some(DownloadFromContainerOptions { path }));
    let runtime = Handle::current();
    let mut pending = Bytes::new();
    Reader(move |buf: &mut [u8]| {
        while pending.is_empty() {
            let next = match deadline {
                Some(at) => runtime
                    .block_on(async { tokio::time::timeout_at(at, chunks.next()).await })
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "Volume scan timed out")
                    })?,
                None => runtime.block_on(chunks.next()),
            };
            let Some(chunk) = next else {
                return Ok(0);
            };
            pending = chunk.map_err(io::Error::other)?;
        }
        let n = buf.len().min(pending.len());
        buf[..n].copy_from_slice(&pending.split_to(n));
        Ok(n)
    })
}

struct Reader<F>(F);

impl<F: FnMut(&mut [u8]) -> io::Result<usize>> Read for Reader<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (self.0)(buf)
    }
}

fn component(name: &str) -> io::Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            s.chars().count() == 1
                && s.contains([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
                ])
        })
    });
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
        || device
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$",
        )
    {
        return Err(io::Error::other(format!(
            "Cannot represent '{name}' on Windows",
        )));
    }
    Ok(())
}

fn read_archive(reader: impl Read, action: Action) -> io::Result<(Response, Modes)> {
    if matches!(action, Action::Explore) {
        return Ok((Response::Snapshot(explorer::build(reader)?), Modes::new()));
    }
    let folder = if let Action::Download { directory } = action {
        fs::create_dir_all(&directory)?;
        Some(
            tempfile::Builder::new()
                .prefix("Wisp-")
                .tempdir_in(directory)?,
        )
    } else {
        None
    };
    let mut modes = Modes::new();
    let mut items = BTreeMap::new();
    let mut budget = MAX_BYTES;
    let mut archive = tar::Archive::new(reader);
    for (index, entry) in archive.entries()?.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(io::Error::other(LIMIT));
        }
        let mut entry = entry?;
        let bytes = entry.path_bytes();
        let name = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
        let name = name
            .strip_prefix("./")
            .unwrap_or(name)
            .trim_end_matches('/');
        if name == "." || name.is_empty() {
            continue;
        }
        let kind = entry.header().entry_type();
        let mode = entry.header().mode()? & 0o777;
        if let Some(dir) = &folder {
            let mut dest = dir.path().to_owned();
            for part in name.split('/') {
                component(part)?;
                dest.push(part);
            }
            if kind.is_dir() {
                fs::create_dir_all(&dest)?;
            } else if kind.is_file() {
                budget = budget
                    .checked_sub(entry.size())
                    .ok_or_else(|| io::Error::other(LIMIT))?;
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut out = File::create_new(&dest)?;
                let expected = entry.size();
                if io::copy(&mut entry, &mut out)? != expected {
                    return Err(io::Error::other("Incomplete file"));
                }
            } else {
                return Err(io::Error::other("Cannot extract links or special files"));
            }
            modes.insert(dest, mode);
        } else if !name.contains('/') {
            items.insert(
                name.to_owned(),
                Item {
                    name: name.into(),
                    directory: kind.is_dir(),
                    regular: kind.is_file(),
                    mode,
                },
            );
        }
    }
    if let Some(folder) = folder {
        if modes.is_empty() {
            return Err(io::Error::other("Empty download"));
        }
        Ok((Response::Saved(folder.keep()), modes))
    } else {
        Ok((Response::List(items.into_values().collect()), modes))
    }
}

fn pack(source: &Path, modes: &Modes) -> io::Result<File> {
    use std::io::Seek;
    let base = source
        .parent()
        .ok_or_else(|| io::Error::other("Choose a file or folder"))?;
    let mut archive = tar::Builder::new(tempfile::tempfile()?);
    let mut pending = vec![source.to_owned()];
    let mut count = 0;
    let mut budget = MAX_BYTES;
    while let Some(path) = pending.pop() {
        count += 1;
        let meta = fs::symlink_metadata(&path)?;
        if fs::read_link(&path).is_ok() || (!meta.is_dir() && !meta.is_file()) {
            return Err(io::Error::other("Cannot upload links or special files"));
        }
        let name = path.strip_prefix(base).map_err(io::Error::other)?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(modes.get(&path).copied().unwrap_or(if meta.is_dir() {
            0o755
        } else {
            0o644
        }));
        if meta.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            archive.append_data(&mut header, name, io::empty())?;
            for child in fs::read_dir(&path)? {
                if pending.len() + count >= MAX_ENTRIES {
                    return Err(io::Error::other(LIMIT));
                }
                pending.push(child?.path());
            }
        } else {
            budget = budget
                .checked_sub(meta.len())
                .ok_or_else(|| io::Error::other(LIMIT))?;
            header.set_size(meta.len());
            let mut file = File::open(&path)?.take(meta.len());
            archive.append_data(&mut header, name, &mut file)?;
            if file.limit() != 0 {
                return Err(io::Error::other("File changed during upload"));
            }
        }
    }
    let mut file = archive.into_inner()?;
    file.flush()?;
    file.rewind()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_archive_round_trip_preserves_content_and_mode() {
        let home = tempfile::tempdir().unwrap();
        let source = home.path().join("project");
        fs::create_dir_all(source.join("bin")).unwrap();
        let script = source.join("bin/tool");
        fs::write(&script, b"hello\n").unwrap();
        let modes = Modes::from([(script, 0o751)]);
        let (Response::List(items), _) =
            read_archive(pack(&source, &modes).unwrap(), Action::Browse).unwrap()
        else {
            panic!()
        };
        assert_eq!(items.len(), 1);
        assert!(items[0].directory);
        let (Response::Saved(folder), saved) = read_archive(
            pack(&source, &modes).unwrap(),
            Action::Download {
                directory: home.path().into(),
            },
        )
        .unwrap() else {
            panic!()
        };
        let mut archive = tar::Archive::new(pack(&folder.join("project"), &saved).unwrap());
        let mut file = archive
            .entries()
            .unwrap()
            .map(Result::unwrap)
            .find(|e| e.path().unwrap() == Path::new("project/bin/tool"))
            .unwrap();
        assert_eq!(file.header().mode().unwrap(), 0o751);
        let mut body = String::new();
        file.read_to_string(&mut body).unwrap();
        assert_eq!(body, "hello\n");
    }

    #[test]
    fn rejects_windows_aliases_and_links() {
        for name in [
            "..",
            ".",
            "",
            r"sub\file",
            "file:ads",
            "nul.txt",
            "com¹",
            "dir.",
            "a/b",
        ] {
            assert!(component(name).is_err(), "{name}");
        }
        let home = tempfile::tempdir().unwrap();
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        archive
            .append_link(&mut header, "link", "../outside")
            .unwrap();
        let tar = archive.into_inner().unwrap();
        assert!(
            read_archive(
                &tar[..],
                Action::Download {
                    directory: home.path().into()
                }
            )
            .is_err(),
        );
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}

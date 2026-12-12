use std::io::{self, Read};

use bollard::{
    Docker,
    exec::{CreateExecOptions, StartExecResults},
    query_parameters::DownloadFromContainerOptions,
};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

const LIMIT: usize = 64 * 1024;
const INVALID: &str = "Choose one regular UTF-8 text file up to 64 KiB.";
const STALE: &str = "The file changed or disappeared. Reopen it and compare your edits.";
const DENIED: &str = "Cannot modify this file. Check permissions, ownership, links and mounts.";
const FAILED: &str = "Cannot apply the change. Check permissions and that /bin/sh and standard file tools are installed.";

fn validate_path(path: &str) -> io::Result<&str> {
    let relative = path
        .strip_prefix('/')
        .ok_or_else(|| io::Error::other(INVALID))?;
    if relative.split('/').any(|p| matches!(p, "." | ".." | ""))
        || path.chars().any(char::is_control)
        || ["proc", "dev", "sys"].contains(&relative.split('/').next().unwrap_or_default())
        || matches!(path, "/etc/hosts" | "/etc/hostname" | "/etc/resolv.conf")
    {
        return Err(io::Error::other(
            "Select a regular file outside system directories.",
        ));
    }
    Ok(relative.rsplit('/').next().unwrap_or_default())
}

fn validate_content(content: &str) -> io::Result<()> {
    if content.len() > LIMIT
        || content
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return Err(io::Error::other(INVALID));
    }
    Ok(())
}

fn digest(content: &str) -> String {
    Sha256::digest(content.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn unpack(bytes: &[u8], name: &str) -> io::Result<(String, String)> {
    let mut archive = tar::Archive::new(bytes);
    let mut entries = archive.entries()?;
    let mut entry = entries.next().ok_or_else(|| io::Error::other(STALE))??;
    let header = entry.header();
    let mode = header.mode()? & 0o7777;
    let path = entry.path_bytes();
    if !header.entry_type().is_file()
        || path.strip_prefix(b"./").unwrap_or(&path) != name.as_bytes()
        || entry.size() > LIMIT as u64
        || mode & 0o7000 != 0
    {
        return Err(io::Error::other(INVALID));
    }
    let (uid, gid) = (header.uid()?, header.gid()?);
    let expected = entry.size();
    let mut content = String::new();
    entry
        .read_to_string(&mut content)
        .map_err(|_| io::Error::other(INVALID))?;
    if content.len() as u64 != expected || entries.next().is_some() {
        return Err(io::Error::other(INVALID));
    }
    validate_content(&content)?;
    let revision = format!("{} {uid}:{gid} {mode:o}", digest(&content));
    Ok((revision, content))
}

pub(super) async fn read(docker: &Docker, id: &str, path: &str) -> io::Result<(String, String)> {
    let name = validate_path(path)?;
    let options = DownloadFromContainerOptions { path: path.into() };
    let mut chunks = docker.download_from_container(id, Some(options));
    let mut bytes = vec![];
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| {
            io::Error::other("Cannot read the file. Check permissions and refresh.")
        })?;
        if bytes.len() + chunk.len() > LIMIT + 16 * 1024 {
            return Err(io::Error::other(INVALID));
        }
        bytes.extend_from_slice(&chunk);
    }
    unpack(&bytes, name).map_err(|_| io::Error::other(INVALID))
}

fn payload(
    path: &str,
    revision: &str,
    current: &str,
    replacement: Option<&str>,
) -> io::Result<String> {
    validate_path(path)?;
    if revision != current {
        return Err(io::Error::other(STALE));
    }
    if let Some(content) = replacement {
        validate_content(content)?;
        let digest = digest(content);
        Ok(format!(
            "{revision} {} {digest}\n{path}\n{content}",
            content.len(),
        ))
    } else {
        Ok(format!("{revision} delete -\n{path}\n"))
    }
}

fn options() -> CreateExecOptions<&'static str> {
    CreateExecOptions {
        attach_stdin: Some(true),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        cmd: Some(vec!["/bin/sh", "-c", include_str!("apply.sh")]),
        working_dir: Some("/"),
        ..Default::default()
    }
}

pub(super) async fn apply(
    docker: &Docker,
    id: &str,
    path: &str,
    revision: &str,
    replacement: Option<&str>,
) -> io::Result<()> {
    let (current, _) = read(docker, id, path).await?;
    let input_bytes = payload(path, revision, &current, replacement)?;
    let fail = |_| io::Error::other(FAILED);
    let exec = docker.create_exec(id, options()).await.map_err(fail)?;
    let StartExecResults::Attached {
        mut input,
        mut output,
    } = docker.start_exec(&exec.id, None).await.map_err(fail)?
    else {
        return Err(io::Error::other(FAILED));
    };
    // Read errors and file contents must never enter a diagnostic or the exec arguments.
    let send = async { input.write_all(input_bytes.as_bytes()).await };
    let drain = async {
        while let Some(chunk) = output.next().await {
            chunk.map_err(fail)?;
        }
        Ok::<_, io::Error>(())
    };
    let (sent, drained) = tokio::join!(send, drain);
    drained?;
    let status = docker.inspect_exec(&exec.id).await.map_err(fail)?;
    match status.exit_code {
        Some(0) if status.running == Some(false) && sent.is_ok() => Ok(()),
        Some(41) => Err(io::Error::other(STALE)),
        Some(42) => Err(io::Error::other(DENIED)),
        _ => Err(io::Error::other(FAILED)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(content: &[u8], kind: tar::EntryType, mode: u32) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(content.len() as u64);
        header.set_mode(mode);
        header.set_uid(1000);
        header.set_gid(101);
        builder.append_data(&mut header, "config", content).unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn editor_rejects_binary_oversized_special_and_misdirected_entries() {
        for bytes in [vec![0xff], b"a\0b".to_vec(), vec![b'x'; LIMIT + 1]] {
            assert!(unpack(&archive(&bytes, tar::EntryType::Regular, 0o640), "config").is_err());
        }
        for kind in [
            tar::EntryType::Symlink,
            tar::EntryType::Link,
            tar::EntryType::Directory,
        ] {
            assert!(unpack(&archive(b"", kind, 0o644), "config").is_err());
        }
        assert!(unpack(&archive(b"", tar::EntryType::Regular, 0o4755), "config").is_err());
        assert!(unpack(&archive(b"", tar::EntryType::Regular, 0o644), "other").is_err());
        for path in [
            "/",
            "/x//y",
            "/x/../y",
            "/etc/hosts",
            "/proc/self/fd/1",
            "/x\ny",
        ] {
            assert!(validate_path(path).is_err());
        }
    }

    #[test]
    fn edit_and_delete_compare_content_and_mode_and_keep_input_off_the_command_line() {
        let read =
            |s: &[u8], mode| unpack(&archive(s, tar::EntryType::Regular, mode), "config").unwrap();
        let (revision, content) = read(b"private\n", 0o640);
        assert!(revision.ends_with(" 1000:101 640"));
        for changed in [read(b"changed", 0o640).0, read(b"private\n", 0o644).0] {
            for op in [None, Some("edited")] {
                assert!(payload("/config", &revision, &changed, op).is_err());
            }
        }
        let path = "/config '$(echo no)'";
        let input = payload(path, &revision, &revision, Some(&content)).unwrap();
        assert!(input.ends_with(&format!("\n{path}\n{content}")));
        let cmd = options().cmd.unwrap().join(" ");
        assert!(!cmd.contains("private") && !cmd.contains(path));
        assert!(
            payload(path, &revision, &revision, None)
                .unwrap()
                .contains(" delete "),
        );
    }
}

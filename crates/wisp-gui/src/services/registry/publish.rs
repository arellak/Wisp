use std::{future::Future, process::Stdio};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::oneshot,
};

use super::{Client, Result, server};
use crate::state::reference::parse_tag_target;

const INVALID: &str = "Select a tagged image. Tag untagged images before pushing.";
const STALE: &str = "The local tag changed or disappeared. Refresh Images and confirm it again.";
const FAILED: &str = "Could not push the image. Check the registry, login and engine, then retry.";
const CANCELLED: &str = "Push cancelled. Check the registry in case the tag was already published.";

pub(crate) fn destination(reference: &str) -> Option<String> {
    let image = parse_tag_target(reference).ok()?;
    if image.tag.is_none()
        || reference.trim() != reference
        || matches!(image.repository.as_str(), "sha256" | "sha512")
        || server(image.registry()).is_err()
    {
        return None;
    }
    Some(image.canonical())
}

fn failure(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if has(&[
        "denied",
        "unauthorized",
        "authentication required",
        "no basic auth credentials",
    ]) {
        Some("Access denied. Log in under Registries and check write access to this repository.")
    } else if has(&["x509", "certificate", "https client"]) {
        Some("Check the registry address and its TLS certificate.")
    } else if has(&["timeout", "timed out", "connection refused", "no such host"]) {
        Some("Cannot reach the registry. Check its address and your connection.")
    } else if has(&["unsupported", "not implemented", "method not allowed"]) {
        Some("This registry does not support this push. Check the repository and image format.")
    } else if has(&["tag does not exist", "does not exist locally"]) {
        Some(STALE)
    } else {
        None
    }
}

// Docker and the registry can return private or unbounded text. Keep only a
// bounded line prefix and publish fixed descriptions and layer counts.
async fn consume(
    mut stream: impl AsyncRead + Unpin,
    mut progress: impl FnMut(usize),
) -> Result<Option<&'static str>> {
    let mut buffer = [0; 4096];
    let mut line = Vec::new();
    let mut completed = 0;
    let mut reason = None;
    loop {
        let n = stream.read(&mut buffer).await.map_err(|_| FAILED)?;
        for &byte in buffer[..n].iter().chain((n == 0).then_some(&b'\n')) {
            if matches!(byte, b'\n' | b'\r') {
                let text = String::from_utf8_lossy(&line);
                reason = reason.or_else(|| failure(&text));
                if text.ends_with(": Pushed") || text.ends_with(": Layer already exists") {
                    completed += 1;
                    progress(completed);
                }
                line.clear();
            } else if line.len() < buffer.len() {
                line.push(byte);
            }
        }
        if n == 0 {
            return Ok(reason);
        }
    }
}

async fn cancellable(
    cancel: oneshot::Receiver<()>,
    operation: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = cancel => Err(CANCELLED),
        result = operation => result,
    }
}

async fn transfer(
    wait: impl Future<Output = Result<bool>>,
    stdout: impl AsyncRead + Unpin,
    stderr: impl AsyncRead + Unpin,
    mut progress: impl FnMut(usize),
) -> Result<()> {
    progress(0);
    let (success, output, error) =
        tokio::try_join!(wait, consume(stdout, progress), consume(stderr, |_| {}),)?;
    if success {
        Ok(())
    } else {
        Err(error.or(output).unwrap_or(FAILED))
    }
}

impl Client {
    fn push_command(&self, reference: &str) -> Result<Command> {
        destination(reference).ok_or(INVALID)?;
        let mut cmd = self.docker(&self.config);
        cmd.args(["image", "push", "--", reference])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(cmd)
    }

    pub(crate) async fn publish(
        &self,
        reference: &str,
        id: &str,
        cancel: oneshot::Receiver<()>,
        progress: impl FnMut(usize),
    ) -> Result<()> {
        cancellable(cancel, async {
            let mut push = self.push_command(reference)?;
            let inspect = self
                .docker(&self.config)
                .args(["image", "inspect", "--format", "{{.Id}}", "--", reference])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .output()
                .await
                .map_err(|_| FAILED)?;
            if !inspect.status.success()
                || id.is_empty()
                || String::from_utf8_lossy(&inspect.stdout).trim() != id
            {
                return Err(STALE);
            }

            // Both CLI commands inherit kill_on_drop from hidden(). Cancelling
            // the job drops the active command, closing its Docker API request.
            let mut child = push.spawn().map_err(|_| FAILED)?;
            let stdout = child.stdout.take().ok_or(FAILED)?;
            let stderr = child.stderr.take().ok_or(FAILED)?;
            transfer(
                async {
                    child
                        .wait()
                        .await
                        .map(|status| status.success())
                        .map_err(|_| FAILED)
                },
                stdout,
                stderr,
                progress,
            )
            .await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_requires_one_explicit_tag_and_uses_the_login_config() {
        for invalid in [
            "",
            "repo",
            "host:5000/repo",
            "repo:tag ",
            "--all-tags",
            "sha256:0123",
            "<none>:<none>",
            "user:secret@host/app:v1",
            "demo@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(destination(invalid).is_none(), "{invalid}");
        }
        assert_eq!(
            destination("team/app:demo").as_deref(),
            Some("docker.io/team/app:demo"),
        );
        let client = Client {
            bin: "bin".into(),
            host: "npipe:////./pipe/test".into(),
            config: "docker-config".into(),
        };
        let tag = "registry.example:5000/private/app:v2";
        assert_eq!(destination(tag).as_deref(), Some(tag));
        let cmd = client.push_command(tag).unwrap();
        let cmd = cmd.as_std();
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(args, ["--host", &client.host, "image", "push", "--", tag]);
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "DOCKER_CONFIG"
                    && value == Some(client.config.as_os_str())),
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "DOCKER_CONTEXT" && value.is_none()),
        );
    }

    #[tokio::test]
    async fn progress_and_failures_never_echo_registry_output() {
        let mut counts = Vec::new();
        let output = b"a: Pushed\r\nb: Layer already exists\nprivate-token denied";
        let result = transfer(async { Ok(true) }, &output[..], &b""[..], |n| {
            counts.push(n)
        })
        .await;
        assert_eq!(counts, [0, 1, 2]);
        assert_eq!(result, Ok(()));
        let error = transfer(async { Ok(false) }, &b""[..], &output[..], |_| {})
            .await
            .unwrap_err();
        assert_eq!(Some(error), failure("unauthorized"));
        assert!(!error.contains("private-token"));
        assert!(failure("unsupported").is_some());
        assert_eq!(failure("arbitrary server data"), None);
    }

    #[tokio::test]
    async fn cancellation_takes_precedence_over_dispatch() {
        let (stop, cancelled) = oneshot::channel();
        stop.send(()).unwrap();
        assert_eq!(
            cancellable(cancelled, async { panic!("dispatched") }).await,
            Err(CANCELLED),
        );
        let (_hold, cancelled) = oneshot::channel();
        assert_eq!(cancellable(cancelled, async { Ok(()) }).await, Ok(()));
    }

    #[tokio::test]
    async fn cancellation_drops_an_active_transfer() {
        let (stop, cancelled) = oneshot::channel();
        let (active, dropped) = oneshot::channel::<()>();
        let result = cancellable(cancelled, async move {
            stop.send(()).unwrap();
            let _guard = active;
            std::future::pending().await
        })
        .await;
        assert_eq!(result, Err(CANCELLED));
        assert!(dropped.await.is_err());
    }
}

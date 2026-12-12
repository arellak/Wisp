//! Buildx runs against the same relay as the GUI, independent of the selected Docker context.
use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

use super::compose::{ProcessEvent, ProcessRunner, cli::CommandLine};
use crate::state::{logs::LogSource, timestamp::Timestamp};
use futures_util::StreamExt;
use serde_json::Value;
use wisp_core::Paths;

mod lifecycle;
pub use lifecycle::BuilderAction;

const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_RECORDS: usize = 100;

#[derive(Debug, PartialEq)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub summary: String,
}

fn records(text: &str) -> Result<Vec<Record>, String> {
    text.lines()
        .filter(|s| !s.trim().is_empty())
        .take(MAX_RECORDS)
        .map(|line| {
            let json: Value =
                serde_json::from_str(line).map_err(|e| format!("Invalid Buildx history: {e}"))?;
            let reference = json["ref"].as_str().ok_or("Missing build reference")?;
            let id = reference.rsplit('/').next().unwrap_or_default();
            if id.is_empty()
                || id.starts_with('-')
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err("Invalid build reference".into());
            }
            let name = json["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            let status = json["status"].as_str().unwrap_or("unknown");
            let start = json["created_at"].as_str().and_then(Timestamp::parse);
            let end = json["completed_at"].as_str().and_then(Timestamp::parse);
            let duration = start
                .and_then(|t| {
                    end.map_or_else(SystemTime::now, Timestamp::to_system)
                        .duration_since(t.to_system())
                        .ok()
                })
                .map_or_else(|| "—".into(), |d| format!("{:.1}s", d.as_secs_f64()));
            let cached = json["cached_steps"].as_u64().unwrap_or_default();
            let total = json["total_steps"].as_u64().unwrap_or_default();
            Ok(Record {
                id: id.into(),
                name: name.into(),
                summary: format!("{status} · {duration} · {cached}/{total} cached"),
            })
        })
        .collect()
}

fn cache_summary(text: &str) -> Result<String, String> {
    let summary = text
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("Total:") || line.starts_with("Reclaimable:")
        })
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>();
    if summary.is_empty() {
        return Err("Buildx did not report cache usage.".into());
    }
    Ok(summary.join("   ·   "))
}

pub struct Buildx<R> {
    program: PathBuf,
    host: String,
    runner: R,
}

impl<R: ProcessRunner> Buildx<R> {
    pub fn new(paths: &Paths, pipe: &str, runner: R) -> Self {
        let program = paths.resources_dir.join("cli-plugins/docker-buildx.exe");
        let program = if program.is_file() {
            program
        } else {
            paths.bin_dir().join("docker-buildx.exe")
        };
        Self {
            program,
            host: format!("npipe:////./pipe/{pipe}"),
            runner,
        }
    }

    async fn output(&self, args: &[&str], logs: bool) -> Result<String, String> {
        let line = CommandLine {
            program: self.program.clone(),
            host: self.host.clone(),
            args: ["--builder", "default"]
                .iter()
                .chain(args)
                .map(|arg| (*arg).into())
                .collect(),
        };
        self.execute(&line, logs).await
    }

    async fn execute(&self, line: &CommandLine, logs: bool) -> Result<String, String> {
        let mut events = self
            .runner
            .spawn(line)
            .map_err(|e| format!("Cannot start bundled Buildx: {e}"))?;
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let mut truncated = false;
        while let Some(event) = events.next().await {
            match event {
                ProcessEvent::Output(source, bytes) => {
                    let stream = if logs || source == LogSource::Stdout {
                        &mut output
                    } else {
                        &mut errors
                    };
                    let count = bytes.len().min(MAX_OUTPUT - stream.len());
                    stream.extend_from_slice(&bytes[..count]);
                    truncated |= count < bytes.len();
                }
                ProcessEvent::Exited(code) => {
                    if code? != 0 {
                        let message = String::from_utf8_lossy(if errors.is_empty() {
                            &output
                        } else {
                            &errors
                        });
                        return Err(format!(
                            "Buildx failed: {}",
                            message.trim().chars().take(500).collect::<String>(),
                        ));
                    }
                    if truncated && !logs {
                        return Err("Buildx output exceeds 4 MiB.".into());
                    }
                    let mut text = String::from_utf8_lossy(&output).into_owned();
                    if truncated {
                        text.push_str("\n[Log truncated at 4 MiB]");
                    }
                    return Ok(text);
                }
            }
        }
        Err("Buildx stopped without reporting an exit code.".into())
    }

    pub async fn history(&self) -> Result<Vec<Record>, String> {
        records(
            &self
                .output(&["history", "ls", "--format", "json", "--no-trunc"], false)
                .await?,
        )
    }

    pub async fn usage(&self) -> Result<String, String> {
        cache_summary(&self.output(&["du"], false).await?)
    }

    pub async fn details(&self, id: &str) -> Result<(String, String), String> {
        let summary = self
            .output(
                &[
                    "history",
                    "inspect",
                    "--format",
                    "{{.Status}} · {{.Duration}} · {{.NumCachedSteps}}/{{.NumTotalSteps}} cached",
                    "--",
                    id,
                ],
                false,
            )
            .await?;
        let log = self
            .output(&["history", "logs", "--progress=plain", "--", id], true)
            .await?;
        Ok((summary.trim().into(), log))
    }

    pub async fn prune(&self) -> Result<(), String> {
        self.output(&["prune", "--force"], false).await.map(drop)
    }
}

pub const TIMEOUT: Duration = Duration::from_secs(90);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::compose::ProcessStream;
    use std::{cell::RefCell, collections::VecDeque, io};

    const HISTORY: &str = r#"{"ref":"default/default/xyz","name":"local","status":"completed","created_at":"2026-12-10T12:00:00Z","completed_at":"2026-12-10T12:00:01.5Z","cached_steps":3,"total_steps":4}"#;

    #[test]
    fn reads_json_lines_and_rejects_bad_refs() {
        let rows = records(&format!("{HISTORY}\n{HISTORY}\n")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "xyz");
        assert_eq!(rows[0].summary, "completed · 1.5s · 3/4 cached");
        assert!(records(r#"{"ref":"--help"}"#).is_err());
        assert!(records("").unwrap().is_empty());
        assert_eq!(
            cache_summary("ID  RECLAIMABLE\nx  true\nReclaimable:\t2MB\nTotal:\t 5MB\n").unwrap(),
            "Reclaimable: 2MB   ·   Total: 5MB",
        );
    }

    struct Fake(RefCell<VecDeque<(&'static str, &'static str, i32)>>);

    impl ProcessRunner for Fake {
        fn spawn(&self, line: &CommandLine) -> io::Result<ProcessStream> {
            let (command, output, code) = self.0.borrow_mut().pop_front().unwrap();
            assert_eq!(line.host, "npipe:////./pipe/wisp-test-builds");
            let args = line
                .args
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(args.starts_with(&format!("--builder default {command}")));
            if command.starts_with("history inspect") || command.starts_with("history logs") {
                assert!(args.ends_with("-- xyz"));
            }
            let source = if command == "history logs" {
                LogSource::Stderr
            } else {
                LogSource::Stdout
            };
            Ok(Box::pin(futures_util::stream::iter([
                ProcessEvent::Output(source, output.as_bytes().to_vec()),
                ProcessEvent::Exited(Ok(code)),
            ])))
        }
    }

    #[tokio::test]
    async fn reads_terminal_build_log_and_reports_failed_prune() {
        let runner = Fake(RefCell::new(VecDeque::from([
            ("history ls", HISTORY, 0),
            ("history inspect", "completed", 0),
            ("history logs", "RUN echo hello", 0),
            ("du", "Total: 5MB", 0),
            ("prune --force", "busy", 1),
        ])));
        let bx = Buildx {
            program: "docker-buildx.exe".into(),
            host: "npipe:////./pipe/wisp-test-builds".into(),
            runner,
        };
        let row = bx.history().await.unwrap().pop().unwrap();
        assert_eq!(bx.details(&row.id).await.unwrap().1, "RUN echo hello");
        assert_eq!(bx.usage().await.unwrap(), "Total: 5MB");
        assert!(bx.prune().await.is_err());
    }
}

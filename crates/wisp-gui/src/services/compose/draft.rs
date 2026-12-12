use std::{fmt, fs, io::Write, path::PathBuf, time::Duration};

use futures_util::StreamExt;
use tempfile::NamedTempFile;

use super::{ComposeCli, ProcessEvent, ProcessRunner, ProjectRef};
use crate::state::logs::LogSource;

/// The YAML may include credentials. Never include it in request diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct Draft {
    pub name: String,
    pub directory: PathBuf,
    pub yaml: String,
}

impl fmt::Debug for Draft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Draft")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

pub(super) struct Checked {
    project: ProjectRef,
    file: NamedTempFile,
}

impl Checked {
    pub(super) fn save(self) -> Result<ProjectRef, String> {
        self.file
            .persist_noclobber(&self.project.files[0])
            .map_err(|e| format!("Cannot save compose.yaml. {}", e.error))?;
        Ok(self.project)
    }
}

impl Draft {
    fn stage(self) -> Result<Checked, String> {
        let name = self.name.as_bytes();
        if !name.first().is_some_and(u8::is_ascii_alphanumeric)
            || !name
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
        {
            return Err("Start the project name with a lowercase letter or digit. Only lowercase letters, digits, hyphens and underscores are allowed.".into());
        }
        if self.yaml.trim().is_empty() {
            return Err("Paste a Compose configuration first.".into());
        }
        if !self.directory.is_absolute() || self.directory.to_string_lossy().contains(',') {
            return Err("Enter an absolute project folder without commas.".into());
        }

        let dest = self.directory.join("compose.yaml");
        if dest.exists() {
            return Err("This folder already contains compose.yaml. Choose another folder.".into());
        }
        fs::create_dir_all(&self.directory)
            .map_err(|e| format!("Cannot create the project folder. {e}"))?;
        let mut file = tempfile::Builder::new()
            .prefix(".wisp-")
            .suffix(".yaml")
            .tempfile_in(&self.directory)
            .map_err(|e| format!("Cannot write in this folder. {e}"))?;
        file.write_all(self.yaml.as_bytes())
            .map_err(|e| format!("Cannot write the configuration. {e}"))?;
        let project = ProjectRef {
            name: self.name,
            files: vec![dest],
            working_dir: Some(self.directory),
        };
        Ok(Checked { project, file })
    }

    pub(super) async fn check(
        self,
        cli: &ComposeCli,
        runner: &impl ProcessRunner,
    ) -> Result<Checked, String> {
        let staged = tokio::task::spawn_blocking(move || self.stage())
            .await
            .map_err(|_| "Could not prepare the Compose file.")??;
        let mut project = staged.project.clone();
        project.files[0] = staged.file.path().to_owned();
        let mut events = runner
            .spawn(&cli.check(&project))
            .map_err(|e| format!("Cannot run Compose. {e}"))?;
        // Never render the resolved config. Keep only a bounded diagnostic for the editor.
        let mut diagnostic = Vec::<u8>::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(event) = events.next().await {
                match event {
                    ProcessEvent::Output(LogSource::Stderr, bytes) => {
                        diagnostic.extend(bytes.into_iter().take(1024 - diagnostic.len()));
                    }
                    ProcessEvent::Output(..) => {}
                    ProcessEvent::Exited(Ok(0)) => return Ok(staged),
                    ProcessEvent::Exited(Err(error)) => return Err(error),
                    ProcessEvent::Exited(Ok(_)) => {
                        let text = String::from_utf8_lossy(&diagnostic);
                        let reason = text
                            .lines()
                            .rfind(|line| !line.trim().is_empty())
                            .unwrap_or("Check the YAML and required files.");
                        return Err(format!("Compose rejected the configuration. {reason}"));
                    }
                }
            }
            Err("Compose ended without a validation result.".into())
        })
        .await
        .map_err(|_| "Compose validation timed out.")?
    }
}

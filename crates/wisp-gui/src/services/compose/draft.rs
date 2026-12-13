use std::{fmt, fs, io::Write, path::PathBuf, time::Duration};

use futures_util::StreamExt;
use tempfile::NamedTempFile;

use super::{ComposeCli, ProcessEvent, ProcessRunner, ProjectRef};
use crate::state::logs::LogSource;

/// The YAML and the `.env` text may include credentials. Never include them in diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct Draft {
    pub name: String,
    pub directory: PathBuf,
    pub yaml: String,
    /// Written as `.env` next to compose.yaml, where Compose reads `${VARIABLES}` (GH-278).
    pub env: String,
}

const ENV_HINT: &str =
    "Paste the project's .env file into the .env field, or put it in the project folder.";

impl fmt::Debug for Draft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Draft")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

pub(super) struct Checked {
    project: ProjectRef,
    file: Option<NamedTempFile>,
    /// The `.env` this draft wrote. Removed again unless the project is saved.
    env: Option<PathBuf>,
}

impl Drop for Checked {
    fn drop(&mut self) {
        if let Some(env) = self.env.take() {
            let _ = fs::remove_file(env);
        }
    }
}

impl Checked {
    pub(super) fn save(mut self) -> Result<ProjectRef, String> {
        let file = self
            .file
            .take()
            .ok_or("The configuration was already saved.")?;
        file.persist_noclobber(&self.project.files[0])
            .map_err(|e| format!("Cannot save compose.yaml. {}", e.error))?;
        self.env = None;
        Ok(self.project.clone())
    }
}

fn write_env(directory: &std::path::Path, text: &str) -> Result<Option<PathBuf>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let path = directory.join(".env");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => "This folder already has a .env file. Leave the .env field empty to use it, or choose another folder.".to_owned(),
            _ => format!("Cannot write .env. {e}"),
        })?;
    let mut text = text.replace("\r\n", "\n");
    if !text.ends_with('\n') {
        text.push('\n');
    }
    if let Err(e) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(format!("Cannot write .env. {e}"));
    }
    Ok(Some(path))
}

/// Compose warns `The "NAME" variable is not set` before failing on the blank value.
fn unset_variables(diagnostic: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in diagnostic.lines() {
        let Some(end) = line.find("variable is not set") else {
            continue;
        };
        let Some(start) = line[..end].rfind("The ") else {
            continue;
        };
        let name = line[start + 4..end].trim_matches(|c| matches!(c, '"' | '\\' | ' '));
        if !name.is_empty()
            && name.len() <= 64
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !names.iter().any(|known| known == name)
            && names.len() < 10
        {
            names.push(name.to_owned());
        }
    }
    names
}

fn rejection(diagnostic: &str) -> String {
    let reason = diagnostic
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or("Check the YAML and required files.");
    let unset = unset_variables(diagnostic);
    if !unset.is_empty() {
        return format!(
            "These variables are not set: {}. {ENV_HINT} Compose: {reason}",
            unset.join(", "),
        );
    }
    if reason.contains(".env") && reason.contains("not found") {
        return format!("{ENV_HINT} Compose: {reason}");
    }
    format!("Compose rejected the configuration. {reason}")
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
        let env = write_env(&self.directory, &self.env)?;
        let project = ProjectRef {
            name: self.name,
            files: vec![dest],
            working_dir: Some(self.directory),
        };
        Ok(Checked {
            project,
            file: Some(file),
            env,
        })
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
        project.files[0] = staged
            .file
            .as_ref()
            .map(|file| file.path().to_owned())
            .unwrap_or_default();
        let mut events = runner
            .spawn(&cli.check(&project))
            .map_err(|e| format!("Cannot run Compose. {e}"))?;
        // Never render the resolved config. Keep only a bounded diagnostic for the editor.
        let mut diagnostic = Vec::<u8>::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(event) = events.next().await {
                match event {
                    ProcessEvent::Output(LogSource::Stderr, bytes) => {
                        diagnostic.extend(bytes.into_iter().take(4096 - diagnostic.len()));
                    }
                    ProcessEvent::Output(..) => {}
                    ProcessEvent::Exited(Ok(0)) => return Ok(staged),
                    ProcessEvent::Exited(Err(error)) => return Err(error),
                    ProcessEvent::Exited(Ok(_)) => {
                        return Err(rejection(&String::from_utf8_lossy(&diagnostic)));
                    }
                }
            }
            Err("Compose ended without a validation result.".into())
        })
        .await
        .map_err(|_| "Compose validation timed out.")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rejection_names_unset_variables_and_points_at_env() {
        let stderr = concat!(
            "time=\"2026-12-13T10:00:00Z\" level=warning msg=\"The \\\"UPLOAD_LOCATION\\\" variable is not set. Defaulting to a blank string.\"\n",
            "WARN[0000] The \"DB_PASSWORD\" variable is not set. Defaulting to a blank string.\n",
            "WARN[0000] The \"DB_PASSWORD\" variable is not set. Defaulting to a blank string.\n",
            "invalid spec: :/usr/src/app/upload: empty section between colons\n",
        );
        assert_eq!(unset_variables(stderr), ["UPLOAD_LOCATION", "DB_PASSWORD"]);
        let message = rejection(stderr);
        assert!(message.starts_with("These variables are not set: UPLOAD_LOCATION, DB_PASSWORD."));
        assert!(message.contains(".env field"));
        assert!(message.ends_with("empty section between colons"));
        assert!(rejection("env file C:\\p\\.env not found: open").contains(".env field"));
        assert_eq!(
            rejection("services.web.image must be a string\n"),
            "Compose rejected the configuration. services.web.image must be a string",
        );
    }

    #[test]
    fn the_env_text_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(write_env(dir.path(), "  \n").unwrap(), None);
        let path = write_env(dir.path(), "A=1\r\nB=2").unwrap().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "A=1\nB=2\n");
        let error = write_env(dir.path(), "A=3").unwrap_err();
        assert!(error.contains("already has a .env"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "A=1\nB=2\n");
    }
}

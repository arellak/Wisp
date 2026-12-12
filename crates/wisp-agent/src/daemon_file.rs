//! dockerd's `daemon.json` in the guest (GH-31). dockerd checks every candidate before it
//! replaces the live file, and the replacement is atomic, so a restarting dockerd never reads
//! a rejected or half-written file.

use std::{
    fmt,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use wisp_agent_proto::{
    AgentError, AgentErrorCode, ApplyMode, DaemonChange, DaemonConfigError, DaemonSettings, daemon,
};

pub const FILE_NAME: &str = "daemon.json";
const CANDIDATE_NAME: &str = ".daemon.json.candidate";
/// The validator's identity and the text it accepted for the live file.
const CHECKED_NAME: &str = ".daemon.json.checked";
const MAX_REJECTION_LEN: usize = 2000;

/// Checks a candidate `daemon.json` the way dockerd reads it at start
/// (`dockerd --validate --config-file <candidate>`).
pub trait Validator {
    fn validate(
        &self,
        config_file: &Path,
    ) -> impl Future<Output = Result<(), ValidateError>> + Send;

    /// Changes whenever the validator could judge a file differently, such as a new dockerd
    /// binary. `None` checks every file.
    fn identity(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    Validated,
    /// The live file already had this text, and the same validator accepted it before.
    Unchanged,
}

#[derive(Debug, thiserror::Error)]
pub enum ValidateError {
    #[error("dockerd rejects the settings: {0}")]
    Rejected(String),
    #[error("cannot run `dockerd --validate`: {0}")]
    Run(#[source] io::Error),
}

impl ValidateError {
    /// dockerd's own message from a failed `--validate` run, or the exit status without one.
    pub fn rejected(status: impl fmt::Display, stderr: &[u8], stdout: &[u8]) -> Self {
        let output = [stderr, stdout]
            .iter()
            .map(|bytes| String::from_utf8_lossy(bytes))
            .flat_map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
            .join("; ");
        let mut message = if output.is_empty() {
            format!("dockerd --validate failed with {status}")
        } else {
            output
        };
        if message.len() > MAX_REJECTION_LEN {
            let end = message.floor_char_boundary(MAX_REJECTION_LEN);
            message.truncate(end);
            message.push('…');
        }
        Self::Rejected(message)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonFileError {
    #[error(transparent)]
    Settings(#[from] DaemonConfigError),
    #[error(transparent)]
    Validate(#[from] ValidateError),
    #[error("cannot write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl From<DaemonFileError> for AgentError {
    fn from(error: DaemonFileError) -> Self {
        let code = match &error {
            DaemonFileError::Settings(_)
            | DaemonFileError::Validate(ValidateError::Rejected(_)) => {
                AgentErrorCode::InvalidArgument
            }
            DaemonFileError::Validate(ValidateError::Run(_)) | DaemonFileError::Write { .. } => {
                AgentErrorCode::Io
            }
        };
        AgentError::new(code, error.to_string())
    }
}

pub struct DaemonFile<V> {
    dir: PathBuf,
    path: PathBuf,
    candidate: PathBuf,
    checked: PathBuf,
    validator: V,
}

impl<V: Validator> DaemonFile<V> {
    pub fn new(dir: impl Into<PathBuf>, validator: V) -> Self {
        let dir = dir.into();
        Self {
            path: dir.join(FILE_NAME),
            candidate: dir.join(CANDIDATE_NAME),
            checked: dir.join(CHECKED_NAME),
            dir,
            validator,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Renders `settings`, lets dockerd check them, then replaces the file atomically. A file
    /// that dockerd accepted before is left as it is: `dockerd --validate` costs a cold start
    /// of dockerd on every engine start (GH-158).
    pub async fn install(&self, settings: &DaemonSettings) -> Result<Installed, DaemonFileError> {
        let text = daemon::render(settings)?;
        let checked = self
            .validator
            .identity()
            .map(|identity| format!("{identity}\n{text}"));
        if checked
            .as_deref()
            .is_some_and(|checked| self.is_checked(&text, checked))
        {
            return Ok(Installed::Unchanged);
        }
        self.validated_candidate(&text).await?;
        let replaced = fs::rename(&self.candidate, &self.path)
            .and_then(|()| sync_dir(&self.dir))
            .map_err(|source| DaemonFileError::Write {
                path: self.path.clone(),
                source,
            });
        if replaced.is_err() {
            let _ = fs::remove_file(&self.candidate);
        }
        replaced?;
        if let Some(checked) = checked
            && fs::write(&self.checked, checked).is_err()
        {
            let _ = fs::remove_file(&self.checked);
        }
        Ok(Installed::Validated)
    }

    fn is_checked(&self, text: &str, checked: &str) -> bool {
        fs::read_to_string(&self.path).is_ok_and(|live| live == text)
            && fs::read_to_string(&self.checked).is_ok_and(|stamp| stamp == checked)
    }

    /// Lets dockerd check `settings` and leaves the file as it is.
    pub async fn check(&self, settings: &DaemonSettings) -> Result<(), DaemonFileError> {
        self.validated_candidate(&daemon::render(settings)?).await?;
        let _ = fs::remove_file(&self.candidate);
        Ok(())
    }

    /// Classifies the change from `applied` to `new`. A reload installs the new file; a
    /// restart only checks it, because the next `config` brings the settings.
    pub async fn apply(
        &self,
        applied: &DaemonSettings,
        new: &DaemonSettings,
    ) -> Result<DaemonChange, DaemonFileError> {
        let change = daemon::classify(applied, new)?;
        match change.mode {
            ApplyMode::Unchanged => {}
            ApplyMode::Reload => {
                self.install(new).await?;
            }
            ApplyMode::Restart => self.check(new).await?,
        }
        Ok(change)
    }

    /// The candidate is removed again on every failure, and when the future is dropped while
    /// dockerd checks it.
    async fn validated_candidate(&self, text: &str) -> Result<(), DaemonFileError> {
        let candidate = Candidate(Some(&self.candidate));
        write_synced(&self.candidate, text.as_bytes()).map_err(|source| {
            DaemonFileError::Write {
                path: self.candidate.clone(),
                source,
            }
        })?;
        self.validator.validate(&self.candidate).await?;
        candidate.keep();
        Ok(())
    }
}

struct Candidate<'a>(Option<&'a Path>);

impl Candidate<'_> {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Candidate<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::{Value, json};

    use super::*;

    #[derive(Default)]
    struct FakeValidator {
        reject: Option<&'static str>,
        seen: Mutex<Vec<(PathBuf, Value)>>,
        identity: Mutex<Option<String>>,
    }

    impl FakeValidator {
        fn rejecting(message: &'static str) -> Self {
            Self {
                reject: Some(message),
                ..Self::default()
            }
        }

        fn identified(identity: &str) -> Self {
            Self {
                identity: Mutex::new(Some(identity.to_owned())),
                ..Self::default()
            }
        }

        fn seen(&self) -> Vec<(PathBuf, Value)> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Validator for FakeValidator {
        async fn validate(&self, config_file: &Path) -> Result<(), ValidateError> {
            let text = fs::read_to_string(config_file).map_err(ValidateError::Run)?;
            let value = serde_json::from_str(&text).map_err(|e| ValidateError::Run(e.into()))?;
            self.seen
                .lock()
                .unwrap()
                .push((config_file.to_path_buf(), value));
            match self.reject {
                Some(message) => Err(ValidateError::rejected(
                    "exit status: 1",
                    message.as_bytes(),
                    b"",
                )),
                None => Ok(()),
            }
        }

        fn identity(&self) -> Option<String> {
            self.identity.lock().unwrap().clone()
        }
    }

    fn settings(value: Value) -> DaemonSettings {
        serde_json::from_value(value).unwrap()
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn install_validates_the_candidate_then_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = DaemonFile::new(dir.path(), FakeValidator::default());
        fs::write(file.path(), "{\"debug\": false}\n").unwrap();
        file.install(&settings(json!({"debug": true})))
            .await
            .unwrap();
        let seen = file.validator.seen();
        assert_eq!(seen.len(), 1);
        assert_ne!(
            seen[0].0,
            file.path(),
            "dockerd checks a candidate, not the live file",
        );
        assert_eq!(seen[0].1["debug"], true);
        assert_eq!(read(file.path())["debug"], true);
        assert_eq!(files(dir.path()), [FILE_NAME]);
    }

    #[tokio::test]
    async fn a_file_the_same_dockerd_accepted_is_not_checked_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = DaemonFile::new(dir.path(), FakeValidator::identified("dockerd 1"));
        let debug = settings(json!({"debug": true}));
        assert_eq!(file.install(&debug).await.unwrap(), Installed::Validated);
        assert_eq!(file.install(&debug).await.unwrap(), Installed::Unchanged);
        assert_eq!(file.validator.seen().len(), 1);
        assert_eq!(files(dir.path()), [CHECKED_NAME, FILE_NAME]);

        let quiet = settings(json!({"debug": false}));
        assert_eq!(file.install(&quiet).await.unwrap(), Installed::Validated);
        assert_eq!(read(file.path())["debug"], false);

        *file.validator.identity.lock().unwrap() = Some("dockerd 2".to_owned());
        assert_eq!(file.install(&quiet).await.unwrap(), Installed::Validated);
        assert_eq!(file.install(&quiet).await.unwrap(), Installed::Unchanged);

        fs::write(file.path(), "{}\n").unwrap();
        assert_eq!(file.install(&quiet).await.unwrap(), Installed::Validated);
        assert_eq!(read(file.path())["debug"], false);
        assert_eq!(file.validator.seen().len(), 4);
    }

    #[tokio::test]
    async fn without_an_identity_every_install_is_checked() {
        let dir = tempfile::tempdir().unwrap();
        let file = DaemonFile::new(dir.path(), FakeValidator::default());
        let debug = settings(json!({"debug": true}));
        file.install(&debug).await.unwrap();
        assert_eq!(file.install(&debug).await.unwrap(), Installed::Validated);
        assert_eq!(file.validator.seen().len(), 2);
        assert_eq!(files(dir.path()), [FILE_NAME]);
    }

    #[tokio::test]
    async fn a_rejected_candidate_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let validator = FakeValidator::rejecting(
            "unable to configure the Docker daemon with file .daemon.json.candidate: the \
             following directives don't match any configuration option: Exec-Opts\n",
        );
        let file = DaemonFile::new(dir.path(), validator);
        fs::write(file.path(), "{\"debug\": false}\n").unwrap();
        let error = file
            .install(&settings(
                json!({"Exec-Opts": ["native.cgroupdriver=systemd"]}),
            ))
            .await
            .unwrap_err();
        match &error {
            DaemonFileError::Validate(ValidateError::Rejected(message)) => {
                assert!(message.contains("don't match any configuration option: Exec-Opts"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let agent_error = AgentError::from(error);
        assert_eq!(agent_error.code, AgentErrorCode::InvalidArgument);
        assert!(agent_error.message.contains("dockerd rejects the settings"));
        assert_eq!(read(file.path()), json!({"debug": false}));
        assert_eq!(files(dir.path()), [FILE_NAME]);
    }

    #[tokio::test]
    async fn settings_wisp_rejects_never_reach_dockerd() {
        let dir = tempfile::tempdir().unwrap();
        let file = DaemonFile::new(dir.path(), FakeValidator::default());
        let error = file
            .install(&settings(json!({"Hosts": ["tcp://0.0.0.0:2375"]})))
            .await
            .unwrap_err();
        assert!(matches!(error, DaemonFileError::Settings(_)));
        assert!(file.validator.seen().is_empty());
        assert!(files(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn apply_installs_a_reload_and_only_checks_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = DaemonFile::new(dir.path(), FakeValidator::default());
        let applied = settings(json!({"debug": false}));
        file.install(&applied).await.unwrap();

        let change = file
            .apply(&applied, &settings(json!({"debug": true})))
            .await
            .unwrap();
        assert_eq!(change.mode, ApplyMode::Reload);
        assert_eq!(read(file.path())["debug"], true);

        let change = file
            .apply(
                &settings(json!({"debug": true})),
                &settings(json!({"debug": true, "mtu": 1400})),
            )
            .await
            .unwrap();
        assert_eq!(change.mode, ApplyMode::Restart);
        assert_eq!(file.validator.seen().last().unwrap().1["mtu"], 1400);
        assert_eq!(read(file.path()).get("mtu"), None);
        assert_eq!(files(dir.path()), [FILE_NAME]);

        let change = file
            .apply(
                &settings(json!({"debug": true})),
                &settings(json!({"debug": true})),
            )
            .await
            .unwrap();
        assert_eq!(change.mode, ApplyMode::Unchanged);
        assert_eq!(file.validator.seen().len(), 3);
    }

    #[tokio::test]
    async fn a_rejected_restart_change_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = DaemonFile::new(dir.path(), FakeValidator::rejecting("bad storage driver"));
        let error = file
            .apply(
                &DaemonSettings::default(),
                &settings(json!({"storage-driver": "nope"})),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            DaemonFileError::Validate(ValidateError::Rejected(_)),
        ));
        assert!(files(dir.path()).is_empty());
    }

    #[test]
    fn rejection_messages_come_from_dockerd() {
        let error = ValidateError::rejected(
            "exit status: 1",
            b"\nunable to configure the Docker daemon: invalid exec-opt (x)\n\n",
            b"",
        );
        assert_eq!(
            error.to_string(),
            "dockerd rejects the settings: unable to configure the Docker daemon: invalid \
             exec-opt (x)",
        );
        let silent = ValidateError::rejected("exit status: 2", b"", b" \n");
        assert_eq!(
            silent.to_string(),
            "dockerd rejects the settings: dockerd --validate failed with exit status: 2",
        );
        let long = ValidateError::rejected("x", "é".repeat(MAX_REJECTION_LEN).as_bytes(), b"");
        match long {
            ValidateError::Rejected(message) => {
                assert!(message.len() <= MAX_REJECTION_LEN + '…'.len_utf8());
                assert!(message.ends_with('…'));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

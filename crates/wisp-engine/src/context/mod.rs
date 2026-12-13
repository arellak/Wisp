//! Docker CLI configuration: `config.json`, the `wisp` docker context (ADR-006) and the
//! placement of the bundled CLI plugins. Every function takes the docker config directory,
//! so callers decide between `DOCKER_CONFIG`, `%USERPROFILE%\.docker` and a test directory.

mod cleanup;
mod config_file;
mod credentials;
mod fs_util;
mod installed;
mod meta;
mod plugins;

use std::{
    io,
    path::{Path, PathBuf},
};

use wisp_core::{ErrorCode, HasErrorCode};

pub use cleanup::{
    ContextCleanup, CurrentChange, WispContextState, remove_plugin_dir, remove_wisp_context,
};
pub use config_file::{CONFIG_FILE, ConfigFile, DockerConfig, SaveOutcome, UPDATE_ATTEMPTS};
pub use credentials::{
    CredentialSwitch, DESKTOP_HELPER, WINCRED_HELPER, switch_desktop_helper, uses_desktop_helper,
};
pub use installed::{
    PLUGIN_RECORD_FILE, PluginCleanup, PluginRecord, RecordedPlugin, record_installed,
    remove_installed_plugins,
};
pub use meta::{
    ContextMeta, ContextMetadata, DockerEndpoint, Endpoints, EnsureOutcome, META_FILE,
    WINDOWS_CONTEXT, context_id, meta_path, register_windows_context, unregister_windows_context,
};
pub use plugins::{
    BundledPlugin, DEFAULT_PROBE_TIMEOUT, KeptPlugin, MetadataProbe, PluginDir, PluginDirKind,
    PluginPlan, PluginProbe, PluginReport, PluginVersion, bundled_plugins, configure_plugins,
    default_system_plugin_dirs, plan_plugins, plugin_dirs, plugin_file_name, user_plugin_dir,
};

pub const WISP_CONTEXT: &str = "wisp";
pub const WISP_ENGINE_HOST: &str = "npipe:////./pipe/wisp_engine";
pub const WISP_CONTEXT_DESCRIPTION: &str = "Wisp";
pub const DEFAULT_CONTEXT: &str = "default";
pub const DEFAULT_DOCKER_HOST: &str = if cfg!(windows) {
    "npipe:////./pipe/docker_engine"
} else {
    "unix:///var/run/docker.sock"
};

pub const DOCKER_CONFIG_ENV: &str = "DOCKER_CONFIG";
pub const DOCKER_HOST_ENV: &str = "DOCKER_HOST";
pub const DOCKER_CONTEXT_ENV: &str = "DOCKER_CONTEXT";

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("cannot find the docker config directory: set {DOCKER_CONFIG_ENV} or a home directory")]
    NoConfigDir,
    #[error("cannot read {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot write {path}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} is not valid docker CLI JSON")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("cannot encode {path}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{path} does not hold a JSON object")]
    NotAnObject { path: PathBuf },
    #[error("docker context {0:?} does not exist")]
    NotFound(String),
    #[error("{0:?} is not a valid docker context name")]
    InvalidName(String),
    #[error("docker context {0:?} is reserved by the docker CLI")]
    ReservedName(String),
    #[error("{path} changed while Wisp was updating it; nothing was written")]
    ConcurrentModification { path: PathBuf },
    #[error(
        "docker context {name:?} already exists and points at {}; Wisp leaves it alone. Remove or rename it with `docker context rm {name}`",
        host.as_deref().unwrap_or("no docker endpoint"),
    )]
    ForeignContext { name: String, host: Option<String> },
}

impl HasErrorCode for ContextError {
    fn code(&self) -> ErrorCode {
        match self {
            Self::NoConfigDir => ErrorCode::PathsUnavailable,
            Self::Read { .. } | Self::Write { .. } => ErrorCode::Io,
            Self::Parse { .. } | Self::NotAnObject { .. } => ErrorCode::ConfigParse,
            Self::Encode { .. } => ErrorCode::Internal,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::InvalidName(_) | Self::ReservedName(_) => ErrorCode::InvalidArgument,
            Self::ConcurrentModification { .. } | Self::ForeignContext { .. } => {
                ErrorCode::Conflict
            }
        }
    }
}

/// `DOCKER_CONFIG`, else `.docker` in the home directory, as the docker CLI resolves it.
pub fn docker_config_dir() -> Result<PathBuf, ContextError> {
    if let Some(dir) = std::env::var_os(DOCKER_CONFIG_ENV).filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    std::env::home_dir()
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join(".docker"))
        .ok_or(ContextError::NoConfigDir)
}

/// The environment variables that override `currentContext` for the docker CLI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvOverrides {
    pub docker_host: Option<String>,
    pub docker_context: Option<String>,
}

impl EnvOverrides {
    pub fn from_process() -> Self {
        let read = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        Self {
            docker_host: read(DOCKER_HOST_ENV),
            docker_context: read(DOCKER_CONTEXT_ENV),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSource {
    DockerHostEnv,
    DockerContextEnv,
    ConfigFile,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveContext {
    pub name: String,
    pub source: ContextSource,
}

impl EffectiveContext {
    pub fn is_wisp(&self) -> bool {
        self.name == WISP_CONTEXT
    }

    fn changed_from_wisp(&self, meta: &ContextMeta) -> bool {
        !self.is_wisp()
            && matches!(
                self.source,
                ContextSource::ConfigFile | ContextSource::Default,
            )
            && meta.name == WISP_CONTEXT
            && meta.docker_host() == Some(WISP_ENGINE_HOST)
            && meta.metadata.wisp_managed
            && meta.metadata.previous_context.is_some()
    }
}

/// Mirrors the docker CLI's `resolveContextName`: `DOCKER_HOST` forces `default`, then
/// `DOCKER_CONTEXT`, then `currentContext`.
pub fn resolve_context(config: &DockerConfig, env: &EnvOverrides) -> EffectiveContext {
    let (name, source) = if env.docker_host.is_some() {
        (DEFAULT_CONTEXT, ContextSource::DockerHostEnv)
    } else if let Some(name) = env.docker_context.as_deref() {
        (name, ContextSource::DockerContextEnv)
    } else if let Some(name) = config.current_context() {
        (name, ContextSource::ConfigFile)
    } else {
        (DEFAULT_CONTEXT, ContextSource::Default)
    };
    EffectiveContext {
        name: name.to_owned(),
        source,
    }
}

pub fn current_context(
    config_dir: &Path,
    env: &EnvOverrides,
) -> Result<EffectiveContext, ContextError> {
    Ok(resolve_context(&ConfigFile::load(config_dir)?.config, env))
}

/// Check the saved selection without enumerating every context on each tray poll.
pub fn changed_from_wisp(config_dir: &Path, env: &EnvOverrides) -> Result<bool, ContextError> {
    let current = current_context(config_dir, env)?;
    if current.is_wisp() {
        return Ok(false);
    }
    Ok(meta::read_context(config_dir, WISP_CONTEXT)?
        .is_some_and(|meta| current.changed_from_wisp(&meta)))
}

/// Maintain a context for a pipe name already validated by the daemon's listener.
pub fn ensure_wisp_context_for_pipe(
    config_dir: &Path,
    pipe: &str,
) -> Result<EnsureOutcome, ContextError> {
    meta::ensure_context(
        config_dir,
        WISP_CONTEXT,
        &format!("npipe:////./pipe/{pipe}"),
        WISP_CONTEXT_DESCRIPTION,
    )
}

pub fn ensure_wisp_context(config_dir: &Path) -> Result<EnsureOutcome, ContextError> {
    meta::ensure_context(
        config_dir,
        WISP_CONTEXT,
        WISP_ENGINE_HOST,
        WISP_CONTEXT_DESCRIPTION,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseReport {
    pub previous: Option<String>,
    pub saved: SaveOutcome,
    /// What `docker` will use after the change, which differs from the requested context
    /// while `DOCKER_HOST` or `DOCKER_CONTEXT` is set.
    pub effective: EffectiveContext,
}

/// Makes `name` the `currentContext`, like `docker context use`. Call it only with the
/// user's consent (ADR-006).
pub fn use_context(
    config_dir: &Path,
    name: &str,
    env: &EnvOverrides,
) -> Result<UseReport, ContextError> {
    validate_name(name)?;
    if name != DEFAULT_CONTEXT && meta::read_context(config_dir, name)?.is_none() {
        return Err(ContextError::NotFound(name.to_owned()));
    }
    let ((previous, effective), saved) = ConfigFile::update(config_dir, |config| {
        let previous = config.current_context().map(str::to_owned);
        config.current_context = (name != DEFAULT_CONTEXT).then(|| name.to_owned());
        Ok((previous, resolve_context(config, env)))
    })?;
    if name == WISP_CONTEXT {
        let before = previous.as_deref().unwrap_or(DEFAULT_CONTEXT);
        if before != WISP_CONTEXT
            && let Err(e) = meta::remember_previous(config_dir, WISP_CONTEXT, before)
        {
            tracing::warn!(error = %e, "cannot note the previous docker context");
        }
    }
    Ok(UseReport {
        previous,
        saved,
        effective,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextOrigin {
    /// The built-in `default` context, which has no meta file.
    Implicit,
    Stored(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextInfo {
    pub name: String,
    pub description: Option<String>,
    pub docker_host: Option<String>,
    pub wisp_managed: bool,
    pub origin: ContextOrigin,
    pub current: bool,
}

#[derive(Debug)]
pub struct ContextList {
    pub contexts: Vec<ContextInfo>,
    pub effective: EffectiveContext,
    pub changed_from_wisp: bool,
    /// Meta files that exist but cannot be parsed. They are reported, never touched.
    pub unreadable: Vec<(PathBuf, ContextError)>,
}

pub fn list_contexts(config_dir: &Path, env: &EnvOverrides) -> Result<ContextList, ContextError> {
    let effective = current_context(config_dir, env)?;
    let stored = meta::stored_contexts(config_dir)?;
    let changed_from_wisp = stored.contexts.iter().any(|(path, meta)| {
        effective.changed_from_wisp(meta) && *path == meta_path(config_dir, WISP_CONTEXT)
    });
    let default = ContextInfo {
        name: DEFAULT_CONTEXT.to_owned(),
        wisp_managed: false,
        description: None,
        docker_host: Some(
            env.docker_host
                .clone()
                .unwrap_or_else(|| DEFAULT_DOCKER_HOST.to_owned()),
        ),
        origin: ContextOrigin::Implicit,
        current: effective.name == DEFAULT_CONTEXT,
    };
    let contexts = std::iter::once(default)
        .chain(
            stored
                .contexts
                .into_iter()
                .filter(|(_, meta)| meta.name != DEFAULT_CONTEXT)
                .map(|(path, meta)| ContextInfo {
                    current: meta.name == effective.name,
                    wisp_managed: meta.metadata.wisp_managed,
                    description: meta.metadata.description.clone(),
                    docker_host: meta.docker_host().map(str::to_owned),
                    name: meta.name,
                    origin: ContextOrigin::Stored(path),
                }),
        )
        .collect();
    Ok(ContextList {
        contexts,
        effective,
        changed_from_wisp,
        unreadable: stored.unreadable,
    })
}

/// The docker CLI accepts `^[a-zA-Z0-9][a-zA-Z0-9_.+-]+$`.
pub(crate) fn validate_name(name: &str) -> Result<(), ContextError> {
    let mut bytes = name.bytes();
    let valid = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.len() > 1
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b));
    if valid {
        Ok(())
    } else {
        Err(ContextError::InvalidName(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const DESKTOP_FIXTURE: &str = "{\n\t\"auths\": {},\n\t\"credsStore\": \"desktop\",\n\t\"currentContext\": \"default\",\n\t\"plugins\": {\n\t\t\"-x-cli-hints\": {\n\t\t\t\"enabled\": \"true\"\n\t\t}\n\t}\n}";
    const DESKTOP_LINUX_META: &str = r#"{"Name":"desktop-linux","Metadata":{"Description":"Docker Desktop"},"Endpoints":{"docker":{"Host":"npipe:////./pipe/dockerDesktopLinuxEngine","SkipTLSVerify":false}}}"#;

    /// A config dir shaped like the owner's: Docker Desktop's config.json and its
    /// `desktop-linux` context.
    fn desktop_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(CONFIG_FILE), DESKTOP_FIXTURE).unwrap();
        let meta = meta_path(dir.path(), "desktop-linux");
        fs::create_dir_all(meta.parent().unwrap()).unwrap();
        fs::write(meta, DESKTOP_LINUX_META).unwrap();
        dir
    }

    fn env(host: Option<&str>, context: Option<&str>) -> EnvOverrides {
        EnvOverrides {
            docker_host: host.map(str::to_owned),
            docker_context: context.map(str::to_owned),
        }
    }

    #[test]
    fn resolves_like_the_docker_cli() {
        let config = DockerConfig {
            current_context: Some("wisp".to_owned()),
            ..DockerConfig::default()
        };
        let cases = [
            (env(None, None), "wisp", ContextSource::ConfigFile),
            (
                env(None, Some("other")),
                "other",
                ContextSource::DockerContextEnv,
            ),
            (
                env(Some("npipe:////./pipe/x"), Some("other")),
                "default",
                ContextSource::DockerHostEnv,
            ),
        ];
        for (env, name, source) in cases {
            let effective = resolve_context(&config, &env);
            assert_eq!((effective.name.as_str(), effective.source), (name, source));
        }
        let empty = DockerConfig {
            current_context: Some(String::new()),
            ..DockerConfig::default()
        };
        assert_eq!(
            resolve_context(&empty, &env(None, None)).source,
            ContextSource::Default,
        );
    }

    #[test]
    fn maintains_the_bound_pipe_without_selecting_it() {
        let dir = desktop_dir();
        let original = fs::read(dir.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(
            ensure_wisp_context_for_pipe(dir.path(), "wisp-test-custom").unwrap(),
            EnsureOutcome::Created,
        );
        assert!(matches!(
            ensure_wisp_context(dir.path()).unwrap(),
            EnsureOutcome::Updated { .. },
        ));
        assert_eq!(
            ensure_wisp_context_for_pipe(dir.path(), "wisp_engine").unwrap(),
            EnsureOutcome::Unchanged,
        );
        assert_eq!(fs::read(dir.path().join(CONFIG_FILE)).unwrap(), original);
    }

    #[test]
    fn a_context_reset_requires_a_recorded_switch_and_no_override() {
        let dir = desktop_dir();
        let dir = dir.path();
        let plain = EnvOverrides::default();
        let check = |env: &EnvOverrides, expected| {
            assert_eq!(changed_from_wisp(dir, env).unwrap(), expected);
            assert_eq!(list_contexts(dir, env).unwrap().changed_from_wisp, expected);
        };
        ensure_wisp_context(dir).unwrap();
        check(&plain, false);
        use_context(dir, WISP_CONTEXT, &plain).unwrap();
        check(&plain, false);
        fs::write(dir.join(CONFIG_FILE), DESKTOP_FIXTURE).unwrap();
        check(&plain, true);
        check(&env(Some(WISP_ENGINE_HOST), None), false);
        check(&env(None, Some("desktop-linux")), false);
        fs::write(dir.join(CONFIG_FILE), "{}").unwrap();
        check(&plain, true);
        ensure_wisp_context_for_pipe(dir, "wisp-test-custom").unwrap();
        check(&plain, false);
        ensure_wisp_context(dir).unwrap();
        use_context(dir, WISP_CONTEXT, &plain).unwrap();
        check(&plain, false);
    }

    #[test]
    fn switches_a_desktop_config_to_wisp() {
        let dir = desktop_dir();
        let desktop_meta = fs::read(meta_path(dir.path(), "desktop-linux")).unwrap();

        assert_eq!(
            current_context(dir.path(), &env(None, None)).unwrap().name,
            "default",
        );
        assert_eq!(
            ensure_wisp_context(dir.path()).unwrap(),
            EnsureOutcome::Created,
        );
        let report = use_context(dir.path(), WISP_CONTEXT, &env(None, None)).unwrap();
        assert_eq!(report.previous.as_deref(), Some("default"));
        assert!(report.effective.is_wisp());
        assert!(matches!(
            report.saved,
            SaveOutcome::Written { backup: Some(_) },
        ));

        let config = fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(
            config,
            DESKTOP_FIXTURE.replace(
                "\"currentContext\": \"default\"",
                "\"currentContext\": \"wisp\"",
            ),
        );
        assert_eq!(
            fs::read(meta_path(dir.path(), "desktop-linux")).unwrap(),
            desktop_meta,
        );

        let list = list_contexts(dir.path(), &env(None, None)).unwrap();
        let rows: Vec<(&str, bool)> = list
            .contexts
            .iter()
            .map(|info| (info.name.as_str(), info.current))
            .collect();
        assert_eq!(
            rows,
            [("default", false), ("desktop-linux", false), ("wisp", true)],
        );
        assert_eq!(
            list.contexts[2].docker_host.as_deref(),
            Some(WISP_ENGINE_HOST),
        );
    }

    #[test]
    fn using_wisp_again_writes_nothing() {
        let dir = desktop_dir();
        ensure_wisp_context(dir.path()).unwrap();
        use_context(dir.path(), WISP_CONTEXT, &env(None, None)).unwrap();
        let again = use_context(dir.path(), WISP_CONTEXT, &env(None, None)).unwrap();
        assert_eq!(again.saved, SaveOutcome::Unchanged);
    }

    #[test]
    fn reports_env_overrides_after_use() {
        let dir = desktop_dir();
        ensure_wisp_context(dir.path()).unwrap();
        let report =
            use_context(dir.path(), WISP_CONTEXT, &env(None, Some("desktop-linux"))).unwrap();
        assert_eq!(report.effective.name, "desktop-linux");
        assert_eq!(report.effective.source, ContextSource::DockerContextEnv);
    }

    #[test]
    fn use_default_clears_current_context() {
        let dir = desktop_dir();
        let report = use_context(dir.path(), DEFAULT_CONTEXT, &env(None, None)).unwrap();
        assert_eq!(report.effective.source, ContextSource::Default);
        let config = fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(!config.contains("currentContext"));
        assert!(config.contains("\"credsStore\": \"desktop\""));
    }

    #[test]
    fn refuses_unknown_contexts() {
        let dir = desktop_dir();
        assert!(matches!(
            use_context(dir.path(), "missing", &env(None, None)),
            Err(ContextError::NotFound(_)),
        ));
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            DESKTOP_FIXTURE,
        );
    }

    /// Checks the written files against the real docker CLI; needs `cargo xtask fetch-cli`.
    #[test]
    #[ignore = "needs dist/bin/docker.exe from cargo xtask fetch-cli"]
    fn docker_cli_reads_what_wisp_writes() {
        let dir = desktop_dir();
        let docker = std::env::var_os("WISP_TEST_DIST")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist"))
            .join("bin/docker.exe");
        let run = |args: &[&str]| {
            let out = std::process::Command::new(&docker)
                .args(args)
                .env("DOCKER_CONFIG", dir.path())
                .env_remove(DOCKER_HOST_ENV)
                .env_remove(DOCKER_CONTEXT_ENV)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let path = dir.path().join(CONFIG_FILE);
        let original = DESKTOP_FIXTURE
            .replace(
                r#""currentContext": "default""#,
                r#""currentContext": "desktop-linux""#,
            )
            .replace(
                r#""auths": {}"#,
                r#""auths": {"example.invalid": {"auth": "dGVzdDpkdW1teQ=="}}"#,
            );
        fs::write(&path, &original).unwrap();
        let meta = meta_path(dir.path(), "desktop-linux");
        let desktop = fs::read(&meta).unwrap();
        assert_eq!(run(&["context", "show"]), "desktop-linux");

        ensure_wisp_context(dir.path()).unwrap();
        let switch = use_context(dir.path(), WISP_CONTEXT, &env(None, None)).unwrap();
        let SaveOutcome::Written {
            backup: Some(backup),
        } = switch.saved
        else {
            panic!("expected a backup of the original Docker config");
        };
        assert_eq!(fs::read_to_string(backup).unwrap(), original);
        assert_eq!(run(&["context", "show"]), WISP_CONTEXT);
        assert_eq!(
            run(&[
                "context",
                "inspect",
                WISP_CONTEXT,
                "--format",
                "{{.Endpoints.docker.Host}}",
            ]),
            WISP_ENGINE_HOST,
        );
        let listed = run(&["context", "ls", "--format", "{{.Name}}"]);
        assert_eq!(
            listed.lines().collect::<Vec<_>>(),
            ["default", "desktop-linux", "wisp"],
        );
        assert_eq!(
            run(&["--context", "desktop-linux", "context", "show"]),
            "desktop-linux",
        );
        assert_eq!(run(&["context", "show"]), WISP_CONTEXT);
        use_context(dir.path(), "desktop-linux", &env(None, None)).unwrap();
        assert_eq!(run(&["context", "show"]), "desktop-linux");
        let restored: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(
            restored,
            serde_json::from_str::<serde_json::Value>(&original).unwrap(),
        );
        assert_eq!(fs::read(meta).unwrap(), desktop);
    }

    #[test]
    fn validates_names_like_docker() {
        for name in ["wisp", "desktop-linux", "a.b+c_d", "x1"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in ["", "x", "-a", ".a", "a b", "a/b", "ä1"] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }
}

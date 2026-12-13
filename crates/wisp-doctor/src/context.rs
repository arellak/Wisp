use std::path::PathBuf;

use serde::Serialize;
use wisp_engine::context::{
    self, ContextError, ContextList, ContextOrigin, ContextSource, EnvOverrides, WISP_CONTEXT,
    WISP_ENGINE_HOST,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    DockerHostEnv,
    DockerContextEnv,
    ConfigFile,
    Default,
}

impl From<ContextSource> for Source {
    fn from(source: ContextSource) -> Self {
        match source {
            ContextSource::DockerHostEnv => Self::DockerHostEnv,
            ContextSource::DockerContextEnv => Self::DockerContextEnv,
            ContextSource::ConfigFile => Self::ConfigFile,
            ContextSource::Default => Self::Default,
        }
    }
}

impl Source {
    pub fn describe(self) -> &'static str {
        match self {
            Self::DockerHostEnv => "DOCKER_HOST is set",
            Self::DockerContextEnv => "from DOCKER_CONTEXT",
            Self::ConfigFile => "from config.json",
            Self::Default => "docker's default",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextReport {
    pub name: String,
    pub source: Source,
    pub host: Option<String>,
    pub is_wisp: bool,
    #[serde(skip)]
    pub changed_from_wisp: bool,
    #[serde(skip)]
    pub wisp_context_conflict: bool,
    pub wisp_context_host: Option<String>,
    pub config_dir: PathBuf,
}

impl ContextReport {
    pub fn from_list(list: &ContextList, config_dir: PathBuf, env: &EnvOverrides) -> Self {
        // Reconciliation operates on this exact file, even if another directory
        // contains metadata with the same display name.
        let path = context::meta_path(&config_dir, WISP_CONTEXT);
        let stored = list
            .contexts
            .iter()
            .find(|c| matches!(&c.origin, ContextOrigin::Stored(file) if file == &path));
        let wisp_context_host = stored
            .filter(|c| c.name == WISP_CONTEXT)
            .and_then(|c| c.docker_host.clone());
        let correct_host = wisp_context_host.as_deref() == Some(WISP_ENGINE_HOST);
        let wisp_context_conflict = list.unreadable.iter().any(|(file, _)| file == &path)
            || stored.is_some_and(|c| c.name != WISP_CONTEXT || (!c.wisp_managed && !correct_host));
        let host_of = |name: &str| {
            list.contexts
                .iter()
                .find(|c| c.name == name)
                .and_then(|c| c.docker_host.clone())
        };
        let host = match list.effective.source {
            ContextSource::DockerHostEnv => env.docker_host.clone(),
            _ if list.effective.is_wisp() => wisp_context_host.clone(),
            _ => host_of(&list.effective.name),
        };
        Self {
            name: list.effective.name.clone(),
            source: list.effective.source.into(),
            host,
            is_wisp: list.effective.is_wisp() && correct_host,
            changed_from_wisp: list.changed_from_wisp,
            wisp_context_conflict,
            wisp_context_host,
            config_dir,
        }
    }

    pub fn context_problem_hint(&self) -> Option<&'static str> {
        if self.wisp_context_conflict {
            Some(
                "Back up and inspect the existing `wisp` context before changing it. To reach Wisp directly, use `docker --host npipe:////./pipe/wisp_engine ps`.",
            )
        } else if self.name == WISP_CONTEXT && !self.is_wisp {
            Some("Run `wisp context use` to repair the `wisp` context.")
        } else {
            None
        }
    }
}

pub fn report() -> Result<ContextReport, ContextError> {
    let dir = context::docker_config_dir()?;
    let env = EnvOverrides::from_process();
    let list = context::list_contexts(&dir, &env)?;
    Ok(ContextReport::from_list(&list, dir, &env))
}

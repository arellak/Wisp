use std::path::PathBuf;

use serde::Serialize;
use wisp_engine::context::{
    self, ContextError, ContextList, ContextSource, EnvOverrides, WISP_CONTEXT,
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
    pub wisp_context_host: Option<String>,
    pub config_dir: PathBuf,
}

impl ContextReport {
    pub fn from_list(list: &ContextList, config_dir: PathBuf, env: &EnvOverrides) -> Self {
        let host_of = |name: &str| {
            list.contexts
                .iter()
                .find(|c| c.name == name)
                .and_then(|c| c.docker_host.clone())
        };
        let host = match list.effective.source {
            ContextSource::DockerHostEnv => env.docker_host.clone(),
            _ => host_of(&list.effective.name),
        };
        Self {
            name: list.effective.name.clone(),
            source: list.effective.source.into(),
            host,
            is_wisp: list.effective.is_wisp(),
            changed_from_wisp: list.changed_from_wisp,
            wisp_context_host: host_of(WISP_CONTEXT),
            config_dir,
        }
    }
}

pub fn report() -> Result<ContextReport, ContextError> {
    let dir = context::docker_config_dir()?;
    let env = EnvOverrides::from_process();
    let list = context::list_contexts(&dir, &env)?;
    Ok(ContextReport::from_list(&list, dir, &env))
}

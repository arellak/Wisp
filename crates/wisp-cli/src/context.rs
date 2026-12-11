use std::path::PathBuf;

use serde::Serialize;
use wisp_engine::context::{
    self, ContextList, ContextSource, EffectiveContext, EnsureOutcome, EnvOverrides, SaveOutcome,
    WISP_CONTEXT, WISP_ENGINE_HOST,
};

use crate::output::{Painter, Tone, print, print_json};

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
            wisp_context_host: host_of(WISP_CONTEXT),
            config_dir,
        }
    }
}

pub fn report() -> anyhow::Result<ContextReport> {
    let dir = context::docker_config_dir()?;
    let env = EnvOverrides::from_process();
    let list = context::list_contexts(&dir, &env)?;
    Ok(ContextReport::from_list(&list, dir, &env))
}

pub fn show(json: bool) -> anyhow::Result<()> {
    let report = report()?;
    if json {
        return print_json(&report);
    }
    print(&render_show(&report, Painter::ansi()));
    Ok(())
}

pub fn render_show(report: &ContextReport, painter: Painter) -> String {
    let name = painter.paint(
        if report.is_wisp {
            Tone::Good
        } else {
            Tone::Warn
        },
        &report.name,
    );
    let mut out = format!(
        "{name} {}\n",
        painter.paint(Tone::Dim, &format!("({})", report.source.describe())),
    );
    if let Some(host) = &report.host {
        out.push_str(&format!("{}\n", painter.paint(Tone::Dim, host)));
    }
    if !report.is_wisp {
        let action = match report.source {
            Source::DockerHostEnv => {
                "Unset DOCKER_HOST so docker uses its context, then run `wisp context use`."
            }
            Source::DockerContextEnv => "Unset DOCKER_CONTEXT, or set it to wisp.",
            Source::ConfigFile | Source::Default => {
                "Run `wisp context use` to switch docker to Wisp."
            }
        };
        out.push_str(&format!("{} {action}\n", painter.paint(Tone::Dim, "hint:")));
    }
    out
}

pub fn use_context(name: &str) -> anyhow::Result<()> {
    let painter = Painter::ansi();
    let dir = context::docker_config_dir()?;
    let env = EnvOverrides::from_process();
    if name == WISP_CONTEXT {
        let ensured = context::ensure_wisp_context(&dir)?;
        if let Some(line) = ensure_line(&ensured) {
            print(&format!("{}\n", painter.paint(Tone::Dim, &line)));
        }
    }
    let report = context::use_context(&dir, name, &env)?;
    print(&render_use(
        name,
        &report.previous,
        &report.saved,
        &report.effective,
        painter,
    ));
    Ok(())
}

fn ensure_line(outcome: &EnsureOutcome) -> Option<String> {
    match outcome {
        EnsureOutcome::Created => Some(format!(
            "Created the docker context `{WISP_CONTEXT}` ({WISP_ENGINE_HOST}).",
        )),
        EnsureOutcome::Updated { previous_host } => Some(format!(
            "Pointed the docker context `{WISP_CONTEXT}` at {WISP_ENGINE_HOST} (was {}).",
            previous_host.as_deref().unwrap_or("no endpoint"),
        )),
        EnsureOutcome::Adopted | EnsureOutcome::Unchanged => None,
    }
}

pub fn render_use(
    name: &str,
    previous: &Option<String>,
    saved: &SaveOutcome,
    effective: &EffectiveContext,
    painter: Painter,
) -> String {
    let mut out = match saved {
        SaveOutcome::Unchanged => format!("docker already uses the context `{name}`.\n"),
        SaveOutcome::Written { .. } => format!(
            "docker now uses the context `{name}` (was `{}`).\n",
            previous.as_deref().unwrap_or(context::DEFAULT_CONTEXT),
        ),
    };
    if let SaveOutcome::Written {
        backup: Some(backup),
    } = saved
    {
        out.push_str(&format!(
            "{}\n",
            painter.paint(
                Tone::Dim,
                &format!("The previous config.json is saved as {}.", backup.display()),
            ),
        ));
    }
    if effective.name != name {
        let reason = Source::from(effective.source).describe();
        out.push_str(&format!(
            "{} {}\n",
            painter.paint(Tone::Warn, "warning:"),
            format_args!(
                "this shell still uses `{}` ({reason}); unset DOCKER_HOST and DOCKER_CONTEXT.",
                effective.name,
            ),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn list_in(dir: &std::path::Path, env: &EnvOverrides) -> ContextReport {
        let list = context::list_contexts(dir, env).unwrap();
        ContextReport::from_list(&list, dir.to_path_buf(), env)
    }

    #[test]
    fn show_reports_a_foreign_context_with_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.json"),
            r#"{"currentContext":"default","credsStore":"desktop"}"#,
        )
        .unwrap();
        let report = list_in(dir.path(), &EnvOverrides::default());
        assert_eq!(report.name, "default");
        assert!(!report.is_wisp);
        assert_eq!(report.wisp_context_host, None);
        let text = render_show(&report, Painter::plain());
        assert!(text.starts_with("default (from config.json)\n"), "{text}");
        assert!(text.contains("Run `wisp context use`"), "{text}");
    }

    #[test]
    fn use_creates_and_selects_the_wisp_context() {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvOverrides::default();
        assert_eq!(
            ensure_line(&context::ensure_wisp_context(dir.path()).unwrap()).unwrap(),
            "Created the docker context `wisp` (npipe:////./pipe/wisp_engine).",
        );
        let used = context::use_context(dir.path(), WISP_CONTEXT, &env).unwrap();
        let text = render_use(
            WISP_CONTEXT,
            &used.previous,
            &used.saved,
            &used.effective,
            Painter::plain(),
        );
        assert!(
            text.starts_with("docker now uses the context `wisp` (was `default`).\n"),
            "{text}",
        );
        let report = list_in(dir.path(), &env);
        assert!(report.is_wisp);
        assert_eq!(report.host.as_deref(), Some(WISP_ENGINE_HOST));
        assert_eq!(
            serde_json::to_value(&report).unwrap()["source"],
            "config_file",
        );
    }

    #[test]
    fn an_environment_override_is_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        context::ensure_wisp_context(dir.path()).unwrap();
        let env = EnvOverrides {
            docker_host: Some("tcp://10.0.0.5:2375".to_owned()),
            docker_context: None,
        };
        let used = context::use_context(dir.path(), WISP_CONTEXT, &env).unwrap();
        let text = render_use(
            WISP_CONTEXT,
            &used.previous,
            &used.saved,
            &used.effective,
            Painter::plain(),
        );
        assert!(
            text.contains("warning: this shell still uses `default`"),
            "{text}",
        );
        let report = list_in(dir.path(), &env);
        assert_eq!(report.source, Source::DockerHostEnv);
        assert_eq!(report.host.as_deref(), Some("tcp://10.0.0.5:2375"));
    }
}

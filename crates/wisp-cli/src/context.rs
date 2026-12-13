use std::path::Path;

use anyhow::bail;
use wisp_core::Paths;
use wisp_engine::context::{
    self, BundledPlugin, EffectiveContext, EnsureOutcome, EnvOverrides, MetadataProbe,
    PluginReport, SaveOutcome, WISP_CONTEXT, WISP_ENGINE_HOST,
};

use crate::output::{Painter, Tone, print, print_json};

pub use wisp_doctor::context::{ContextReport, Source};

pub fn report() -> anyhow::Result<ContextReport> {
    Ok(wisp_doctor::context::report()?)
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
    if let Some(hint) = report.context_problem_hint() {
        out.push_str(&format!(
            "{} {hint}\n",
            painter.paint(Tone::Warn, "warning:"),
        ));
    } else if !report.is_wisp {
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

/// The install's plugin directory: `<resources>\cli-plugins`, next to `docker.exe`.
pub const PLUGIN_DIR: &str = "cli-plugins";

pub fn plugins(paths: &Paths) -> anyhow::Result<()> {
    let config_dir = context::docker_config_dir()?;
    let wisp_dir = paths.resources_dir.join(PLUGIN_DIR);
    let probe = MetadataProbe::default();
    let bundled = context::bundled_plugins(&wisp_dir, &probe);
    if bundled.is_empty() {
        bail!("no docker CLI plugins answer in {}", wisp_dir.display());
    }
    let report = context::configure_plugins(
        &config_dir,
        &wisp_dir,
        &bundled,
        &context::default_system_plugin_dirs(),
        &probe,
    )?;
    context::record_installed(
        &paths.state_dir().join(context::PLUGIN_RECORD_FILE),
        &report.installed,
    )?;
    print(&render_plugins(
        &wisp_dir,
        &bundled,
        &report,
        Painter::ansi(),
    ));
    Ok(())
}

pub fn render_plugins(
    wisp_dir: &Path,
    bundled: &[BundledPlugin],
    report: &PluginReport,
    painter: Painter,
) -> String {
    let mut out = String::new();
    let listed = report
        .plan
        .extra_dirs
        .iter()
        .any(|dir| dir.as_path() == wisp_dir);
    for plugin in bundled {
        let kept = report
            .plan
            .kept
            .iter()
            .find(|kept| kept.name == plugin.name);
        let file_name = context::plugin_file_name(&plugin.name);
        let copied = report
            .installed
            .iter()
            .find(|path| path.file_name() == Some(file_name.as_ref()));
        let line = match (kept, copied) {
            (Some(kept), _) => {
                let version = kept
                    .version
                    .as_ref()
                    .map_or_else(|| "unknown version".to_owned(), ToString::to_string);
                let reason = if kept.blocked {
                    "; Wisp's newer copy would shadow a newer plugin, so it stays unused"
                } else {
                    ""
                };
                painter.paint(
                    if kept.blocked { Tone::Warn } else { Tone::Dim },
                    &format!(
                        "{}: docker keeps {} ({version}){reason}.",
                        plugin.name,
                        kept.path.display(),
                    ),
                )
            }
            (None, Some(path)) => format!(
                "{} {}: copied to {}.",
                plugin.name,
                plugin.version,
                path.display(),
            ),
            (None, None) if listed => format!(
                "{} {}: docker uses Wisp's copy.",
                plugin.name, plugin.version,
            ),
            (None, None) => format!(
                "{} {}: not reachable by docker.",
                plugin.name, plugin.version,
            ),
        };
        out.push_str(&line);
        out.push('\n');
    }
    if listed {
        out.push_str(&format!(
            "{}\n",
            painter.paint(
                Tone::Dim,
                &format!("cliPluginsExtraDirs lists {}.", wisp_dir.display()),
            ),
        ));
    }
    if let SaveOutcome::Written {
        backup: Some(backup),
    } = &report.config
    {
        out.push_str(&format!(
            "{}\n",
            painter.paint(
                Tone::Dim,
                &format!("The previous config.json is saved as {}.", backup.display()),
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
    fn plugins_report_names_the_extra_dir() {
        let dir = tempfile::tempdir().unwrap();
        let wisp_dir = dir.path().join("wisp").join(PLUGIN_DIR);
        let report = PluginReport {
            plan: context::PluginPlan {
                install: Vec::new(),
                extra_dirs: vec![wisp_dir.clone()],
                kept: Vec::new(),
            },
            installed: Vec::new(),
            config: SaveOutcome::Written { backup: None },
        };
        let bundled = [BundledPlugin {
            name: "compose".to_owned(),
            version: context::PluginVersion::parse("v5.8.1").unwrap(),
        }];
        let text = render_plugins(&wisp_dir, &bundled, &report, Painter::plain());
        assert!(
            text.starts_with("compose v5.8.1: docker uses Wisp's copy.\n"),
            "{text}",
        );
        assert!(text.contains("cliPluginsExtraDirs lists"), "{text}");
    }

    #[test]
    fn show_warns_when_a_different_engine_uses_the_wisp_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = context::meta_path(dir.path(), WISP_CONTEXT);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let foreign =
            br#"{"Name":"wisp","Endpoints":{"docker":{"Host":"npipe:////./pipe/other"}}}"#;
        fs::write(&path, foreign).unwrap();
        let env = EnvOverrides {
            docker_context: Some(WISP_CONTEXT.into()),
            ..Default::default()
        };
        let report = list_in(dir.path(), &env);
        assert_eq!(serde_json::to_value(&report).unwrap()["is_wisp"], false);
        let text = render_show(&report, Painter::plain());
        assert!(text.contains("warning:") && text.contains("pipe/other"));
        assert!(text.contains(WISP_ENGINE_HOST));
        assert!(!text.contains("wisp context use"));
        assert_eq!(fs::read(path).unwrap(), foreign);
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

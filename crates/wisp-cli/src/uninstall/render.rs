use std::path::{Path, PathBuf};

use wisp_engine::context::{CurrentChange, DEFAULT_CONTEXT, WispContextState};
use wisp_platform::user_path::PathRemoval;

use super::{
    data::DataRemoval,
    steps::{
        AutostartRemoval, DaemonStop, DistroRemoval, EngineStop, Outcome, PluginRemoval, Report,
        Skip,
    },
};
use crate::output::{Painter, Tone};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub distro: String,
    pub bin_dir: PathBuf,
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    pub docker_config: PathBuf,
    pub keep_data: bool,
}

pub fn plan(plan: &Plan, painter: Painter) -> String {
    let mut out = String::from("Uninstalling stops wispd and the engine, then removes:\n");
    let mut item = |text: String| out.push_str(&format!("  - {text}\n"));
    item(format!(
        "the docker context `wisp` in {}; docker goes back to the context it used before",
        plan.docker_config.display(),
    ));
    item(format!(
        "Wisp's CLI plugin folder from cliPluginsExtraDirs, and plugin copies Wisp put into {} that nobody changed since",
        plan.docker_config.join("cli-plugins").display(),
    ));
    item(format!("{} from your user PATH", plan.bin_dir.display()));
    item("the login entry `Wisp`".to_owned());
    if plan.keep_data {
        out.push_str(&format!(
            "It keeps the WSL distro `{}` with its images, containers and volumes, and the data in {} and {}.\n",
            plan.distro,
            plan.data_dir.display(),
            plan.config_dir.display(),
        ));
    } else {
        out.push_str(&format!(
            "  - {}\n",
            painter.paint(
                Tone::Bad,
                &format!(
                    "the WSL distro `{}` with every image, container and volume in it",
                    plan.distro,
                ),
            ),
        ));
        out.push_str(&format!(
            "  - {}: the engine disk, logs and state\n  - {}: the settings\n",
            plan.data_dir.display(),
            plan.config_dir.display(),
        ));
        out.push_str(&format!(
            "{}\n",
            painter.paint(
                Tone::Dim,
                "To keep the engine data for a later install, cancel and run `wisp uninstall --keep-data`.",
            ),
        ));
    }
    out.push_str(&format!(
        "{}\n",
        painter.paint(
            Tone::Dim,
            "Docker Desktop, its contexts and other WSL distros are not touched.",
        ),
    ));
    out
}

struct Lines<'a> {
    out: String,
    painter: Painter,
    distro: &'a str,
}

impl Lines<'_> {
    fn line(&mut self, tone: Option<Tone>, text: &str) {
        let text = match tone {
            Some(tone) => self.painter.paint(tone, text),
            None => text.to_owned(),
        };
        self.out.push_str(&text);
        self.out.push('\n');
    }

    fn outcome<T>(&mut self, step: &str, outcome: &Outcome<T>, done: impl FnOnce(&mut Self, &T)) {
        match outcome {
            Outcome::Done(value) => done(self, value),
            Outcome::Skipped(skip) => {
                if let Some(text) = self.skip_text(step, *skip) {
                    self.line(Some(Tone::Warn), &text);
                }
            }
            Outcome::Failed(error) => {
                let text = format!(
                    "{} {step}: {error:#}",
                    self.painter.paint(Tone::Bad, "error:"),
                );
                self.line(None, &text);
            }
        }
    }

    fn skip_text(&self, step: &str, skip: Skip) -> Option<String> {
        match skip {
            Skip::KeepData => None,
            Skip::DaemonRunning => Some(format!("Skipped {step}: wispd is still running.")),
            Skip::ForeignDistro => Some(format!(
                "Skipped {step}: the WSL distro `{}` is not Wisp's.",
                self.distro,
            )),
            Skip::DistroFailed => Some(format!(
                "Skipped {step}: the WSL distro `{}` is still registered.",
                self.distro,
            )),
        }
    }
}

fn plugin_lines(lines: &mut Lines<'_>, removal: &PluginRemoval) {
    if removal.extra_dir {
        lines.line(
            None,
            "Removed Wisp's plugin folder from cliPluginsExtraDirs.",
        );
    }
    for path in &removal.copies.removed {
        lines.line(None, &format!("Removed {}.", path.display()));
    }
    for path in &removal.copies.kept {
        lines.line(
            Some(Tone::Warn),
            &format!(
                "Kept {}: it is not the copy Wisp installed.",
                path.display(),
            ),
        );
    }
}

fn data_lines(lines: &mut Lines<'_>, removal: &DataRemoval, install: &Path) {
    for path in &removal.removed {
        lines.line(None, &format!("Deleted {}.", path.display()));
    }
    if !removal.kept.is_empty() {
        lines.line(
            Some(Tone::Dim),
            &format!(
                "The program files in {} stay until you remove Wisp in Settings > Apps.",
                install.display(),
            ),
        );
    }
}

pub fn report(report: &Report, plan: &Plan, painter: Painter) -> String {
    let distro = plan.distro.as_str();
    let mut lines = Lines {
        out: String::new(),
        painter,
        distro,
    };
    lines.outcome("stopping wispd", &report.daemon, |lines, stop| {
        let text = match stop {
            DaemonStop::NotRunning => "wispd was not running.",
            DaemonStop::Stopped => "Stopped wispd.",
        };
        lines.line(None, text);
    });
    lines.outcome("stopping the engine", &report.engine, |lines, stop| {
        match stop {
            EngineStop::NotRegistered => {}
            EngineStop::Stopped => lines.line(None, "Stopped the engine."),
            EngineStop::Foreign { found } => lines.line(
                Some(Tone::Warn),
                &format!(
                    "The WSL distro `{distro}` keeps running: its disk is in {}, not in Wisp's folder.",
                    found.display(),
                ),
            ),
        }
    });
    lines.outcome(
        "removing the login entry",
        &report.autostart,
        |lines, removal| match removal {
            AutostartRemoval::NotRegistered => {}
            AutostartRemoval::Removed => lines.line(None, "Removed the login entry."),
            AutostartRemoval::OtherInstall { exe } => lines.line(
                Some(Tone::Warn),
                &format!(
                    "Kept the login entry: it starts another Wisp install, {}.",
                    exe.display(),
                ),
            ),
        },
    );
    lines.outcome("editing the user PATH", &report.path, |lines, removal| {
        if let PathRemoval::Removed { entries } = removal {
            lines.line(
                None,
                &format!("Removed {} from the user PATH.", entries.join(", ")),
            );
        }
    });
    lines.outcome(
        "removing the docker context",
        &report.context,
        |lines, cleanup| {
            let current = match &cleanup.current {
                CurrentChange::Unchanged => String::new(),
                CurrentChange::Restored(name) => format!("; docker uses `{name}` again"),
                CurrentChange::Default => format!("; docker uses `{DEFAULT_CONTEXT}` now"),
            };
            match cleanup.context {
                WispContextState::Removed => {
                    lines.line(
                        None,
                        &format!("Removed the docker context `wisp`{current}."),
                    );
                }
                WispContextState::Absent if !current.is_empty() => {
                    lines.line(None, &format!("docker no longer uses `wisp`{current}."));
                }
                WispContextState::Absent => {}
                WispContextState::Foreign => lines.line(
                    Some(Tone::Warn),
                    "Kept the docker context `wisp`: Wisp did not create it.",
                ),
            }
        },
    );
    lines.outcome("removing CLI plugins", &report.plugins, plugin_lines);
    lines.outcome(
        "removing the engine distro",
        &report.distro,
        |lines, removal| match removal {
            DistroRemoval::NotRegistered => {}
            DistroRemoval::Unregistered => lines.line(
                None,
                &format!("Unregistered the WSL distro `{distro}` and deleted its disk."),
            ),
            DistroRemoval::Foreign { found } => lines.line(
                Some(Tone::Warn),
                &format!(
                    "Kept the WSL distro `{distro}`: its disk is in {}, not in Wisp's folder.",
                    found.display(),
                ),
            ),
        },
    );
    lines.outcome("deleting Wisp's data", &report.data, |lines, removal| {
        data_lines(lines, removal, &plan.bin_dir);
    });
    if matches!(report.distro, Outcome::Skipped(Skip::KeepData)) {
        lines.line(
            Some(Tone::Dim),
            &format!(
                "Kept the WSL distro `{distro}` and the data in {} and {}.",
                plan.data_dir.display(),
                plan.config_dir.display(),
            ),
        );
    }
    if report.succeeded() {
        lines.line(Some(Tone::Good), "Wisp is uninstalled.");
    } else {
        lines.line(
            Some(Tone::Bad),
            "Some steps failed; fix the errors above and run `wisp uninstall` again.",
        );
    }
    lines.out
}

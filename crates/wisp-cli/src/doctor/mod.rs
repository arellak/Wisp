#[cfg(test)]
mod tests;

use std::fmt::Write as _;

pub use wisp_doctor::{Check, CheckId, Counts, Facts, Report, Status, evaluate};

use crate::{
    output::{Painter, Tone, print, print_json},
    session::Session,
};

fn tag(status: Status, painter: Painter) -> String {
    let (text, tone) = match status {
        Status::Ok => ("ok", Tone::Good),
        Status::Skipped => ("skip", Tone::Dim),
        Status::Warn => ("warn", Tone::Warn),
        Status::Error => ("error", Tone::Bad),
    };
    painter.paint(tone, &format!("{text:<5}"))
}

pub fn render(report: &Report, painter: Painter) -> String {
    let width = report
        .checks
        .iter()
        .map(|c| c.title.len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for check in &report.checks {
        let title = format!("{:width$}", check.title);
        let _ = writeln!(
            out,
            "{} {}  {}",
            tag(check.status, painter),
            painter.paint(Tone::Bold, &title),
            check.summary,
        );
        if let Some(hint) = &check.hint {
            let indent = " ".repeat(6 + width + 2);
            let _ = writeln!(
                out,
                "{indent}{}",
                painter.paint(Tone::Dim, &format!("-> {hint}")),
            );
        }
    }
    let Counts { warn, error, .. } = report.counts;
    let verdict = match (error, warn) {
        (0, 0) => painter.paint(Tone::Good, "No problems found."),
        (0, w) => painter.paint(Tone::Warn, &format!("{w} {}.", plural(w, "warning"))),
        (e, w) => painter.paint(
            Tone::Bad,
            &format!("{e} {}, {w} {}.", plural(e, "error"), plural(w, "warning")),
        ),
    };
    let _ = writeln!(out, "\n{verdict}");
    out
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        word.to_owned()
    } else {
        format!("{word}s")
    }
}

pub async fn run(session: &Session, json: bool) -> anyhow::Result<u8> {
    let report = wisp_doctor::run(&session.doctor_target()).await;
    if json {
        print_json(&report)?;
    } else {
        print(&render(&report, Painter::ansi()));
    }
    Ok(report.exit_code())
}

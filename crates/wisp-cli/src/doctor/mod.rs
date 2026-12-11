pub mod checks;
pub mod facts;
pub mod gather;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;

use serde::Serialize;

pub use checks::{Check, CheckId, Status, evaluate};
pub use facts::Facts;

use crate::{
    output::{Painter, Tone, print, print_json},
    session::Session,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Counts {
    pub ok: usize,
    pub skipped: usize,
    pub warn: usize,
    pub error: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub status: Status,
    pub counts: Counts,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn new(checks: Vec<Check>) -> Self {
        let mut counts = Counts::default();
        for check in &checks {
            match check.status {
                Status::Ok => counts.ok += 1,
                Status::Skipped => counts.skipped += 1,
                Status::Warn => counts.warn += 1,
                Status::Error => counts.error += 1,
            }
        }
        let status = checks
            .iter()
            .map(|c| c.status)
            .filter(|s| *s != Status::Skipped)
            .max()
            .unwrap_or(Status::Ok);
        Self {
            status,
            counts,
            checks,
        }
    }

    /// 0 when everything is fine, 1 with errors, 2 with warnings only.
    pub fn exit_code(&self) -> u8 {
        match self.status {
            Status::Error => 1,
            Status::Warn => 2,
            Status::Ok | Status::Skipped => 0,
        }
    }
}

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
    let facts = gather::gather(session).await;
    let report = Report::new(evaluate(&facts));
    if json {
        print_json(&report)?;
    } else {
        print(&render(&report, Painter::ansi()));
    }
    Ok(report.exit_code())
}

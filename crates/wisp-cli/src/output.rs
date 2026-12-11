use std::{fmt::Write as _, io::Write as _};

use anstyle::{AnsiColor, Style};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
    Dim,
    Bold,
}

impl Tone {
    fn style(self) -> Style {
        match self {
            Self::Good => AnsiColor::Green.on_default(),
            Self::Warn => AnsiColor::Yellow.on_default(),
            Self::Bad => AnsiColor::Red.on_default().bold(),
            Self::Dim => Style::new().dimmed(),
            Self::Bold => Style::new().bold(),
        }
    }
}

/// Builds human output. Text is always styled with ANSI codes; [`print`] strips them when
/// stdout is not a terminal or `NO_COLOR` is set. Tests use [`Painter::plain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Painter {
    color: bool,
}

impl Painter {
    pub fn plain() -> Self {
        Self { color: false }
    }

    pub fn ansi() -> Self {
        Self { color: true }
    }

    pub fn paint(&self, tone: Tone, text: &str) -> String {
        if !self.color {
            return text.to_owned();
        }
        let style = tone.style();
        format!("{style}{text}{style:#}")
    }
}

/// Two-column `label  value` lines, labels padded to the widest one.
#[derive(Debug, Default)]
pub struct Table {
    rows: Vec<(String, String)>,
}

impl Table {
    pub fn row(&mut self, label: &str, value: impl Into<String>) -> &mut Self {
        self.rows.push((label.to_owned(), value.into()));
        self
    }

    pub fn render(&self, painter: Painter) -> String {
        let width = self.rows.iter().map(|(l, _)| l.len()).max().unwrap_or(0);
        let mut out = String::new();
        for (label, value) in &self.rows {
            let padded = format!("{label:width$}");
            let _ = writeln!(out, "{}  {value}", painter.paint(Tone::Bold, &padded));
        }
        out
    }
}

pub fn print(text: &str) {
    let mut out = anstream::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

pub fn eprint(text: &str) {
    let mut out = anstream::stderr();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

pub fn print_json<T: Serialize>(value: &T) -> anyhow::Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()?;
    Ok(())
}

pub fn error_line(painter: Painter, message: &str, hint: Option<&str>) -> String {
    let mut out = format!("{} {message}\n", painter.paint(Tone::Bad, "error:"));
    if let Some(hint) = hint {
        let _ = writeln!(out, "{} {hint}", painter.paint(Tone::Dim, "hint:"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_has_no_escape_codes() {
        let text = Painter::plain().paint(Tone::Bad, "boom");
        assert_eq!(text, "boom");
        let colored = Painter::ansi().paint(Tone::Bad, "boom");
        assert!(
            colored.starts_with('\u{1b}') && colored.contains("boom"),
            "{colored:?}",
        );
    }

    #[test]
    fn table_aligns_values() {
        let mut table = Table::default();
        table.row("wispd", "running").row("transport", "auto");
        assert_eq!(
            table.render(Painter::plain()),
            "wispd      running\ntransport  auto\n",
        );
    }

    #[test]
    fn errors_carry_their_hint() {
        assert_eq!(
            error_line(
                Painter::plain(),
                "wispd is not running",
                Some("Run `wisp start`.")
            ),
            "error: wispd is not running\nhint: Run `wisp start`.\n",
        );
    }
}

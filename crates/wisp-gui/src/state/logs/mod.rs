pub mod ansi;
pub mod entry;
pub mod model;
pub mod ring;
pub mod styled;

use wisp_ipc::{LogLevel, LogLine};

pub use entry::{LineSplitter, LogEntry, LogSource};
pub use model::LogModel;
pub use ring::LogBuffer;

pub const DEFAULT_CAPACITY: usize = 2000;
/// Lines a container's log view keeps (#43: ~3 MB per 10k lines).
pub const CONTAINER_CAPACITY: usize = 10_000;

pub fn format_line(line: &LogLine) -> String {
    let level = match line.level {
        LogLevel::Error => "ERROR",
        LogLevel::Warn => "WARN ",
        LogLevel::Info => "INFO ",
        LogLevel::Debug => "DEBUG",
        LogLevel::Trace => "TRACE",
    };
    let text = format!("{level} {}: {}", line.target, line.message);
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_level_target_and_message_without_control_characters() {
        let text = format_line(&LogLine {
            level: LogLevel::Warn,
            target: "wispd".to_owned(),
            message: "line\nbreak\ttab".to_owned(),
        });
        assert_eq!(text, "WARN  wispd: line break tab");
    }
}

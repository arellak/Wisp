use super::ansi::{AnsiParser, ParsedLine, Span};
use crate::state::timestamp::Timestamp;

/// Characters kept per line. Docker splits lines at 16 KiB; longer ones are cut here.
pub const MAX_COLUMNS: usize = 2_000;
const MAX_PENDING_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub at: Option<Timestamp>,
    pub line: ParsedLine,
}

impl LogEntry {
    pub fn plain(text: &str) -> Self {
        Self {
            at: None,
            line: ParsedLine::plain(text),
        }
    }

    /// The memory the entry takes in a buffer: itself, its text and its spans.
    pub fn bytes(&self) -> usize {
        size_of::<Self>() + self.line.text.len() + size_of_val::<[Span]>(&self.line.spans)
    }
}

#[derive(Debug, Default)]
struct Partial {
    bytes: Vec<u8>,
    parser: AnsiParser,
}

impl Partial {
    fn take_line(&mut self, end: usize, max_columns: usize) -> LogEntry {
        let rest = self.bytes.split_off(end);
        let line = std::mem::replace(&mut self.bytes, rest);
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\n', '\r']);
        let (at, message) = match text.split_once(' ') {
            Some((stamp, message)) => match Timestamp::parse(stamp) {
                Some(at) => (Some(at), message),
                None => (None, text),
            },
            None => match Timestamp::parse(text) {
                Some(at) => (Some(at), ""),
                None => (None, text),
            },
        };
        LogEntry {
            at,
            line: self.parser.parse(message, max_columns),
        }
    }
}

/// Splits the chunks of `GET /containers/{id}/logs?timestamps=1` into lines. Chunks need not
/// end at a line break (TTY containers), and stdout and stderr are split separately.
#[derive(Debug)]
pub struct LineSplitter {
    max_columns: usize,
    stdout: Partial,
    stderr: Partial,
}

impl Default for LineSplitter {
    fn default() -> Self {
        Self::new(MAX_COLUMNS)
    }
}

impl LineSplitter {
    pub fn new(max_columns: usize) -> Self {
        Self {
            max_columns,
            stdout: Partial::default(),
            stderr: Partial::default(),
        }
    }

    pub fn push(&mut self, source: LogSource, bytes: &[u8], out: &mut Vec<LogEntry>) {
        let max_columns = self.max_columns;
        let partial = match source {
            LogSource::Stdout => &mut self.stdout,
            LogSource::Stderr => &mut self.stderr,
        };
        let mut searched = partial.bytes.len();
        partial.bytes.extend_from_slice(bytes);
        while let Some(at) = partial.bytes[searched..].iter().position(|&b| b == b'\n') {
            out.push(partial.take_line(searched + at + 1, max_columns));
            searched = 0;
        }
        if partial.bytes.len() > MAX_PENDING_BYTES {
            out.push(partial.take_line(partial.bytes.len(), max_columns));
        }
    }

    /// Emits the unterminated rest of each stream, e.g. when the stream ended.
    pub fn finish(&mut self, out: &mut Vec<LogEntry>) {
        let max_columns = self.max_columns;
        for partial in [&mut self.stdout, &mut self.stderr] {
            if !partial.bytes.is_empty() {
                out.push(partial.take_line(partial.bytes.len(), max_columns));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(entries: &[LogEntry]) -> Vec<&str> {
        entries.iter().map(|e| &*e.line.text).collect()
    }

    #[test]
    fn splits_chunks_at_line_breaks_and_reads_timestamps() {
        let mut splitter = LineSplitter::default();
        let mut out = Vec::new();
        splitter.push(
            LogSource::Stdout,
            b"2026-12-11T10:00:02.5Z first\r\n2026-12-11T10:00:03Z sec",
            &mut out,
        );
        splitter.push(LogSource::Stderr, b"2026-12-11T10:00:04Z err\n", &mut out);
        splitter.push(LogSource::Stdout, b"ond\n2026-12-11T10:00:05Z", &mut out);
        assert_eq!(texts(&out), ["first", "err", "second"]);
        assert_eq!(
            out[0].at,
            Some(Timestamp {
                secs: 1_796_983_202,
                nanos: 500_000_000,
            }),
        );
        assert_eq!(out[2].at.map(|at| at.secs), Some(1_796_983_203));
        out.clear();
        splitter.finish(&mut out);
        assert_eq!(texts(&out), [""]);
        assert_eq!(out[0].at.map(|at| at.secs), Some(1_796_983_205));
    }

    #[test]
    fn lines_without_a_timestamp_keep_their_text() {
        let mut splitter = LineSplitter::default();
        let mut out = Vec::new();
        splitter.push(LogSource::Stdout, b"plain line\nnot-a-date x\n", &mut out);
        assert_eq!(texts(&out), ["plain line", "not-a-date x"]);
        assert!(out.iter().all(|e| e.at.is_none()));
    }

    #[test]
    fn a_line_without_a_break_is_cut_at_the_pending_limit() {
        let mut splitter = LineSplitter::new(10);
        let mut out = Vec::new();
        splitter.push(
            LogSource::Stdout,
            &vec![b'x'; MAX_PENDING_BYTES + 1],
            &mut out,
        );
        assert_eq!(texts(&out), ["xxxxxxxxxx\u{2026}"]);
    }

    #[test]
    fn invalid_utf8_is_replaced() {
        let mut splitter = LineSplitter::default();
        let mut out = Vec::new();
        splitter.push(LogSource::Stdout, b"a\xffb\n", &mut out);
        assert_eq!(texts(&out), ["a\u{fffd}b"]);
    }
}

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader},
    sync::mpsc,
};
use wisp_agent_proto::{LogLevel, LogLine, LogSource};

use crate::logfmt;

const QUEUE: usize = 1024;
/// Longer engine output lines are cut; the rest up to the newline is dropped.
pub const MAX_LINE_LEN: usize = 16 * 1024;

/// Forwards log lines to wispd over the control channel. When the queue is full, lines are
/// dropped and counted rather than blocking the engine's output pipes.
#[derive(Debug, Clone)]
pub struct Logger {
    tx: mpsc::Sender<LogLine>,
    dropped: Arc<AtomicU64>,
    stderr_only: bool,
}

impl Logger {
    pub fn new(stderr_only: bool) -> (Self, mpsc::Receiver<LogLine>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        (
            Self {
                tx,
                dropped: Arc::default(),
                stderr_only,
            },
            rx,
        )
    }

    /// Switch before cloning the logger for the engine and its workers.
    pub fn control_ready(&mut self) {
        self.stderr_only = false;
    }

    pub fn forward(&self, line: LogLine) {
        if self.tx.try_send(line).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Forwards every line of an engine's stdout or stderr until EOF. Invalid UTF-8 is replaced
    /// rather than ending the loop, which would close the pipe under the engine.
    pub async fn forward_output<R>(&self, source: LogSource, output: R)
    where
        R: AsyncRead + Unpin,
    {
        let mut reader = BufReader::new(output);
        let mut line = Vec::new();
        while let Ok(true) = read_line_capped(&mut reader, &mut line, MAX_LINE_LEN).await {
            self.forward(logfmt::parse(source, &String::from_utf8_lossy(&line)));
        }
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }

    pub fn log(&self, level: LogLevel, message: impl Into<String>) {
        self.log_to(level, message.into(), std::io::stderr());
    }

    fn log_to(&self, level: LogLevel, message: String, mut stderr: impl std::io::Write) {
        if self.stderr_only {
            let _ = writeln!(stderr, "wisp-agent: {}: {message}", level_name(level));
            return;
        }
        self.forward(LogLine {
            source: LogSource::Agent,
            level,
            message,
            fields: BTreeMap::new(),
        });
    }

    pub fn info(&self, message: impl Into<String>) {
        self.log(LogLevel::Info, message);
    }

    pub fn warn(&self, message: impl Into<String>) {
        self.log(LogLevel::Warn, message);
    }

    pub fn error(&self, message: impl Into<String>) {
        self.log(LogLevel::Error, message);
    }
}

/// Reads up to and including the next `\n` into `line`, keeping at most `max` bytes.
/// Returns `false` at EOF when nothing was read.
async fn read_line_capped<R>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<bool>
where
    R: AsyncBufRead + Unpin,
{
    line.clear();
    let mut read_any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(read_any);
        }
        read_any = true;
        let (used, complete) = match available.iter().position(|&b| b == b'\n') {
            Some(end) => (end + 1, true),
            None => (available.len(), false),
        };
        let room = max.saturating_sub(line.len());
        line.extend_from_slice(&available[..used.min(room)]);
        reader.consume(used);
        if complete {
            return Ok(true);
        }
    }
}

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
        LogLevel::Trace => "trace",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_logs_use_exactly_one_destination_across_startup() {
        let (mut logger, mut logs) = Logger::new(true);
        let mut stderr = Vec::new();
        logger.log_to(LogLevel::Error, "startup failed".into(), &mut stderr);
        assert_eq!(stderr, b"wisp-agent: error: startup failed\n");
        assert!(logs.try_recv().is_err());

        logger.control_ready();
        stderr.clear();
        let worker = logger.clone();
        for level in [LogLevel::Info, LogLevel::Warn, LogLevel::Error] {
            worker.log_to(level, "engine message".into(), &mut stderr);
            let line = logs.try_recv().unwrap();
            assert_eq!(line.source, LogSource::Agent);
            assert_eq!(line.level, level);
            assert_eq!(line.message, "engine message");
            assert!(logs.try_recv().is_err());
            assert!(stderr.is_empty());
        }
    }

    async fn forwarded(input: &[u8]) -> Vec<LogLine> {
        let (logger, mut rx) = Logger::new(false);
        logger.forward_output(LogSource::Dockerd, input).await;
        drop(logger);
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        lines
    }

    #[tokio::test]
    async fn non_utf8_line_does_not_stop_forwarding() {
        let lines = forwarded(b"ok1\n\xff\xfe\nok3\n").await;
        let messages: Vec<_> = lines.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(messages, ["ok1", "\u{fffd}\u{fffd}", "ok3"]);
    }

    #[tokio::test]
    async fn long_lines_are_cut_and_the_next_line_survives() {
        let mut input = vec![b'x'; MAX_LINE_LEN * 3];
        input.extend_from_slice(b"\nnext");
        let lines = forwarded(&input).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].message.len(), MAX_LINE_LEN);
        assert_eq!(lines[1].message, "next");
    }
}

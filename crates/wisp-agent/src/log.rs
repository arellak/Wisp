use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::mpsc;
use wisp_agent_proto::{LogLevel, LogLine, LogSource};

const QUEUE: usize = 1024;

/// Forwards log lines to wispd over the control channel. When the queue is full, lines are
/// dropped and counted rather than blocking the engine's output pipes.
#[derive(Debug, Clone)]
pub struct Logger {
    tx: mpsc::Sender<LogLine>,
    dropped: Arc<AtomicU64>,
    echo: bool,
}

impl Logger {
    /// With `echo`, the agent's own lines also go to stderr.
    pub fn new(echo: bool) -> (Self, mpsc::Receiver<LogLine>) {
        let (tx, rx) = mpsc::channel(QUEUE);
        (
            Self {
                tx,
                dropped: Arc::default(),
                echo,
            },
            rx,
        )
    }

    pub fn forward(&self, line: LogLine) {
        if self.tx.try_send(line).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }

    pub fn log(&self, level: LogLevel, message: impl Into<String>) {
        let message = message.into();
        if self.echo {
            eprintln!("wisp-agent: {}: {message}", level_name(level));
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

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
        LogLevel::Trace => "trace",
    }
}

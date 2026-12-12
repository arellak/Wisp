use std::path::PathBuf;

use tracing_appender::{non_blocking::WorkerGuard, rolling};
pub use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{EnvFilter, Layer, fmt, layer::SubscriberExt, util::SubscriberInitExt};

pub const LOG_ENV: &str = "WISP_LOG";
const KEEP_FILES: usize = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogApp {
    Daemon,
    Cli,
    Gui,
    Agent,
    Updater,
}

impl LogApp {
    pub fn file_prefix(self) -> &'static str {
        match self {
            Self::Daemon => "wispd",
            Self::Cli => "wisp-cli",
            Self::Gui => "wisp-gui",
            Self::Agent => "wisp-agent",
            Self::Updater => "wisp-updater",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogOptions {
    pub app: LogApp,
    pub dir: Option<PathBuf>,
    pub stderr: bool,
    pub default_level: LevelFilter,
}

#[must_use = "dropping the guard stops file logging"]
pub struct LogGuard {
    _file: Option<WorkerGuard>,
}

pub fn init(options: LogOptions) -> std::io::Result<LogGuard> {
    let filter = || {
        EnvFilter::builder()
            .with_default_directive(options.default_level.into())
            .with_env_var(LOG_ENV)
            .from_env_lossy()
    };
    let (file_layer, guard) = match &options.dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            let appender = rolling::Builder::new()
                .rotation(rolling::Rotation::DAILY)
                .filename_prefix(options.app.file_prefix())
                .filename_suffix("log")
                .max_log_files(KEEP_FILES)
                .build(dir)
                .map_err(std::io::Error::other)?;
            let (writer, guard) = tracing_appender::non_blocking(appender);
            let layer = fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_filter(filter());
            (Some(layer), Some(guard))
        }
        None => (None, None),
    };
    let stderr_layer = options.stderr.then(|| {
        fmt::layer()
            .with_writer(std::io::stderr)
            .with_target(false)
            .without_time()
            .with_filter(filter())
    });
    let _ = tracing_subscriber::registry()
        .with(file_layer)
        .with(stderr_layer)
        .try_init();
    Ok(LogGuard { _file: guard })
}

/// Logs every panic as an error, with its message, place and backtrace, then runs the previous
/// hook. A release wispd has no console, so its log file is the only place a panic shows.
pub fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info.payload_as_str().unwrap_or("a non-text payload");
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        let backtrace = std::backtrace::Backtrace::capture();
        match backtrace.status() {
            std::backtrace::BacktraceStatus::Captured => {
                tracing::error!(location, %backtrace, "panicked: {message}");
            }
            _ => tracing::error!(location, "panicked: {message}"),
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    use super::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// GH-101: a panic reaches the log, not only the console a release wispd does not have.
    #[test]
    fn panics_are_logged() {
        log_panics();
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let result = std::thread::spawn(move || {
            tracing::subscriber::with_default(subscriber, || {
                std::panic::catch_unwind(|| panic!("wisp-test panic {}", 42))
            })
        })
        .join()
        .unwrap();
        assert!(result.is_err());
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("ERROR"), "{text}");
        assert!(text.contains("panicked: wisp-test panic 42"), "{text}");
        assert!(text.contains("logging.rs"), "{text}");
    }

    #[test]
    fn writes_log_file() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let _guard = init(LogOptions {
                app: LogApp::Gui,
                dir: Some(tmp.path().to_path_buf()),
                stderr: false,
                default_level: LevelFilter::INFO,
            })
            .unwrap();
            tracing::info!("hello from test");
        }
        let files: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        let name = files[0].file_name().to_string_lossy().into_owned();
        assert!(
            name.starts_with("wisp-gui.") && name.ends_with(".log"),
            "{name}",
        );
        let text = std::fs::read_to_string(files[0].path()).unwrap();
        assert!(text.contains("hello from test"));
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::LogApp;

    #[test]
    fn no_prefix_shadows_another() {
        let apps = [LogApp::Daemon, LogApp::Cli, LogApp::Gui, LogApp::Agent];
        for a in apps {
            for b in apps {
                if a != b {
                    assert!(!b.file_prefix().starts_with(a.file_prefix()), "{a:?} {b:?}");
                }
            }
        }
    }
}

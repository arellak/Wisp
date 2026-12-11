//! `wisp logs`: reads wispd's daily log files. Engine lines are the ones wispd logs for
//! wisp-agent (target `wisp_agent`), which carry the containerd and dockerd output.

use std::{
    collections::VecDeque,
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use wisp_core::logging::LogApp;

const ENGINE_TARGET: &str = " wisp_agent: ";
const FOLLOW_POLL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFilter {
    All,
    Engine,
    Daemon,
}

/// A point in time as seconds since the Unix epoch (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Since(pub u64);

impl Since {
    pub fn parse(text: &str) -> Result<Self, String> {
        if let Some(at) = parse_timestamp(text) {
            return Ok(Self(at));
        }
        let ago = wisp_core::duration::parse(text).map_err(|_| {
            format!("invalid time {text:?}: use a duration such as 10m or 2h, or a UTC time such as 2026-12-11T10:00:00Z")
        })?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self(now.saturating_sub(ago).as_secs()))
    }
}

/// Parses the start of a tracing timestamp (`2026-12-11T10:00:00.123456Z`) or a plain date,
/// as UTC.
pub fn parse_timestamp(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let number = |range: std::ops::Range<usize>| -> Option<u64> {
        let part = text.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let seconds = match bytes.get(10) {
        None => 0,
        Some(b'T') if bytes.get(13) == Some(&b':') && bytes.get(16) == Some(&b':') => {
            let (h, m, s) = (number(11..13)?, number(14..16)?, number(17..19)?);
            if h > 23 || m > 59 || s > 60 {
                return None;
            }
            h * 3600 + m * 60 + s
        }
        Some(_) => return None,
    };
    Some(days_from_civil(year, month, day) * 86_400 + seconds)
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar (Howard Hinnant's algorithm).
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * 146_097 + day_of_era).saturating_sub(719_468)
}

/// Decides line by line what to print. A line without a timestamp continues the previous
/// record and shares its fate.
#[derive(Debug, Clone)]
pub struct LineFilter {
    sources: SourceFilter,
    since: Option<Since>,
    keep_continuation: bool,
}

impl LineFilter {
    pub fn new(sources: SourceFilter, since: Option<Since>) -> Self {
        Self {
            sources,
            since,
            keep_continuation: true,
        }
    }

    pub fn keep(&mut self, line: &str) -> bool {
        let Some(at) = line.split_whitespace().next().and_then(parse_timestamp) else {
            return self.keep_continuation;
        };
        let engine = line.contains(ENGINE_TARGET);
        let source = match self.sources {
            SourceFilter::All => true,
            SourceFilter::Engine => engine,
            SourceFilter::Daemon => !engine,
        };
        let recent = self.since.is_none_or(|since| at >= since.0);
        self.keep_continuation = source && recent;
        self.keep_continuation
    }
}

/// wispd's log files, oldest first (the rolling appender names them `wispd.<date>.log`).
pub fn log_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let prefix = format!("{}.", LogApp::Daemon.file_prefix());
    let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".log"))
            })
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    files.sort();
    Ok(files)
}

/// The last `tail` kept lines of all files (all of them when `tail` is 0).
pub fn tail_lines(
    files: &[PathBuf],
    filter: &mut LineFilter,
    tail: usize,
) -> io::Result<Vec<String>> {
    let mut kept = VecDeque::new();
    for file in files {
        let text = String::from_utf8_lossy(&fs::read(file)?).into_owned();
        for line in text.lines() {
            if filter.keep(line) {
                if tail > 0 && kept.len() == tail {
                    kept.pop_front();
                }
                kept.push_back(line.to_owned());
            }
        }
    }
    Ok(kept.into())
}

/// Follows the newest log file from its current end, switching to a newer file when the
/// appender rotates at midnight.
#[derive(Debug)]
pub struct Follower {
    dir: PathBuf,
    current: Option<(PathBuf, u64)>,
    partial: Vec<u8>,
}

impl Follower {
    pub fn at_end(dir: &Path) -> io::Result<Self> {
        let current = match log_files(dir)?.pop() {
            Some(path) => {
                let len = fs::metadata(&path)?.len();
                Some((path, len))
            }
            None => None,
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            current,
            partial: Vec::new(),
        })
    }

    /// The complete lines written since the last call.
    pub fn poll(&mut self) -> io::Result<Vec<String>> {
        let mut bytes = Vec::new();
        let newest = log_files(&self.dir)?.pop();
        if let Some((path, offset)) = &mut self.current {
            *offset += read_from(path, *offset, &mut bytes)?;
        }
        if let Some(newest) = newest
            && self
                .current
                .as_ref()
                .is_none_or(|(path, _)| *path != newest)
        {
            let read = read_from(&newest, 0, &mut bytes)?;
            self.current = Some((newest, read));
        }
        self.partial.extend_from_slice(&bytes);
        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else {
            return Ok(Vec::new());
        };
        let complete: Vec<u8> = self.partial.drain(..=end).collect();
        Ok(String::from_utf8_lossy(&complete)
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

fn read_from(path: &Path, offset: u64, into: &mut Vec<u8>) -> io::Result<u64> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() < offset {
        return Ok(0);
    }
    file.seek(SeekFrom::Start(offset))?;
    let read = file.read_to_end(into)?;
    Ok(read as u64)
}

pub fn follow(dir: &Path, mut filter: LineFilter, mut emit: impl FnMut(&str)) -> io::Result<()> {
    let mut follower = Follower::at_end(dir)?;
    loop {
        std::thread::sleep(FOLLOW_POLL);
        for line in follower.poll()? {
            if filter.keep(&line) {
                emit(&line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    const DAEMON: &str = "2026-12-11T10:00:00.000001Z  INFO wispd: wispd started version=\"0.1.0\"";
    const ENGINE: &str =
        "2026-12-11T10:00:05.000001Z  WARN wisp_agent: overlay mount failed source=\"dockerd\"";

    #[test]
    fn timestamps_parse_as_utc() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp("2000-03-01"), Some(951_868_800));
        assert_eq!(
            parse_timestamp("2026-12-11T10:00:00.123456Z"),
            Some(1_796_983_200),
        );
        for bad in ["", "today", "2026-13-01", "2026-12-11 10:00", "  INFO"] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn since_accepts_durations_and_times() {
        assert_eq!(
            Since::parse("2026-12-11T10:00:00Z"),
            Ok(Since(1_796_983_200)),
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let Since(at) = Since::parse("10m").unwrap();
        assert!((now - 601..=now - 599).contains(&at), "{at} vs {now}");
        assert!(Since::parse("yesterday").is_err());
    }

    #[test]
    fn sources_split_engine_and_daemon_lines() {
        let continuation = "  at line two of the engine message";
        let lines = [DAEMON, ENGINE, continuation];
        let keep = |sources| {
            let mut filter = LineFilter::new(sources, None);
            lines
                .iter()
                .filter(|line| filter.keep(line))
                .copied()
                .collect::<Vec<_>>()
        };
        assert_eq!(keep(SourceFilter::All), lines);
        assert_eq!(keep(SourceFilter::Engine), [ENGINE, continuation]);
        assert_eq!(keep(SourceFilter::Daemon), [DAEMON]);
    }

    #[test]
    fn since_drops_older_records() {
        let mut filter = LineFilter::new(
            SourceFilter::All,
            Some(Since::parse("2026-12-11T10:00:01Z").unwrap()),
        );
        assert!(!filter.keep(DAEMON));
        assert!(!filter.keep("  continuation of the old record"));
        assert!(filter.keep(ENGINE));
    }

    #[test]
    fn tail_spans_files_in_date_order() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("wispd.2026-12-10.log"),
            format!("{DAEMON}\n"),
        )
        .unwrap();
        fs::write(
            dir.path().join("wispd.2026-12-11.log"),
            format!("{ENGINE}\n"),
        )
        .unwrap();
        fs::write(dir.path().join("wisp-gui.2026-12-11.log"), "gui\n").unwrap();
        let files = log_files(dir.path()).unwrap();
        assert_eq!(files.len(), 2);
        let mut filter = LineFilter::new(SourceFilter::All, None);
        assert_eq!(
            tail_lines(&files, &mut filter, 0).unwrap(),
            [DAEMON, ENGINE],
        );
        let mut filter = LineFilter::new(SourceFilter::All, None);
        assert_eq!(tail_lines(&files, &mut filter, 1).unwrap(), [ENGINE]);
        assert!(log_files(&dir.path().join("missing")).unwrap().is_empty());
    }

    #[test]
    fn follower_returns_new_complete_lines_and_switches_files() {
        let dir = tempfile::tempdir().unwrap();
        let today = dir.path().join("wispd.2026-12-10.log");
        fs::write(&today, "old line\n").unwrap();
        let mut follower = Follower::at_end(dir.path()).unwrap();
        assert!(follower.poll().unwrap().is_empty());

        let mut file = fs::OpenOptions::new().append(true).open(&today).unwrap();
        file.write_all(b"first\nhalf").unwrap();
        assert_eq!(follower.poll().unwrap(), ["first"]);
        file.write_all(b" done\n").unwrap();
        drop(file);
        fs::write(dir.path().join("wispd.2026-12-11.log"), "next day\n").unwrap();
        assert_eq!(follower.poll().unwrap(), ["half done", "next day"]);
    }
}

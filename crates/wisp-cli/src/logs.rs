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
        let invalid = || {
            format!(
                "invalid time {text:?}: use a duration such as 10m or 2h, or a UTC time such as 2026-12-11T10:00:00Z",
            )
        };
        if text.as_bytes().get(4) == Some(&b'-') {
            return parse_time_argument(text).map(Self).ok_or_else(invalid);
        }
        let ago = wisp_core::duration::parse(text).map_err(|_| invalid())?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(Self(now.saturating_sub(ago).as_secs()))
    }
}

/// A whole `--since` time: a date, or a date and time with optional fractional seconds and `Z`.
fn parse_time_argument(text: &str) -> Option<u64> {
    let (at, rest) = parse_civil(text)?;
    let rest = rest.strip_suffix('Z').unwrap_or(rest);
    let fraction = match rest.strip_prefix('.') {
        Some(digits) => digits,
        None if rest.is_empty() => "0",
        None => return None,
    };
    (!fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit())).then_some(at)
}

/// Parses the start of a tracing timestamp (`2026-12-11T10:00:00.123456Z`) or a plain date,
/// as UTC.
pub fn parse_timestamp(text: &str) -> Option<u64> {
    parse_civil(text).map(|(at, _)| at)
}

/// A date from 1970 on, optionally with `Thh:mm:ss`, and the text after it.
fn parse_civil(text: &str) -> Option<(u64, &str)> {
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
    if year < 1970 || !(1..=12).contains(&month) || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }
    let (seconds, rest) = match bytes.get(10) {
        None => (0, ""),
        Some(b'T') if bytes.get(13) == Some(&b':') && bytes.get(16) == Some(&b':') => {
            let (h, m, s) = (number(11..13)?, number(14..16)?, number(17..19)?);
            if h > 23 || m > 59 || s > 60 {
                return None;
            }
            (h * 3600 + m * 60 + s, text.get(19..)?)
        }
        Some(_) => return None,
    };
    Some((days_from_civil(year, month, day) * 86_400 + seconds, rest))
}

fn days_in_month(year: u64, month: u64) -> u64 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar (Howard Hinnant's algorithm),
/// for a date from 1970 on.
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

/// What the initial tail printed, and where following goes on from.
#[derive(Debug)]
pub struct Tail {
    pub lines: Vec<String>,
    pub end: Position,
}

/// How far the newest log file was read; its unfinished last line waits for the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Position {
    file: Option<(PathBuf, u64)>,
    partial: Vec<u8>,
}

/// The last `tail` kept lines of all files (all of them when `tail` is 0). With `follow`, an
/// unfinished last line is left to the [`Follower`] instead of being printed.
pub fn tail_lines(
    files: &[PathBuf],
    filter: &mut LineFilter,
    tail: usize,
    follow: bool,
) -> io::Result<Tail> {
    let mut kept = VecDeque::new();
    let mut end = Position::default();
    for (index, file) in files.iter().enumerate() {
        let mut bytes = fs::read(file)?;
        if index + 1 == files.len() {
            let complete = bytes
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |at| at + 1);
            let partial = if follow {
                bytes.split_off(complete)
            } else {
                Vec::new()
            };
            end = Position {
                file: Some((file.clone(), (bytes.len() + partial.len()) as u64)),
                partial,
            };
        }
        for line in String::from_utf8_lossy(&bytes).lines() {
            if filter.keep(line) {
                if tail > 0 && kept.len() == tail {
                    kept.pop_front();
                }
                kept.push_back(line.to_owned());
            }
        }
    }
    Ok(Tail {
        lines: kept.into(),
        end,
    })
}

/// Follows the newest log file from a position, switching to a newer file when the appender
/// rotates at midnight and starting over when the file shrinks.
#[derive(Debug)]
pub struct Follower {
    dir: PathBuf,
    position: Position,
}

impl Follower {
    pub fn from(dir: &Path, position: Position) -> Self {
        Self {
            dir: dir.to_path_buf(),
            position,
        }
    }

    /// The complete lines written since the last call.
    pub fn poll(&mut self) -> io::Result<Vec<String>> {
        let newest = log_files(&self.dir)?.pop();
        let Position { file, partial } = &mut self.position;
        if let Some((path, offset)) = file {
            match read_from(path, *offset, partial)? {
                Tailed::Appended(read) => *offset += read,
                Tailed::Restarted(read) => *offset = read,
            }
        }
        if let Some(newest) = newest
            && file.as_ref().is_none_or(|(path, _)| *path != newest)
        {
            let (Tailed::Appended(read) | Tailed::Restarted(read)) =
                read_from(&newest, 0, partial)?;
            *file = Some((newest, read));
        }
        let Some(end) = partial.iter().rposition(|&b| b == b'\n') else {
            return Ok(Vec::new());
        };
        let complete: Vec<u8> = partial.drain(..=end).collect();
        Ok(String::from_utf8_lossy(&complete)
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

enum Tailed {
    Appended(u64),
    /// The file is shorter than the offset: it was truncated, and was read from its start.
    Restarted(u64),
}

/// Appends what follows `offset` to `partial`; a truncated file drops `partial`, the unfinished
/// line of its old content.
fn read_from(path: &Path, offset: u64, partial: &mut Vec<u8>) -> io::Result<Tailed> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Tailed::Appended(0)),
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() < offset {
        partial.clear();
        return Ok(Tailed::Restarted(file.read_to_end(partial)? as u64));
    }
    file.seek(SeekFrom::Start(offset))?;
    Ok(Tailed::Appended(file.read_to_end(partial)? as u64))
}

pub fn follow(
    dir: &Path,
    from: Position,
    mut filter: LineFilter,
    mut emit: impl FnMut(&str),
) -> io::Result<()> {
    let mut follower = Follower::from(dir, from);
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
        for bad in [
            "",
            "today",
            "2026-13-01",
            "2026-12-11 10:00",
            "  INFO",
            "0000-01-01",
            "0000-03-01T00:00:00Z",
            "1969-12-31",
            "2026-02-29",
            "2026-04-31",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn since_accepts_durations_and_times() {
        assert_eq!(
            Since::parse("2026-12-11T10:00:00Z"),
            Ok(Since(1_796_983_200)),
        );
        assert_eq!(
            Since::parse("2026-12-11T10:00:00.123456Z"),
            Ok(Since(1_796_983_200)),
        );
        assert_eq!(
            Since::parse("2026-12-11T10:00:00"),
            Ok(Since(1_796_983_200)),
        );
        assert_eq!(Since::parse("2028-02-29"), Ok(Since(1_835_395_200)));
        assert_eq!(Since::parse("2000-02-29"), Ok(Since(951_782_400)));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let Since(at) = Since::parse("10m").unwrap();
        assert!((now - 601..=now - 599).contains(&at), "{at} vs {now}");
        assert!(Since::parse("yesterday").is_err());
    }

    /// GH-180.
    #[test]
    fn since_rejects_whole_arguments_that_are_no_valid_time() {
        for bad in [
            "0000-01-01",
            "2026-02-31",
            "2026-12-11T00:00:00junk",
            "2026-12-11T00:00:00+02:00",
            "2026-12-11T00:00:00.",
            "2026-12-11T00:00:00.5Zx",
            "2026-12-11Z",
            "2100-02-29",
            "nonsense",
        ] {
            let err = Since::parse(bad).unwrap_err();
            assert!(err.contains("invalid time"), "{bad}: {err}");
        }
    }

    #[test]
    fn log_lines_keep_their_timestamp_prefix() {
        assert_eq!(
            parse_timestamp("2026-12-11T10:00:00.123456Z  INFO wispd: started"),
            Some(1_796_983_200),
        );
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
            tail_lines(&files, &mut filter, 0, false).unwrap().lines,
            [DAEMON, ENGINE],
        );
        let mut filter = LineFilter::new(SourceFilter::All, None);
        assert_eq!(
            tail_lines(&files, &mut filter, 1, false).unwrap().lines,
            [ENGINE],
        );
        assert!(log_files(&dir.path().join("missing")).unwrap().is_empty());
    }

    fn append(path: &Path, text: &str) {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn follower_after_tail(dir: &Path, tail: usize) -> (Vec<String>, Follower) {
        let files = log_files(dir).unwrap();
        let mut filter = LineFilter::new(SourceFilter::All, None);
        let tail = tail_lines(&files, &mut filter, tail, true).unwrap();
        (tail.lines, Follower::from(dir, tail.end))
    }

    #[test]
    fn follower_returns_new_complete_lines_and_switches_files() {
        let dir = tempfile::tempdir().unwrap();
        let today = dir.path().join("wispd.2026-12-10.log");
        fs::write(&today, "old line\n").unwrap();
        let (_, mut follower) = follower_after_tail(dir.path(), 0);
        assert!(follower.poll().unwrap().is_empty());

        append(&today, "first\nhalf");
        assert_eq!(follower.poll().unwrap(), ["first"]);
        append(&today, " done\n");
        fs::write(dir.path().join("wispd.2026-12-11.log"), "next day\n").unwrap();
        assert_eq!(follower.poll().unwrap(), ["half done", "next day"]);
    }

    /// GH-181: records written while the tail is printed, a line split across the switch to
    /// follow mode, a truncated file and the midnight rotation each come out once, in order.
    #[test]
    fn following_continues_where_the_tail_ended() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("wispd.2026-12-11.log");
        let records: String = (0..30_000).map(|n| format!("record {n}\n")).collect();
        fs::write(&log, format!("{records}split ")).unwrap();
        let (printed, mut follower) = follower_after_tail(dir.path(), 0);
        assert_eq!(printed.len(), 30_000);
        assert_eq!(printed.last().unwrap(), "record 29999");

        append(&log, "half\nA\n");
        assert_eq!(follower.poll().unwrap(), ["split half", "A"]);
        append(&log, "B\n");
        assert_eq!(follower.poll().unwrap(), ["B"]);
        append(&log, "unfinished");
        assert!(follower.poll().unwrap().is_empty());
        fs::write(&log, "C\n").unwrap();
        assert_eq!(follower.poll().unwrap(), ["C"]);
        assert!(follower.poll().unwrap().is_empty(), "nothing is replayed");
        append(&log, "D\n");
        fs::write(dir.path().join("wispd.2026-12-12.log"), "E\n").unwrap();
        assert_eq!(follower.poll().unwrap(), ["D", "E"]);
    }

    #[test]
    fn without_follow_the_unfinished_last_line_is_printed() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("wispd.2026-12-11.log"), "one\ntwo").unwrap();
        let files = log_files(dir.path()).unwrap();
        let mut filter = LineFilter::new(SourceFilter::All, None);
        assert_eq!(
            tail_lines(&files, &mut filter, 0, false).unwrap().lines,
            ["one", "two"],
        );
        let mut filter = LineFilter::new(SourceFilter::All, None);
        assert_eq!(
            tail_lines(&files, &mut filter, 0, true).unwrap().lines,
            ["one"],
        );
    }

    #[test]
    fn following_without_any_log_starts_at_the_first_file() {
        let dir = tempfile::tempdir().unwrap();
        let (printed, mut follower) = follower_after_tail(dir.path(), 10);
        assert!(printed.is_empty());
        fs::write(dir.path().join("wispd.2026-12-11.log"), "first\n").unwrap();
        assert_eq!(follower.poll().unwrap(), ["first"]);
    }
}

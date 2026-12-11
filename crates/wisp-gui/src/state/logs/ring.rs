use std::collections::VecDeque;

use super::entry::LogEntry;

/// Columns of the timestamp prefix: `2026-12-11T10:00:02.513Z `.
pub const TIMESTAMP_COLUMNS: u32 = 25;
/// The most memory a buffer's lines take, as [`LogEntry::bytes`] counts it (ADR-009: the GUI
/// stays under 60 MB). Ordinary lines reach the line capacity long before this.
pub const MAX_BYTES: usize = 8 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pushed {
    /// Rows removed from the front.
    pub removed: usize,
    /// Rows added at the end.
    pub added: usize,
}

#[derive(Debug, Default)]
struct Search {
    needle: Vec<char>,
    /// Sequence numbers of the matching lines, oldest first.
    matches: VecDeque<u64>,
    current: Option<u64>,
}

/// The newest log lines, at most `capacity` of them and `max_bytes` in all, with a
/// case-insensitive search over them. Lines get increasing sequence numbers, so matches survive
/// the eviction of older lines.
#[derive(Debug)]
pub struct LogBuffer {
    entries: VecDeque<LogEntry>,
    capacity: usize,
    bytes: usize,
    max_bytes: usize,
    first: u64,
    search: Search,
}

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Column ranges where `needle` (already folded) occurs in `text`.
pub fn find_all(text: &str, needle: &[char]) -> Vec<(u32, u32)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let hay: Vec<char> = text.chars().map(fold).collect();
    let len = u32::try_from(needle.len()).unwrap_or(u32::MAX);
    let mut hits = Vec::new();
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        if hay[at..at + needle.len()] == *needle {
            hits.push((u32::try_from(at).unwrap_or(u32::MAX), len));
            at += needle.len();
        } else {
            at += 1;
        }
    }
    hits
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self::with_max_bytes(capacity, MAX_BYTES)
    }

    pub fn with_max_bytes(capacity: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: capacity.max(1),
            bytes: 0,
            max_bytes,
            first: 0,
            search: Search::default(),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The memory the lines take, as [`LogEntry::bytes`] counts it.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, row: usize) -> Option<&LogEntry> {
        self.entries.get(row)
    }

    pub fn clear(&mut self) -> usize {
        let removed = self.entries.len();
        self.first += removed as u64;
        self.entries.clear();
        self.bytes = 0;
        self.search.matches.clear();
        self.search.current = None;
        removed
    }

    fn matches(&self, entry: &LogEntry) -> bool {
        !self.search.needle.is_empty()
            && !find_all(&entry.line.text, &self.search.needle).is_empty()
    }

    fn over_budget(&self) -> bool {
        self.entries.len() > self.capacity
            || (self.bytes > self.max_bytes && self.entries.len() > 1)
    }

    pub fn push(&mut self, batch: impl IntoIterator<Item = LogEntry>) -> Pushed {
        let before = self.entries.len();
        for (seq, entry) in (self.first + before as u64..).zip(batch) {
            if self.matches(&entry) {
                self.search.matches.push_back(seq);
            }
            self.bytes += entry.bytes();
            self.entries.push_back(entry);
        }
        let mut overflow = 0;
        while self.over_budget() {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= evicted.bytes();
            overflow += 1;
        }
        self.first += overflow as u64;
        while self
            .search
            .matches
            .front()
            .is_some_and(|&seq| seq < self.first)
        {
            self.search.matches.pop_front();
        }
        if self.search.current.is_some_and(|seq| seq < self.first) {
            self.search.current = None;
        }
        let removed = overflow.min(before);
        Pushed {
            removed,
            added: self.entries.len() - (before - removed),
        }
    }

    pub fn query(&self) -> String {
        self.search.needle.iter().collect()
    }

    /// Sets the search text; returns whether it changed.
    pub fn set_query(&mut self, query: &str) -> bool {
        let needle: Vec<char> = query.chars().map(fold).collect();
        if needle == self.search.needle {
            return false;
        }
        self.search.needle = needle;
        self.search.current = None;
        self.search.matches = (self.first..)
            .zip(&self.entries)
            .filter(|(_, entry)| self.matches(entry))
            .map(|(seq, _)| seq)
            .collect();
        true
    }

    pub fn match_count(&self) -> usize {
        self.search.matches.len()
    }

    /// The position of the current match among all matches, starting at 1; 0 when none is.
    pub fn current_position(&self) -> usize {
        self.search
            .current
            .and_then(|seq| self.search.matches.binary_search(&seq).ok())
            .map_or(0, |i| i + 1)
    }

    pub fn current_row(&self) -> Option<usize> {
        self.search.current.and_then(|seq| self.row(seq))
    }

    fn row(&self, seq: u64) -> Option<usize> {
        let row = usize::try_from(seq.checked_sub(self.first)?).ok()?;
        (row < self.entries.len()).then_some(row)
    }

    /// Moves to the next (or previous) match, wrapping around; returns its row. Without a
    /// current match, forward starts at the newest match, as the view usually shows the end.
    pub fn step(&mut self, forward: bool) -> Option<usize> {
        let matches = &self.search.matches;
        let next = match self.search.current {
            None => {
                if forward {
                    matches.front()
                } else {
                    matches.back()
                }
            }
            Some(current) => {
                let index = matches.partition_point(|&seq| seq < current);
                let found = matches.get(index) == Some(&current);
                if forward {
                    let after = if found { index + 1 } else { index };
                    matches.get(after).or_else(|| matches.front())
                } else {
                    index
                        .checked_sub(1)
                        .and_then(|i| matches.get(i))
                        .or_else(|| matches.back())
                }
            }
        }
        .copied();
        self.search.current = next;
        next.and_then(|seq| self.row(seq))
    }

    /// Search hits in a row, as column ranges of the message (without a timestamp prefix).
    pub fn hits(&self, row: usize) -> Vec<(u32, u32)> {
        match self.entries.get(row) {
            Some(entry) if !self.search.needle.is_empty() => {
                find_all(&entry.line.text, &self.search.needle)
            }
            _ => Vec::new(),
        }
    }

    pub fn is_current(&self, row: usize) -> bool {
        self.current_row() == Some(row)
    }

    pub fn display_text(entry: &LogEntry, timestamps: bool) -> String {
        match entry.at {
            Some(at) if timestamps => format!("{} {}", at.display_millis(), entry.line.text),
            None if timestamps => format!(
                "{:width$}{}",
                "",
                entry.line.text,
                width = TIMESTAMP_COLUMNS as usize,
            ),
            _ => entry.line.text.to_string(),
        }
    }

    /// All lines as plain text, for the clipboard or a file.
    pub fn export(&self, timestamps: bool) -> String {
        let mut out = String::with_capacity(self.entries.len() * 96);
        for entry in &self.entries {
            if timestamps && let Some(at) = entry.at {
                out.push_str(&at.display_millis());
                out.push(' ');
            }
            out.push_str(&entry.line.text);
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        logs::{CONTAINER_CAPACITY, LineSplitter, LogSource, ansi::Span},
        timestamp::Timestamp,
    };

    fn lines(texts: &[&str]) -> Vec<LogEntry> {
        texts.iter().map(|text| LogEntry::plain(text)).collect()
    }

    fn texts(buffer: &LogBuffer) -> Vec<String> {
        (0..buffer.len())
            .map(|row| buffer.get(row).unwrap().line.text.to_string())
            .collect()
    }

    #[test]
    fn keeps_the_newest_lines_and_reports_row_changes() {
        let mut buffer = LogBuffer::new(3);
        assert_eq!(
            buffer.push(lines(&["a", "b"])),
            Pushed {
                removed: 0,
                added: 2,
            },
        );
        assert_eq!(
            buffer.push(lines(&["c", "d"])),
            Pushed {
                removed: 1,
                added: 2,
            },
        );
        assert_eq!(texts(&buffer), ["b", "c", "d"]);
        assert_eq!(
            buffer.push(lines(&["e", "f", "g", "h", "i"])),
            Pushed {
                removed: 3,
                added: 3,
            },
            "a batch larger than the ring replaces it",
        );
        assert_eq!(texts(&buffer), ["g", "h", "i"]);
    }

    #[test]
    fn memory_stays_bounded_by_the_capacity() {
        let mut buffer = LogBuffer::new(10_000);
        for batch in 0..100 {
            buffer.push((0..1_000).map(|i| LogEntry::plain(&format!("line {batch} {i}"))));
            assert!(buffer.len() <= 10_000);
        }
        assert_eq!(buffer.len(), 10_000);
        assert_eq!(&*buffer.get(0).unwrap().line.text, "line 90 0");
    }

    /// GH-97 TC-1: 10,000 rows of a 12 KB line that changes its color at every character.
    #[test]
    fn colorful_long_lines_stay_within_the_byte_budget() {
        let mut splitter = LineSplitter::default();
        let mut parsed = Vec::new();
        let raw = format!("{}\n", "\u{1b}[31ma\u{1b}[32mb".repeat(1_000));
        splitter.push(LogSource::Stdout, raw.as_bytes(), &mut parsed);
        let line = parsed.pop().unwrap();
        let unbounded = 10_000 * line.bytes();
        assert!(unbounded > 16 << 20, "{unbounded}");

        let mut buffer = LogBuffer::new(CONTAINER_CAPACITY);
        for _ in 0..100 {
            buffer.push(std::iter::repeat_n(line.clone(), 100));
        }
        let measured: usize = (0..buffer.len())
            .map(|row| buffer.get(row).unwrap())
            .map(|e| {
                size_of::<LogEntry>() + e.line.text.len() + e.line.spans.len() * size_of::<Span>()
            })
            .sum();
        assert_eq!(measured, buffer.bytes());
        assert!(measured <= MAX_BYTES, "{measured}");
        assert!(measured <= 16 << 20, "TC-1 budget: {measured}");
        assert!(buffer.len() > 1_000, "{} rows", buffer.len());
    }

    #[test]
    fn lines_are_evicted_by_bytes_too() {
        let mut buffer = LogBuffer::with_max_bytes(100, 3 * LogEntry::plain("aaaa").bytes());
        buffer.push(lines(&["aaaa", "bbbb", "cccc"]));
        assert_eq!(buffer.len(), 3);
        assert_eq!(
            buffer.push(lines(&["dddddddd"])),
            Pushed {
                removed: 2,
                added: 1,
            },
        );
        assert_eq!(texts(&buffer), ["cccc", "dddddddd"]);
        assert_eq!(
            buffer.bytes(),
            LogEntry::plain("cccc").bytes() + LogEntry::plain("dddddddd").bytes(),
        );
        buffer.push(lines(&[&"x".repeat(1_000)]));
        assert_eq!(
            buffer.len(),
            1,
            "the newest line stays even when it alone is too big",
        );
        buffer.clear();
        assert_eq!(buffer.bytes(), 0);
    }

    #[test]
    fn search_is_case_insensitive_and_follows_new_and_evicted_lines() {
        let mut buffer = LogBuffer::new(4);
        buffer.push(lines(&["Error one", "ok", "error two"]));
        assert!(buffer.set_query("ERROR"));
        assert!(!buffer.set_query("ERROR"));
        assert_eq!(buffer.match_count(), 2);
        assert_eq!(buffer.hits(0), [(0, 5)]);
        assert_eq!(buffer.hits(1), []);

        assert_eq!(buffer.step(true), Some(0));
        assert_eq!(buffer.current_position(), 1);
        assert_eq!(buffer.step(true), Some(2));
        assert_eq!(buffer.step(true), Some(0), "wraps around");
        assert_eq!(buffer.step(false), Some(2));

        buffer.push(lines(&["more errors: error", "x"]));
        assert_eq!(
            texts(&buffer),
            ["ok", "error two", "more errors: error", "x"],
        );
        assert_eq!(buffer.match_count(), 2, "the evicted match is gone");
        assert_eq!(buffer.hits(2), [(5, 5), (13, 5)]);
        assert_eq!(
            buffer.current_row(),
            Some(1),
            "the current match moved up a row",
        );
        assert_eq!(
            buffer.step(false),
            Some(2),
            "back from the oldest wraps to the newest",
        );

        buffer.push(lines(&["a", "b", "c"]));
        assert_eq!(buffer.current_row(), None);
        assert_eq!(buffer.current_position(), 0);
        assert!(buffer.set_query(""));
        assert_eq!(buffer.match_count(), 0);
        assert_eq!(buffer.step(true), None);
    }

    #[test]
    fn hits_use_character_columns() {
        assert_eq!(find_all("ÄÖü-äöü", &['ä', 'ö', 'ü']), [(0, 3), (4, 3)]);
        assert_eq!(find_all("aaaa", &['a', 'a']), [(0, 2), (2, 2)]);
        assert_eq!(find_all("abc", &[]), []);
    }

    #[test]
    fn exports_lines_with_optional_timestamps() {
        let mut buffer = LogBuffer::new(10);
        buffer.push([
            LogEntry {
                at: Some(Timestamp {
                    secs: 1_796_983_202,
                    nanos: 513_000_000,
                }),
                ..LogEntry::plain("started")
            },
            LogEntry::plain("no time"),
        ]);
        assert_eq!(buffer.export(false), "started\nno time\n");
        assert_eq!(
            buffer.export(true),
            "2026-12-11T10:00:02.513Z started\nno time\n",
        );
        assert_eq!(
            LogBuffer::display_text(buffer.get(1).unwrap(), true),
            format!("{}no time", " ".repeat(25)),
        );
    }
}

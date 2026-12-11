use std::{
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A UTC instant with nanosecond precision, as the Docker API writes it (RFC 3339).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

impl Timestamp {
    /// Parses `2026-12-11T10:00:02.513456789Z` and offsets such as `+01:00`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (date, rest) = text.split_once(['T', 't', ' '])?;
        let mut date = date.splitn(3, '-');
        let year: i64 = number(date.next()?, 4)?;
        let month: u32 = number(date.next()?, 2)?;
        let day: u32 = number(date.next()?, 2)?;
        if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
            return None;
        }
        let (time, offset) = split_offset(rest)?;
        let (clock, fraction) = match time.split_once('.') {
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (time, None),
        };
        let mut clock = clock.splitn(3, ':');
        let hour: i64 = number(clock.next()?, 2)?;
        let minute: i64 = number(clock.next()?, 2)?;
        let second: i64 = number(clock.next()?, 2)?;
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let nanos = match fraction {
            Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                let mut nanos = 0u32;
                for (i, digit) in digits.bytes().take(9).enumerate() {
                    nanos += u32::from(digit - b'0') * 10u32.pow(8 - u32::try_from(i).ok()?);
                }
                nanos
            }
            Some(_) => return None,
            None => 0,
        };
        let secs = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
            - offset;
        Some(Self { secs, nanos })
    }

    pub fn from_system(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(elapsed) => Self {
                secs: i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
                nanos: elapsed.subsec_nanos(),
            },
            Err(before) => {
                let before = before.duration();
                Self {
                    secs: -i64::try_from(before.as_secs()).unwrap_or(i64::MAX),
                    nanos: 0,
                }
            }
        }
    }

    pub fn to_system(self) -> SystemTime {
        match u64::try_from(self.secs) {
            Ok(secs) => UNIX_EPOCH + Duration::new(secs, self.nanos),
            Err(_) => UNIX_EPOCH,
        }
    }

    /// `2026-12-11T10:00:02.513Z`: milliseconds keep log prefixes short and aligned.
    pub fn display_millis(self) -> String {
        let days = self.secs.div_euclid(86_400);
        let seconds = self.secs.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
            seconds / 3_600,
            seconds % 3_600 / 60,
            seconds % 60,
            self.nanos / 1_000_000,
        )
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_millis())
    }
}

fn number<T: std::str::FromStr>(text: &str, digits: usize) -> Option<T> {
    (text.len() == digits && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Splits `10:00:02.5+01:00` into the clock and the offset in seconds east of UTC.
fn split_offset(rest: &str) -> Option<(&str, i64)> {
    if let Some(time) = rest.strip_suffix(['Z', 'z']) {
        return Some((time, 0));
    }
    let at = rest.rfind(['+', '-'])?;
    let (time, offset) = rest.split_at(at);
    let sign = if offset.starts_with('-') { -1 } else { 1 };
    let (hours, minutes) = offset.get(1..)?.split_once(':')?;
    let hours: i64 = number(hours, 2)?;
    let minutes: i64 = number(minutes, 2)?;
    Some((time, sign * (hours * 3_600 + minutes * 60)))
}

/// Howard Hinnant's algorithms for the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_timestamps() {
        let ts = Timestamp::parse("2026-12-11T10:00:02.513456789Z").unwrap();
        assert_eq!(ts.secs, 1_796_983_202);
        assert_eq!(ts.nanos, 513_456_789);
        assert_eq!(ts.display_millis(), "2026-12-11T10:00:02.513Z");
        assert_eq!(
            Timestamp::parse("2026-12-11T11:00:02.5+01:00").unwrap(),
            Timestamp {
                secs: 1_796_983_202,
                nanos: 500_000_000,
            },
        );
        assert_eq!(
            Timestamp::parse("1970-01-01T00:00:00Z").unwrap(),
            Timestamp::default(),
        );
        assert_eq!(
            Timestamp::parse("2024-02-29T23:59:59-00:30")
                .unwrap()
                .display_millis(),
            "2024-03-01T00:29:59.000Z",
        );
        assert!(Timestamp::parse("2000-02-29T00:00:00Z").is_some());
        assert!(Timestamp::parse("2026-12-31T00:00:00Z").is_some());
    }

    #[test]
    fn rejects_malformed_input() {
        for text in [
            "",
            "2026-12-11",
            "2026-13-01T00:00:00Z",
            "2026-12-11T25:00:00Z",
            "2026-12-11T10:00:00",
            "2026-12-11T10:00:00.Z",
            "2026-12-11T10:00:00.1x2Z",
            "26-12-11T10:00:00Z",
            "2026-02-31T00:00:00Z",
            "2026-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "2026-12-00T00:00:00Z",
            "2026-12-32T00:00:00Z",
        ] {
            assert_eq!(Timestamp::parse(text), None, "{text}");
        }
    }

    #[test]
    fn round_trips_system_time() {
        let ts = Timestamp {
            secs: 1_796_983_202,
            nanos: 513_000_700,
        };
        assert_eq!(Timestamp::from_system(ts.to_system()), ts);
    }
}

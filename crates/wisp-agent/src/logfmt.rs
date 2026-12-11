//! Turns containerd's and dockerd's logrus text lines into structured [`LogLine`]s.

use std::collections::BTreeMap;

use wisp_agent_proto::{LogLevel, LogLine, LogSource};

pub fn parse(source: LogSource, line: &str) -> LogLine {
    let line = line.trim_end_matches(['\r', '\n']);
    let pairs = parse_pairs(line);
    let mut level = None;
    let mut message = None;
    let mut fields = BTreeMap::new();
    for (key, value) in pairs.iter().flatten() {
        match key.as_str() {
            "level" => level = Some(parse_level(value)),
            "msg" => message = Some(value.clone()),
            "time" => {}
            _ => {
                fields.insert(key.clone(), value.clone());
            }
        }
    }
    match (level, message) {
        (Some(level), Some(message)) => LogLine {
            source,
            level,
            message,
            fields,
        },
        _ => LogLine {
            source,
            level: LogLevel::Info,
            message: line.to_owned(),
            fields: BTreeMap::new(),
        },
    }
}

fn parse_level(level: &str) -> LogLevel {
    match level {
        "panic" | "fatal" | "error" => LogLevel::Error,
        "warning" | "warn" => LogLevel::Warn,
        "debug" => LogLevel::Debug,
        "trace" => LogLevel::Trace,
        _ => LogLevel::Info,
    }
}

/// `key=value key="quoted \"value\""`; `None` when the line is not in that format.
fn parse_pairs(line: &str) -> Option<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        while chars.next_if(|c| *c == ' ').is_some() {}
        if chars.peek().is_none() {
            return Some(pairs);
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != ' ') {
            key.push(c);
        }
        if key.is_empty() || chars.next() != Some('=') {
            return None;
        }
        let mut value = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => match chars.next()? {
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        other => value.push(other),
                    },
                    c => value.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != ' ') {
                value.push(c);
            }
        }
        pairs.push((key, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_logrus_lines() {
        let line = parse(
            LogSource::Dockerd,
            r#"time="2026-12-11T09:44:01.123Z" level=warning msg="failed to \"load\" plugin" module=grpc error="x y""#,
        );
        assert_eq!(line.level, LogLevel::Warn);
        assert_eq!(line.message, r#"failed to "load" plugin"#);
        assert_eq!(line.fields["module"], "grpc");
        assert_eq!(line.fields["error"], "x y");
        assert!(!line.fields.contains_key("time"));
    }

    #[test]
    fn other_lines_are_kept_verbatim() {
        let line = parse(LogSource::Containerd, "panic: runtime error\n");
        assert_eq!(line.level, LogLevel::Info);
        assert_eq!(line.message, "panic: runtime error");
        let unterminated = parse(LogSource::Containerd, r#"level=info msg="open"#);
        assert_eq!(unterminated.message, r#"level=info msg="open"#);
    }

    #[test]
    fn maps_levels() {
        for (text, level) in [
            ("fatal", LogLevel::Error),
            ("error", LogLevel::Error),
            ("info", LogLevel::Info),
            ("debug", LogLevel::Debug),
            ("trace", LogLevel::Trace),
        ] {
            let line = parse(LogSource::Dockerd, &format!("level={text} msg=x"));
            assert_eq!(line.level, level, "{text}");
        }
    }
}

use std::{cell::RefCell, collections::VecDeque};

use slint::{Model, ModelNotify, ModelRc, ModelTracker, StyledText};
use wisp_ipc::{LogLevel, LogLine};

use crate::ui;

pub const DEFAULT_CAPACITY: usize = 2000;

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

pub struct LogModel {
    lines: RefCell<VecDeque<Box<str>>>,
    capacity: usize,
    notify: ModelNotify,
}

impl LogModel {
    pub fn new(capacity: usize) -> Self {
        Self {
            lines: RefCell::new(VecDeque::new()),
            capacity: capacity.max(1),
            notify: ModelNotify::default(),
        }
    }

    pub fn push_batch(&self, batch: impl IntoIterator<Item = String>) {
        let (removed, added, len) = {
            let mut lines = self.lines.borrow_mut();
            let before = lines.len();
            lines.extend(batch.into_iter().map(String::into_boxed_str));
            let overflow = lines.len().saturating_sub(self.capacity);
            lines.drain(..overflow);
            let len = lines.len();
            let removed = overflow.min(before);
            (removed, len - (before - removed), len)
        };
        if removed > 0 {
            self.notify.row_removed(0, removed);
        }
        if added > 0 {
            self.notify.row_added(len - added, added);
        }
    }

    pub fn text(&self, row: usize) -> Option<String> {
        self.lines.borrow().get(row).map(|line| line.to_string())
    }
}

impl Model for LogModel {
    type Data = ui::LogLine;

    fn row_count(&self) -> usize {
        self.lines.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<ui::LogLine> {
        self.lines.borrow().get(row).map(|text| ui::LogLine {
            text: (**text).into(),
            styled: StyledText::from_plain_text(text),
            bgs: ModelRc::default(),
            hits: ModelRc::default(),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(model: &LogModel) -> Vec<String> {
        (0..model.row_count())
            .filter_map(|row| model.text(row))
            .collect()
    }

    #[test]
    fn keeps_the_newest_lines_up_to_capacity() {
        let model = LogModel::new(3);
        model.push_batch(["a", "b"].map(String::from));
        assert_eq!(lines(&model), ["a", "b"]);
        model.push_batch(["c", "d", "e"].map(String::from));
        assert_eq!(lines(&model), ["c", "d", "e"]);
        model.push_batch(["f", "g", "h", "i"].map(String::from));
        assert_eq!(lines(&model), ["g", "h", "i"]);
    }

    #[test]
    fn row_data_carries_the_text() {
        let model = LogModel::new(10);
        model.push_batch([String::from("hello")]);
        let row = model.row_data(0).unwrap();
        assert_eq!(row.text, "hello");
        assert!(model.row_data(1).is_none());
    }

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

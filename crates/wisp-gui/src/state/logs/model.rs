use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use slint::{Model, ModelNotify, ModelRc, ModelTracker, VecModel};

use super::{
    entry::LogEntry,
    ring::{LogBuffer, Pushed, TIMESTAMP_COLUMNS},
    styled::{self, Palette, Run},
};
use crate::ui;

const HIT_ALPHA: u8 = 0x90;

/// A log view's rows over a [`LogBuffer`]. Slint asks only for the rows on screen, so styled
/// text and highlight runs are built for those rows alone.
pub struct LogModel {
    buffer: RefCell<LogBuffer>,
    timestamps: Cell<bool>,
    palette: Cell<&'static Palette>,
    notify: ModelNotify,
}

impl LogModel {
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: RefCell::new(LogBuffer::new(capacity)),
            timestamps: Cell::new(false),
            palette: Cell::new(styled::palette(true)),
            notify: ModelNotify::default(),
        }
    }

    pub fn shared(capacity: usize) -> ModelRc<ui::LogLine> {
        ModelRc::from(Rc::new(Self::new(capacity)))
    }

    pub fn push_batch(&self, batch: impl IntoIterator<Item = String>) {
        self.push_entries(batch.into_iter().map(|text| LogEntry::plain(&text)));
    }

    pub fn push_entries(&self, batch: impl IntoIterator<Item = LogEntry>) -> Pushed {
        let pushed = self.buffer.borrow_mut().push(batch);
        if pushed.removed > 0 {
            self.notify.row_removed(0, pushed.removed);
        }
        if pushed.added > 0 {
            let len = self.buffer.borrow().len();
            self.notify.row_added(len - pushed.added, pushed.added);
        }
        pushed
    }

    pub fn clear(&self) {
        let removed = self.buffer.borrow_mut().clear();
        if removed > 0 {
            self.notify.row_removed(0, removed);
        }
    }

    pub fn len(&self) -> usize {
        self.buffer.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.borrow().is_empty()
    }

    pub fn text(&self, row: usize) -> Option<String> {
        let buffer = self.buffer.borrow();
        buffer
            .get(row)
            .map(|entry| LogBuffer::display_text(entry, self.timestamps.get()))
    }

    pub fn set_timestamps(&self, on: bool) {
        if self.timestamps.replace(on) != on {
            self.notify.reset();
        }
    }

    pub fn set_dark(&self, dark: bool) {
        let palette = styled::palette(dark);
        if !std::ptr::eq(self.palette.replace(palette), palette) {
            self.notify.reset();
        }
    }

    pub fn set_query(&self, query: &str) {
        if self.buffer.borrow_mut().set_query(query) {
            self.notify.reset();
        }
    }

    pub fn search(&self) -> ui::LogSearch {
        let buffer = self.buffer.borrow();
        ui::LogSearch {
            query: buffer.query().into(),
            count: count(buffer.match_count()),
            current: count(buffer.current_position()),
        }
    }

    /// Moves to the next or previous match; returns its row for the view to scroll to.
    pub fn find(&self, forward: bool) -> Option<usize> {
        let (before, after) = {
            let mut buffer = self.buffer.borrow_mut();
            let before = buffer.current_row();
            (before, buffer.step(forward))
        };
        for row in [before, after].into_iter().flatten() {
            self.notify.row_changed(row);
        }
        after
    }

    pub fn export(&self) -> String {
        self.buffer.borrow().export(self.timestamps.get())
    }

    fn build(&self, row: usize) -> Option<ui::LogLine> {
        let buffer = self.buffer.borrow();
        let entry = buffer.get(row)?;
        let palette = self.palette.get();
        let timestamps = self.timestamps.get();
        let offset = if timestamps { TIMESTAMP_COLUMNS } else { 0 };
        let text = LogBuffer::display_text(entry, timestamps);
        let mut runs = Vec::with_capacity(entry.line.spans.len() + 1);
        let mut backgrounds = Vec::new();
        if timestamps && entry.at.is_some() {
            runs.push(Run {
                start: 0,
                len: TIMESTAMP_COLUMNS - 1,
                color: palette.muted,
            });
        }
        for span in &entry.line.spans {
            let (fg, bg) = palette.resolve(&span.style);
            if let Some(color) = fg {
                runs.push(Run {
                    start: span.start + offset,
                    len: span.len,
                    color,
                });
            }
            if let Some(color) = bg {
                backgrounds.push(ui::LogSpan {
                    col: column(span.start + offset),
                    len: column(span.len),
                    color: color.slint(),
                });
            }
        }
        let hit = if buffer.is_current(row) {
            palette.current_hit
        } else {
            palette.hit
        };
        let hits: Vec<ui::LogSpan> = buffer
            .hits(row)
            .into_iter()
            .map(|(start, len)| ui::LogSpan {
                col: column(start + offset),
                len: column(len),
                color: hit.slint_alpha(HIT_ALPHA),
            })
            .collect();
        Some(ui::LogLine {
            styled: styled::styled(&text, &runs),
            text: text.into(),
            bgs: vec_model(backgrounds),
            hits: vec_model(hits),
        })
    }
}

fn count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn column(n: u32) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn vec_model(items: Vec<ui::LogSpan>) -> ModelRc<ui::LogSpan> {
    if items.is_empty() {
        ModelRc::default()
    } else {
        ModelRc::from(Rc::new(VecModel::from(items)))
    }
}

impl Model for LogModel {
    type Data = ui::LogLine;

    fn row_count(&self) -> usize {
        self.len()
    }

    fn row_data(&self, row: usize) -> Option<ui::LogLine> {
        self.build(row)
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
    use crate::state::logs::ansi::AnsiParser;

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
    fn rows_carry_colors_backgrounds_and_search_hits() {
        let model = LogModel::new(10);
        let line = AnsiParser::default().parse("ok \u{1b}[41;37mFAIL\u{1b}[0m fail", 100);
        model.push_entries([LogEntry { at: None, line }]);
        let row = model.row_data(0).unwrap();
        assert_eq!(row.text, "ok FAIL fail");
        assert_eq!(row.bgs.row_count(), 1);
        assert_eq!(row.bgs.row_data(0).unwrap().col, 3);
        assert_eq!(row.hits.row_count(), 0);

        model.set_query("fail");
        assert_eq!(model.search().count, 1);
        let row = model.row_data(0).unwrap();
        let hits: Vec<(i32, i32)> = row.hits.iter().map(|h| (h.col, h.len)).collect();
        assert_eq!(hits, [(3, 4), (8, 4)]);
        assert_eq!(model.find(true), Some(0));
        assert_eq!(model.search().current, 1);
        assert!(model.row_data(1).is_none());
    }

    #[test]
    fn timestamps_shift_columns() {
        let model = LogModel::new(10);
        let mut splitter = crate::state::logs::entry::LineSplitter::default();
        let mut out = Vec::new();
        splitter.push(
            crate::state::logs::entry::LogSource::Stdout,
            b"2026-12-11T10:00:02.513Z \x1b[42mup\x1b[0m\n",
            &mut out,
        );
        model.push_entries(out);
        model.set_timestamps(true);
        model.set_query("up");
        let row = model.row_data(0).unwrap();
        assert_eq!(row.text, "2026-12-11T10:00:02.513Z up");
        assert_eq!(row.bgs.row_data(0).unwrap().col, 25);
        assert_eq!(row.hits.row_data(0).unwrap().col, 25);
        model.set_timestamps(false);
        assert_eq!(model.row_data(0).unwrap().text, "up");
    }
}

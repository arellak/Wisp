use std::cell::RefCell;

use slint::{Model, ModelNotify, ModelTracker};

use super::{
    json_tree::{JsonKind, JsonTree},
    usage::{Tile, UsageHistory},
};
use crate::{services::docker::detail::StatsSample, ui};

fn int(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// The visible rows of the inspect tab's JSON tree.
#[derive(Default)]
pub struct JsonTreeModel {
    tree: RefCell<JsonTree>,
    notify: ModelNotify,
}

impl JsonTreeModel {
    pub fn set(&self, value: serde_json::Value) {
        self.tree.borrow_mut().replace(value);
        self.notify.reset();
    }

    pub fn clear(&self) {
        *self.tree.borrow_mut() = JsonTree::default();
        self.notify.reset();
    }

    pub fn toggle(&self, row: usize) {
        if self.tree.borrow_mut().toggle(row) {
            self.notify.reset();
        }
    }

    pub fn pretty(&self) -> String {
        self.tree.borrow().pretty()
    }
}

fn kind(kind: JsonKind) -> ui::JsonKind {
    match kind {
        JsonKind::Object => ui::JsonKind::Object,
        JsonKind::Array => ui::JsonKind::Array,
        JsonKind::Text => ui::JsonKind::Text,
        JsonKind::Number => ui::JsonKind::Number,
        JsonKind::Boolean => ui::JsonKind::Boolean,
        JsonKind::Null => ui::JsonKind::Empty,
    }
}

impl Model for JsonTreeModel {
    type Data = ui::JsonRow;

    fn row_count(&self) -> usize {
        self.tree.borrow().rows().len()
    }

    fn row_data(&self, row: usize) -> Option<ui::JsonRow> {
        let tree = self.tree.borrow();
        let item = tree.rows().get(row)?;
        Some(ui::JsonRow {
            depth: int(item.depth),
            key: item.key.as_str().into(),
            value: item.value.as_str().into(),
            kind: kind(item.kind),
            expandable: item.expandable(),
            expanded: item.expanded,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// The stats tab's tiles over the last minute of samples.
#[derive(Default)]
pub struct UsageModel {
    history: RefCell<UsageHistory>,
    tiles: RefCell<Vec<Tile>>,
    notify: ModelNotify,
}

impl UsageModel {
    pub fn push(&self, sample: StatsSample) {
        let tiles = {
            let mut history = self.history.borrow_mut();
            history.push(sample);
            history.tiles()
        };
        let before = self.tiles.replace(tiles).len();
        if before == self.row_count() {
            for row in 0..before {
                self.notify.row_changed(row);
            }
        } else {
            self.notify.reset();
        }
    }

    pub fn clear(&self) {
        self.history.borrow_mut().clear();
        self.tiles.borrow_mut().clear();
        self.notify.reset();
    }
}

impl Model for UsageModel {
    type Data = ui::StatTile;

    fn row_count(&self) -> usize {
        self.tiles.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<ui::StatTile> {
        let tiles = self.tiles.borrow();
        let tile = tiles.get(row)?;
        Some(ui::StatTile {
            title: tile.title.into(),
            value: tile.value.as_str().into(),
            detail: tile.detail.as_str().into(),
            line: tile.line.as_str().into(),
            second_line: tile.second_line.as_str().into(),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

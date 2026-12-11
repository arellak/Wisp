use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
};

use slint::{Model, ModelNotify, ModelTracker};

use super::collection::{Collection, Keyed, Op};

pub trait Resource: Keyed + 'static {
    type Row: Clone + 'static;

    fn row(&self, selected: bool) -> Self::Row;
}

/// A Slint model over a [`Collection`]: rows are built on demand, and updates notify single rows
/// so the scroll position and focus stay put (docs/research/slint.md, tables).
pub struct ResourceList<T> {
    collection: RefCell<Collection<T>>,
    selected: RefCell<HashSet<String>>,
    anchor: Cell<Option<usize>>,
    notify: ModelNotify,
}

impl<T> Default for ResourceList<T> {
    fn default() -> Self {
        Self {
            collection: RefCell::new(Collection::default()),
            selected: RefCell::new(HashSet::new()),
            anchor: Cell::new(None),
            notify: ModelNotify::default(),
        }
    }
}

impl<T: Resource> ResourceList<T> {
    pub fn update(&self, change: impl FnOnce(&mut Collection<T>, &mut Vec<Op>)) {
        let mut ops = Vec::new();
        {
            let mut collection = self.collection.borrow_mut();
            change(&mut collection, &mut ops);
            if ops
                .iter()
                .any(|op| matches!(op, Op::Removed(_) | Op::Reset))
            {
                self.selected
                    .borrow_mut()
                    .retain(|key| collection.position(key).is_some());
                self.anchor.set(None);
            }
        }
        for op in ops {
            match op {
                Op::Changed(row) => self.notify.row_changed(row),
                Op::Added(row) => self.notify.row_added(row, 1),
                Op::Removed(row) => self.notify.row_removed(row, 1),
                Op::Reset => self.notify.reset(),
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<T> {
        self.collection.borrow().get(key).cloned()
    }

    pub fn items(&self) -> Vec<T> {
        self.collection.borrow().items().to_vec()
    }

    pub fn len(&self) -> usize {
        self.collection.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.collection.borrow().is_empty()
    }

    pub fn selected(&self) -> Vec<String> {
        let selected = self.selected.borrow();
        self.collection
            .borrow()
            .items()
            .iter()
            .map(Keyed::key)
            .filter(|key| selected.contains(*key))
            .map(ToOwned::to_owned)
            .collect()
    }

    pub fn click(&self, row: usize, ctrl: bool, shift: bool) {
        let changed: Vec<usize> = {
            let collection = self.collection.borrow();
            let items = collection.items();
            if row >= items.len() {
                return;
            }
            let range = match (self.anchor.get(), shift) {
                (Some(anchor), true) => anchor.min(row)..=anchor.max(row).min(items.len() - 1),
                _ => row..=row,
            };
            let mut selected = self.selected.borrow_mut();
            let before = selected.clone();
            if !ctrl {
                selected.clear();
            }
            for item in &items[range] {
                let key = item.key();
                if ctrl && !shift && selected.contains(key) {
                    selected.remove(key);
                } else {
                    selected.insert(key.to_owned());
                }
            }
            if !shift {
                self.anchor.set(Some(row));
            }
            items
                .iter()
                .enumerate()
                .filter(|(_, item)| before.contains(item.key()) != selected.contains(item.key()))
                .map(|(i, _)| i)
                .collect()
        };
        for row in changed {
            self.notify.row_changed(row);
        }
    }
}

impl<T: Resource> Model for ResourceList<T> {
    type Data = T::Row;

    fn row_count(&self) -> usize {
        self.collection.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<T::Row> {
        let collection = self.collection.borrow();
        let item = collection.items().get(row)?;
        Some(item.row(self.selected.borrow().contains(item.key())))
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
    use std::cmp::Ordering;

    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Item(&'static str);

    impl Keyed for Item {
        fn key(&self) -> &str {
            self.0
        }

        fn order(&self, other: &Self) -> Ordering {
            self.0.cmp(other.0)
        }
    }

    impl Resource for Item {
        type Row = (String, bool);

        fn row(&self, selected: bool) -> Self::Row {
            (self.0.to_owned(), selected)
        }
    }

    fn list(keys: &[&'static str]) -> ResourceList<Item> {
        let list = ResourceList::default();
        list.update(|c, ops| c.replace(keys.iter().map(|k| Item(k)).collect(), ops));
        list
    }

    #[test]
    fn click_selects_ctrl_toggles_shift_extends() {
        let list = list(&["a", "b", "c", "d"]);
        list.click(1, false, false);
        assert_eq!(list.selected(), ["b"]);
        list.click(3, false, true);
        assert_eq!(list.selected(), ["b", "c", "d"]);
        list.click(2, true, false);
        assert_eq!(list.selected(), ["b", "d"]);
        list.click(0, false, false);
        assert_eq!(list.selected(), ["a"]);
        assert_eq!(list.row_data(0), Some(("a".to_owned(), true)));
        assert_eq!(list.row_data(1), Some(("b".to_owned(), false)));
    }

    #[test]
    fn selection_follows_keys_and_drops_removed_items() {
        let list = list(&["b", "c"]);
        list.click(1, false, false);
        list.update(|c, ops| c.upsert(Item("a"), ops));
        assert_eq!(list.selected(), ["c"]);
        assert_eq!(list.row_data(2), Some(("c".to_owned(), true)));
        list.update(|c, ops| {
            c.remove("c", ops);
        });
        assert!(list.selected().is_empty());
    }
}

use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
};

use slint::{Model, ModelNotify, ModelTracker};

use super::{
    collection::{Collection, Keyed, Op},
    diff::{Entry, diff},
    query::{Column, Filter, ListQuery, Sort},
};

pub trait Resource: Keyed + 'static {
    type Row: Clone + PartialEq + 'static;
    type Column: Column;

    /// Whether rows hidden behind the "show all" switch (stopped containers, dangling images)
    /// show before the user touches it.
    const SHOW_ALL_BY_DEFAULT: bool = true;

    fn row(&self, selected: bool) -> Self::Row;

    /// `needle` is lowercase and not empty.
    fn matches(&self, needle: &str) -> bool;

    fn compare_by(&self, other: &Self, column: Self::Column) -> Ordering;

    fn hidden_by_default(&self) -> bool {
        false
    }

    fn group(&self) -> Option<&str> {
        None
    }

    /// The header row of a group, or `None` when this resource is never grouped.
    fn group_row(_name: &str, _members: &[&Self], _expanded: bool) -> Option<Self::Row> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

const PAGE_ROWS: usize = 10;
const GROUP_PREFIX: &str = "\u{0}group:";

enum Shown<T: Resource> {
    Group { key: String, row: T::Row },
    Item(T),
}

impl<T: Resource> Shown<T> {
    fn item(&self) -> Option<&T> {
        match self {
            Self::Item(item) => Some(item),
            Self::Group { .. } => None,
        }
    }

    fn group_name(&self) -> Option<&str> {
        match self {
            Self::Group { key, .. } => key.strip_prefix(GROUP_PREFIX),
            Self::Item(_) => None,
        }
    }
}

impl<T: Resource> Entry for Shown<T> {
    fn key(&self) -> &str {
        match self {
            Self::Group { key, .. } => key,
            Self::Item(item) => item.key(),
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Group { row: a, .. }, Self::Group { row: b, .. }) => a == b,
            (Self::Item(a), Self::Item(b)) => a == b,
            _ => false,
        }
    }
}

/// A Slint model over a [`Collection`]: the rows the current query admits, sorted and optionally
/// grouped. Rows are built on demand, and updates notify single rows so the scroll position and
/// focus stay put (docs/research/slint.md, tables). Selection, anchor and cursor are keyed, so
/// they survive re-sorts, filters and resyncs.
pub struct ResourceList<T: Resource> {
    collection: RefCell<Collection<T>>,
    query: RefCell<ListQuery<T::Column>>,
    shown: RefCell<Vec<Shown<T>>>,
    collapsed: RefCell<HashSet<String>>,
    selected: RefCell<HashSet<String>>,
    anchor: RefCell<Option<String>>,
    cursor: RefCell<Option<String>>,
    notify: ModelNotify,
}

impl<T: Resource> Default for ResourceList<T> {
    fn default() -> Self {
        Self {
            collection: RefCell::new(Collection::default()),
            query: RefCell::new(ListQuery::new(T::SHOW_ALL_BY_DEFAULT)),
            shown: RefCell::new(Vec::new()),
            collapsed: RefCell::new(HashSet::new()),
            selected: RefCell::new(HashSet::new()),
            anchor: RefCell::new(None),
            cursor: RefCell::new(None),
            notify: ModelNotify::default(),
        }
    }
}

impl<T: Resource> ResourceList<T> {
    pub fn update(&self, change: impl FnOnce(&mut Collection<T>, &mut Vec<Op>)) {
        let mut ops = Vec::new();
        change(&mut self.collection.borrow_mut(), &mut ops);
        if !ops.is_empty() {
            self.refresh();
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

    pub fn count_where(&self, predicate: impl Fn(&T) -> bool) -> usize {
        self.collection
            .borrow()
            .items()
            .iter()
            .filter(|item| predicate(item))
            .count()
    }

    pub fn show_all(&self) -> bool {
        self.query.borrow().show_all
    }

    pub fn sort(&self) -> Sort<T::Column> {
        self.query.borrow().sort
    }

    pub fn set_filter(&self, filter: &Filter) {
        self.query.borrow_mut().set_filter(filter);
        self.refresh();
    }

    pub fn sort_by(&self, column: usize) {
        let Some(column) = T::Column::from_index(column) else {
            return;
        };
        self.query.borrow_mut().sort_by(column);
        self.refresh();
    }

    /// The keys of the selected rows, in display order.
    pub fn selected(&self) -> Vec<String> {
        self.selected_items()
            .iter()
            .map(|item| item.key().to_owned())
            .collect()
    }

    pub fn selected_items(&self) -> Vec<T> {
        let selected = self.selected.borrow();
        self.shown
            .borrow()
            .iter()
            .filter_map(Shown::item)
            .filter(|item| selected.contains(item.key()))
            .cloned()
            .collect()
    }

    pub fn cursor_item(&self) -> Option<T> {
        let cursor = self.cursor.borrow();
        let key = cursor.as_deref()?;
        self.shown
            .borrow()
            .iter()
            .filter_map(Shown::item)
            .find(|item| item.key() == key)
            .cloned()
    }

    pub fn cursor_row(&self) -> Option<usize> {
        let cursor = self.cursor.borrow();
        let key = cursor.as_deref()?;
        self.shown.borrow().iter().position(|e| e.key() == key)
    }

    /// A pointer click: a group header toggles, an item is selected; Ctrl toggles one row,
    /// Shift extends from the anchor.
    pub fn click(&self, row: usize, ctrl: bool, shift: bool) {
        let group = self.shown.borrow().get(row).map(|entry| {
            (
                entry.key().to_owned(),
                entry.group_name().map(ToOwned::to_owned),
            )
        });
        match group {
            Some((key, Some(name))) => {
                *self.cursor.borrow_mut() = Some(key);
                self.toggle_group(&name);
            }
            Some((_, None)) => self.select_to(row, ctrl, shift),
            None => {}
        }
    }

    /// Keyboard navigation; returns the row to scroll into view.
    pub fn navigate(&self, nav: Nav, shift: bool) -> Option<usize> {
        let len = self.shown.borrow().len();
        if len == 0 {
            return None;
        }
        let last = len - 1;
        let target = match (self.cursor_row(), nav) {
            (_, Nav::Home) => 0,
            (_, Nav::End) => last,
            (None, _) => 0,
            (Some(at), Nav::Up) => at.saturating_sub(1),
            (Some(at), Nav::Down) => (at + 1).min(last),
            (Some(at), Nav::PageUp) => at.saturating_sub(PAGE_ROWS),
            (Some(at), Nav::PageDown) => (at + PAGE_ROWS).min(last),
        };
        let is_item = self
            .shown
            .borrow()
            .get(target)
            .is_some_and(|entry| entry.item().is_some());
        if is_item {
            self.select_to(target, false, shift);
        } else {
            *self.cursor.borrow_mut() = self.shown.borrow().get(target).map(|e| e.key().to_owned());
            if !shift {
                self.set_selection(HashSet::new());
            }
        }
        Some(target)
    }

    /// Enter on the cursor row: toggles a group header. Returns the item under the cursor.
    pub fn activate(&self) -> Option<T> {
        let row = self.cursor_row()?;
        let group = self
            .shown
            .borrow()
            .get(row)?
            .group_name()
            .map(ToOwned::to_owned);
        match group {
            Some(name) => {
                self.toggle_group(&name);
                None
            }
            None => self.cursor_item(),
        }
    }

    /// Selects only the item with this key and puts the cursor on it; returns its row.
    pub fn select_key(&self, key: &str) -> Option<usize> {
        let row = self
            .shown
            .borrow()
            .iter()
            .position(|entry| entry.item().is_some_and(|item| item.key() == key))?;
        self.select_to(row, false, false);
        Some(row)
    }

    /// The item shown at `row`, or `None` for a group header.
    pub fn item_at(&self, row: usize) -> Option<T> {
        self.shown.borrow().get(row).and_then(Shown::item).cloned()
    }

    /// The group whose header is shown at `row`.
    pub fn group_at(&self, row: usize) -> Option<String> {
        self.shown
            .borrow()
            .get(row)
            .and_then(Shown::group_name)
            .map(ToOwned::to_owned)
    }

    pub fn select_all(&self) {
        let all = self
            .shown
            .borrow()
            .iter()
            .filter_map(Shown::item)
            .map(|item| item.key().to_owned())
            .collect();
        self.set_selection(all);
    }

    pub fn clear_selection(&self) {
        self.set_selection(HashSet::new());
        *self.anchor.borrow_mut() = None;
    }

    pub fn toggle_group(&self, name: &str) {
        {
            let mut collapsed = self.collapsed.borrow_mut();
            if !collapsed.remove(name) {
                collapsed.insert(name.to_owned());
            }
        }
        self.refresh();
    }

    fn select_to(&self, row: usize, ctrl: bool, shift: bool) {
        let next = {
            let shown = self.shown.borrow();
            let Some(target) = shown.get(row).and_then(Shown::item) else {
                return;
            };
            let anchor = self
                .anchor
                .borrow()
                .as_deref()
                .and_then(|key| shown.iter().position(|e| e.key() == key));
            let range = match (anchor, shift) {
                (Some(anchor), true) => anchor.min(row)..=anchor.max(row),
                _ => row..=row,
            };
            let mut next = if ctrl {
                self.selected.borrow().clone()
            } else {
                HashSet::new()
            };
            for item in shown[range].iter().filter_map(Shown::item) {
                let key = item.key();
                if ctrl && !shift && next.contains(key) {
                    next.remove(key);
                } else {
                    next.insert(key.to_owned());
                }
            }
            if !shift || anchor.is_none() {
                *self.anchor.borrow_mut() = Some(target.key().to_owned());
            }
            *self.cursor.borrow_mut() = Some(target.key().to_owned());
            next
        };
        self.set_selection(next);
    }

    fn set_selection(&self, next: HashSet<String>) {
        let before = self.selected.replace(next);
        let changed: Vec<usize> = {
            let selected = self.selected.borrow();
            self.shown
                .borrow()
                .iter()
                .enumerate()
                .filter_map(|(at, entry)| entry.item().map(|item| (at, item.key())))
                .filter(|(_, key)| before.contains(*key) != selected.contains(*key))
                .map(|(at, _)| at)
                .collect()
        };
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    fn build(&self) -> Vec<Shown<T>> {
        let query = self.query.borrow();
        let collection = self.collection.borrow();
        let mut items: Vec<&T> = collection
            .items()
            .iter()
            .filter(|item| query.show_all || !item.hidden_by_default())
            .filter(|item| query.needle.is_empty() || item.matches(&query.needle))
            .collect();
        let sort = query.sort;
        items.sort_by(|a, b| {
            sort.apply(a.compare_by(b, sort.column))
                .then_with(|| a.order(b))
        });
        if !query.grouped {
            return items.into_iter().cloned().map(Shown::Item).collect();
        }

        let mut groups: BTreeMap<(String, &str), Vec<&T>> = BTreeMap::new();
        let mut loose = Vec::new();
        for item in items {
            match item.group() {
                Some(name) => groups
                    .entry((name.to_lowercase(), name))
                    .or_default()
                    .push(item),
                None => loose.push(item),
            }
        }
        let collapsed = self.collapsed.borrow();
        let mut shown = Vec::new();
        for ((_, name), members) in groups {
            let expanded = !collapsed.contains(name);
            match T::group_row(name, &members, expanded) {
                Some(row) => {
                    shown.push(Shown::Group {
                        key: format!("{GROUP_PREFIX}{name}"),
                        row,
                    });
                    if expanded {
                        shown.extend(members.into_iter().cloned().map(Shown::Item));
                    }
                }
                None => shown.extend(members.into_iter().cloned().map(Shown::Item)),
            }
        }
        shown.extend(loose.into_iter().cloned().map(Shown::Item));
        shown
    }

    fn refresh(&self) {
        let next = self.build();
        let ops = diff(&self.shown.borrow(), &next);
        let keys: HashSet<&str> = next.iter().map(Entry::key).collect();
        self.selected
            .borrow_mut()
            .retain(|key| keys.contains(key.as_str()));
        for slot in [&self.anchor, &self.cursor] {
            let mut slot = slot.borrow_mut();
            if slot.as_deref().is_some_and(|key| !keys.contains(key)) {
                *slot = None;
            }
        }
        *self.shown.borrow_mut() = next;
        for op in ops {
            match op {
                Op::Changed(row) => self.notify.row_changed(row),
                Op::Added(row) => self.notify.row_added(row, 1),
                Op::Removed(row) => self.notify.row_removed(row, 1),
                Op::Reset => self.notify.reset(),
            }
        }
    }
}

impl<T: Resource> Model for ResourceList<T> {
    type Data = T::Row;

    fn row_count(&self) -> usize {
        self.shown.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<T::Row> {
        let shown = self.shown.borrow();
        match shown.get(row)? {
            Shown::Group { row, .. } => Some(row.clone()),
            Shown::Item(item) => Some(item.row(self.selected.borrow().contains(item.key()))),
        }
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

    #[derive(Debug, Clone, PartialEq)]
    struct Item {
        key: &'static str,
        group: Option<&'static str>,
        size: u32,
        hidden: bool,
    }

    impl Keyed for Item {
        fn key(&self) -> &str {
            self.key
        }

        fn order(&self, other: &Self) -> Ordering {
            self.key.cmp(other.key)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    enum ItemColumn {
        #[default]
        Key,
        Size,
    }

    impl Column for ItemColumn {
        fn from_index(index: usize) -> Option<Self> {
            [Self::Key, Self::Size].get(index).copied()
        }

        fn index(self) -> usize {
            self as usize
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Row {
        Item(String, bool),
        Group(String, usize, bool),
    }

    impl Resource for Item {
        type Row = Row;
        type Column = ItemColumn;
        const SHOW_ALL_BY_DEFAULT: bool = false;

        fn row(&self, selected: bool) -> Row {
            Row::Item(self.key.to_owned(), selected)
        }

        fn matches(&self, needle: &str) -> bool {
            self.key.contains(needle)
        }

        fn compare_by(&self, other: &Self, column: ItemColumn) -> Ordering {
            match column {
                ItemColumn::Key => self.key.cmp(other.key),
                ItemColumn::Size => self.size.cmp(&other.size),
            }
        }

        fn hidden_by_default(&self) -> bool {
            self.hidden
        }

        fn group(&self) -> Option<&str> {
            self.group
        }

        fn group_row(name: &str, members: &[&Self], expanded: bool) -> Option<Row> {
            Some(Row::Group(name.to_owned(), members.len(), expanded))
        }
    }

    fn item(key: &'static str, size: u32) -> Item {
        Item {
            key,
            group: None,
            size,
            hidden: false,
        }
    }

    fn list(items: Vec<Item>) -> ResourceList<Item> {
        let list = ResourceList::default();
        list.update(|c, ops| c.replace(items, ops));
        list
    }

    fn rows(list: &ResourceList<Item>) -> Vec<Row> {
        (0..list.row_count())
            .map(|i| list.row_data(i).unwrap())
            .collect()
    }

    fn keys(list: &ResourceList<Item>) -> Vec<String> {
        rows(list)
            .into_iter()
            .map(|row| match row {
                Row::Item(key, _) => key,
                Row::Group(name, ..) => format!("[{name}]"),
            })
            .collect()
    }

    #[test]
    fn click_selects_ctrl_toggles_shift_extends() {
        let list = list(vec![item("a", 0), item("b", 0), item("c", 0), item("d", 0)]);
        list.click(1, false, false);
        assert_eq!(list.selected(), ["b"]);
        list.click(3, false, true);
        assert_eq!(list.selected(), ["b", "c", "d"]);
        list.click(2, true, false);
        assert_eq!(list.selected(), ["b", "d"]);
        list.click(0, false, false);
        assert_eq!(list.selected(), ["a"]);
        assert_eq!(list.row_data(0), Some(Row::Item("a".to_owned(), true)));
        assert_eq!(list.row_data(1), Some(Row::Item("b".to_owned(), false)));
    }

    #[test]
    fn selection_follows_keys_and_drops_removed_items() {
        let list = list(vec![item("b", 0), item("c", 0)]);
        list.click(1, false, false);
        list.update(|c, ops| c.upsert(item("a", 0), ops));
        assert_eq!(list.selected(), ["c"]);
        assert_eq!(list.row_data(2), Some(Row::Item("c".to_owned(), true)));
        list.update(|c, ops| {
            c.remove("c", ops);
        });
        assert!(list.selected().is_empty());
    }

    #[test]
    fn sorting_reorders_rows_and_keeps_the_selection() {
        let list = list(vec![item("a", 3), item("b", 1), item("c", 2)]);
        list.click(0, false, false);
        list.sort_by(ItemColumn::Size.index());
        assert_eq!(keys(&list), ["b", "c", "a"]);
        assert_eq!(list.selected(), ["a"]);
        assert_eq!(list.cursor_row(), Some(2));
        list.sort_by(ItemColumn::Size.index());
        assert_eq!(keys(&list), ["a", "c", "b"]);
        assert!(!list.sort().ascending);
        list.sort_by(99);
        assert_eq!(keys(&list), ["a", "c", "b"], "unknown columns are ignored");
    }

    #[test]
    fn filters_hide_rows_and_drop_them_from_the_selection() {
        let mut hidden = item("old", 0);
        hidden.hidden = true;
        let list = list(vec![
            item("web-1", 0),
            item("web-2", 0),
            item("db", 0),
            hidden,
        ]);
        assert_eq!(keys(&list), ["db", "web-1", "web-2"]);
        list.select_all();
        assert_eq!(list.selected().len(), 3);

        list.set_filter(&Filter {
            search: "WEB".to_owned(),
            show_all: false,
            grouped: false,
        });
        assert_eq!(keys(&list), ["web-1", "web-2"]);
        assert_eq!(list.selected(), ["web-1", "web-2"]);

        list.set_filter(&Filter {
            search: String::new(),
            show_all: true,
            grouped: false,
        });
        assert_eq!(keys(&list), ["db", "old", "web-1", "web-2"]);
        assert_eq!(list.len(), 4);
    }

    #[test]
    fn groups_collapse_and_keep_loose_items_last() {
        let grouped = |key, group| Item {
            group: Some(group),
            ..item(key, 0)
        };
        let list = list(vec![
            item("loose", 0),
            grouped("shop-web", "shop"),
            grouped("shop-db", "shop"),
            grouped("blog-web", "Blog"),
        ]);
        list.set_filter(&Filter {
            search: String::new(),
            show_all: true,
            grouped: true,
        });
        assert_eq!(
            keys(&list),
            [
                "[Blog]", "blog-web", "[shop]", "shop-db", "shop-web", "loose"
            ],
        );
        assert_eq!(
            list.row_data(2),
            Some(Row::Group("shop".to_owned(), 2, true)),
        );

        list.click(2, false, false);
        assert!(list.selected().is_empty(), "a header click selects nothing");
        assert_eq!(keys(&list), ["[Blog]", "blog-web", "[shop]", "loose"]);
        assert_eq!(
            list.row_data(2),
            Some(Row::Group("shop".to_owned(), 2, false)),
        );

        list.select_all();
        assert_eq!(list.selected(), ["blog-web", "loose"]);
        assert_eq!(list.navigate(Nav::Up, false), Some(1));
        assert_eq!(list.selected(), ["blog-web"]);
        assert_eq!(list.navigate(Nav::Down, false), Some(2));
        assert!(list.activate().is_none(), "Enter on a header expands it");
        assert_eq!(keys(&list).len(), 6);
    }

    #[test]
    fn keyboard_moves_the_cursor_and_extends_with_shift() {
        let list = list(
            (0..30)
                .map(|i| item(Box::leak(format!("k{i:02}").into_boxed_str()), 0))
                .collect(),
        );
        assert_eq!(list.navigate(Nav::Down, false), Some(0));
        assert_eq!(list.selected(), ["k00"]);
        assert_eq!(list.navigate(Nav::Down, true), Some(1));
        assert_eq!(list.navigate(Nav::Down, true), Some(2));
        assert_eq!(list.selected(), ["k00", "k01", "k02"]);
        assert_eq!(list.navigate(Nav::PageDown, false), Some(12));
        assert_eq!(list.selected(), ["k12"]);
        assert_eq!(list.navigate(Nav::End, false), Some(29));
        assert_eq!(list.navigate(Nav::Down, false), Some(29));
        assert_eq!(list.navigate(Nav::Home, true), Some(0));
        assert_eq!(list.selected().len(), 30);
        assert_eq!(list.activate().map(|i| i.key), Some("k00"));
        list.clear_selection();
        assert!(list.selected().is_empty());
    }
}

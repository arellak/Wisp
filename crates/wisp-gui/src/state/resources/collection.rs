use std::{cmp::Ordering, collections::HashSet};

pub trait Keyed: Clone + PartialEq {
    fn key(&self) -> &str;
    fn order(&self, other: &Self) -> Ordering;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Changed(usize),
    Added(usize),
    Removed(usize),
    Reset,
}

/// Items kept sorted by [`Keyed::order`]; each mutation reports the row operations a view needs.
#[derive(Debug, Clone)]
pub struct Collection<T> {
    items: Vec<T>,
}

impl<T> Default for Collection<T> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

impl<T: Keyed> Collection<T> {
    pub fn items(&self) -> &[T] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn position(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|item| item.key() == key)
    }

    pub fn get(&self, key: &str) -> Option<&T> {
        self.position(key).map(|i| &self.items[i])
    }

    pub fn upsert(&mut self, item: T, ops: &mut Vec<Op>) {
        let Some(at) = self.position(item.key()) else {
            let at = self.insertion_point(&item);
            self.items.insert(at, item);
            ops.push(Op::Added(at));
            return;
        };
        if self.items[at] == item {
            return;
        }
        if self.fits_at(at, &item) {
            self.items[at] = item;
            ops.push(Op::Changed(at));
            return;
        }
        self.items.remove(at);
        ops.push(Op::Removed(at));
        let to = self.insertion_point(&item);
        self.items.insert(to, item);
        ops.push(Op::Added(to));
    }

    pub fn remove(&mut self, key: &str, ops: &mut Vec<Op>) -> bool {
        match self.position(key) {
            Some(at) => {
                self.items.remove(at);
                ops.push(Op::Removed(at));
                true
            }
            None => false,
        }
    }

    /// Replaces every item, reporting single-row operations unless the list was or becomes empty.
    pub fn replace(&mut self, mut items: Vec<T>, ops: &mut Vec<Op>) {
        if self.items.is_empty() || items.is_empty() {
            items.sort_by(T::order);
            let changed = self.items != items;
            self.items = items;
            if changed {
                ops.push(Op::Reset);
            }
            return;
        }
        let keep: HashSet<&str> = items.iter().map(Keyed::key).collect();
        let mut at = self.items.len();
        while at > 0 {
            at -= 1;
            if !keep.contains(self.items[at].key()) {
                self.items.remove(at);
                ops.push(Op::Removed(at));
            }
        }
        for item in items {
            self.upsert(item, ops);
        }
    }

    pub fn clear(&mut self, ops: &mut Vec<Op>) {
        if !self.items.is_empty() {
            self.items.clear();
            ops.push(Op::Reset);
        }
    }

    fn insertion_point(&self, item: &T) -> usize {
        self.items
            .partition_point(|other| other.order(item) != Ordering::Greater)
    }

    fn fits_at(&self, at: usize, item: &T) -> bool {
        let after_previous = at == 0 || self.items[at - 1].order(item) != Ordering::Greater;
        let before_next = self
            .items
            .get(at + 1)
            .is_none_or(|next| item.order(next) != Ordering::Greater);
        after_previous && before_next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Item {
        id: &'static str,
        name: &'static str,
        value: u32,
    }

    impl Keyed for Item {
        fn key(&self) -> &str {
            self.id
        }

        fn order(&self, other: &Self) -> Ordering {
            self.name
                .cmp(other.name)
                .then_with(|| self.id.cmp(other.id))
        }
    }

    fn item(id: &'static str, name: &'static str, value: u32) -> Item {
        Item { id, name, value }
    }

    fn names(collection: &Collection<Item>) -> Vec<&str> {
        collection.items().iter().map(|i| i.name).collect()
    }

    #[test]
    fn upsert_keeps_order_and_reports_single_rows() {
        let mut c = Collection::default();
        let mut ops = Vec::new();
        c.upsert(item("1", "b", 0), &mut ops);
        c.upsert(item("2", "a", 0), &mut ops);
        c.upsert(item("3", "c", 0), &mut ops);
        assert_eq!(names(&c), ["a", "b", "c"]);
        assert_eq!(ops, [Op::Added(0), Op::Added(0), Op::Added(2)]);

        ops.clear();
        c.upsert(item("1", "b", 7), &mut ops);
        assert_eq!(ops, [Op::Changed(1)]);

        ops.clear();
        c.upsert(item("1", "b", 7), &mut ops);
        assert!(ops.is_empty(), "an unchanged item is not reported");

        ops.clear();
        c.upsert(item("2", "d", 0), &mut ops);
        assert_eq!(names(&c), ["b", "c", "d"]);
        assert_eq!(ops, [Op::Removed(0), Op::Added(2)]);
    }

    #[test]
    fn replace_reports_differences_only() {
        let mut c = Collection::default();
        let mut ops = Vec::new();
        c.replace(
            vec![item("1", "a", 0), item("2", "b", 0), item("3", "c", 0)],
            &mut ops,
        );
        assert_eq!(ops, [Op::Reset]);

        ops.clear();
        c.replace(
            vec![item("3", "c", 1), item("1", "a", 0), item("4", "d", 0)],
            &mut ops,
        );
        assert_eq!(names(&c), ["a", "c", "d"]);
        assert_eq!(ops, [Op::Removed(1), Op::Changed(1), Op::Added(2)]);

        ops.clear();
        c.replace(Vec::new(), &mut ops);
        assert_eq!(ops, [Op::Reset]);
        assert!(c.is_empty());
    }

    #[test]
    fn remove_reports_the_row() {
        let mut c = Collection::default();
        let mut ops = Vec::new();
        c.replace(vec![item("1", "a", 0), item("2", "b", 0)], &mut ops);
        ops.clear();
        assert!(c.remove("2", &mut ops));
        assert!(!c.remove("2", &mut ops));
        assert_eq!(ops, [Op::Removed(1)]);
    }
}

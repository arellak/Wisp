use std::collections::{HashMap, HashSet};

use super::collection::Op;

/// Above this many single-row operations a view is cheaper to reset than to patch.
pub const MAX_OPS: usize = 64;

pub trait Entry {
    fn key(&self) -> &str;
    fn same(&self, other: &Self) -> bool;
}

/// The row operations that turn `old` into `new`, in the order a view applies them: removals
/// from the back, then insertions, moves and changes from the front. Falls back to a single
/// [`Op::Reset`] when the lists share nothing or the patch would be large (a new sort order or
/// a search that hides most rows).
pub fn diff<E: Entry>(old: &[E], new: &[E]) -> Vec<Op> {
    if old.is_empty() && new.is_empty() {
        return Vec::new();
    }
    if old.is_empty() || new.is_empty() {
        return vec![Op::Reset];
    }
    let wanted: HashSet<&str> = new.iter().map(Entry::key).collect();
    let before: HashMap<&str, &E> = old.iter().map(|entry| (entry.key(), entry)).collect();
    let mut current: Vec<&str> = old.iter().map(Entry::key).collect();
    let mut ops = Vec::new();

    for at in (0..current.len()).rev() {
        if !wanted.contains(current[at]) {
            current.remove(at);
            ops.push(Op::Removed(at));
        }
    }
    if ops.len() > MAX_OPS {
        return vec![Op::Reset];
    }
    for (at, entry) in new.iter().enumerate() {
        let key = entry.key();
        if current.get(at) == Some(&key) {
            if before.get(key).is_some_and(|old| !old.same(entry)) {
                ops.push(Op::Changed(at));
            }
            continue;
        }
        if let Some(from) = current[at..].iter().position(|k| *k == key) {
            current.remove(at + from);
            ops.push(Op::Removed(at + from));
        }
        current.insert(at, key);
        ops.push(Op::Added(at));
        if ops.len() > MAX_OPS {
            return vec![Op::Reset];
        }
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct Row(&'static str, u32);

    impl Entry for Row {
        fn key(&self) -> &str {
            self.0
        }

        fn same(&self, other: &Self) -> bool {
            self == other
        }
    }

    fn rows(keys: &str) -> Vec<Row> {
        keys.split_whitespace()
            .map(|k| Row(Box::leak(k.to_owned().into_boxed_str()), 0))
            .collect()
    }

    /// Applies `ops` to the keys of `old` like a Slint repeater would, taking added rows from `new`.
    fn replay(old: &[Row], new: &[Row], ops: &[Op]) -> Vec<Row> {
        let mut rows = old.to_vec();
        for op in ops {
            match *op {
                Op::Removed(at) => {
                    rows.remove(at);
                }
                Op::Added(at) => rows.insert(at, new[at].clone()),
                Op::Changed(at) => rows[at] = new[at].clone(),
                Op::Reset => rows = new.to_vec(),
            }
        }
        rows
    }

    #[test]
    fn unchanged_lists_need_nothing() {
        let old = rows("a b c");
        assert!(diff(&old, &old).is_empty());
        assert!(diff::<Row>(&[], &[]).is_empty());
    }

    #[test]
    fn single_changes_stay_single_rows() {
        let old = rows("a b c d");
        let mut new = rows("a c d e");
        new[1].1 = 7;
        let ops = diff(&old, &new);
        assert_eq!(ops, [Op::Removed(1), Op::Changed(1), Op::Added(3)]);
        assert_eq!(replay(&old, &new, &ops), new);
    }

    #[test]
    fn a_moved_row_is_removed_and_added() {
        let old = rows("a b c d");
        let new = rows("b c a d");
        let ops = diff(&old, &new);
        assert_eq!(replay(&old, &new, &ops), new);
        assert!(ops.len() <= 4, "{ops:?}");
    }

    #[test]
    fn large_patches_become_a_reset() {
        let old: Vec<Row> = (0..200)
            .map(|i| Row(Box::leak(format!("k{i:03}").into_boxed_str()), 0))
            .collect();
        let mut new = old.clone();
        new.reverse();
        assert_eq!(diff(&old, &new), [Op::Reset]);
        assert_eq!(diff(&old, &old[..10]), [Op::Reset]);
        assert_eq!(diff(&[], &old), [Op::Reset]);
    }
}

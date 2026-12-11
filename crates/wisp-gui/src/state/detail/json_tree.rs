use std::collections::HashSet;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonKind {
    Object,
    Array,
    Text,
    Number,
    Boolean,
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRow {
    pub depth: usize,
    pub key: String,
    pub value: String,
    pub kind: JsonKind,
    pub expanded: bool,
    /// JSON pointer of the node, e.g. `/State/Status`.
    pub path: String,
}

impl JsonRow {
    pub fn expandable(&self) -> bool {
        matches!(self.kind, JsonKind::Object | JsonKind::Array) && !self.value.ends_with(" 0 items")
    }
}

/// A collapsible view of a JSON document, flattened into the rows that are visible. Containers
/// start collapsed below the top level, so `docker inspect` fits on one screen.
#[derive(Debug, Clone, Default)]
pub struct JsonTree {
    root: Value,
    expanded: HashSet<String>,
    rows: Vec<JsonRow>,
}

fn escape_pointer(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn summary(value: &Value) -> (JsonKind, String) {
    match value {
        Value::Object(map) => (
            JsonKind::Object,
            format!("{{\u{2026}}} {} {}", map.len(), plural(map.len(), "key")),
        ),
        Value::Array(items) => (
            JsonKind::Array,
            format!("[\u{2026}] {} {}", items.len(), plural(items.len(), "item")),
        ),
        Value::String(text) => (JsonKind::Text, Value::String(text.clone()).to_string()),
        Value::Number(number) => (JsonKind::Number, number.to_string()),
        Value::Bool(flag) => (JsonKind::Boolean, flag.to_string()),
        Value::Null => (JsonKind::Null, "null".to_owned()),
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        noun.to_owned()
    } else {
        format!("{noun}s")
    }
}

impl JsonTree {
    pub fn new(root: Value) -> Self {
        let mut tree = Self {
            root,
            expanded: HashSet::from([String::new()]),
            rows: Vec::new(),
        };
        tree.rebuild();
        tree
    }

    /// Shows a newer version of the document, keeping the nodes the user expanded.
    pub fn replace(&mut self, root: Value) {
        self.root = root;
        self.expanded.insert(String::new());
        self.rebuild();
    }

    pub fn rows(&self) -> &[JsonRow] {
        &self.rows
    }

    pub fn pretty(&self) -> String {
        serde_json::to_string_pretty(&self.root).unwrap_or_default()
    }

    /// Expands or collapses the node in `row`; returns whether the rows changed.
    pub fn toggle(&mut self, row: usize) -> bool {
        let Some(row) = self.rows.get(row) else {
            return false;
        };
        if !row.expandable() {
            return false;
        }
        let path = row.path.clone();
        if !self.expanded.remove(&path) {
            self.expanded.insert(path);
        }
        self.rebuild();
        true
    }

    fn rebuild(&mut self) {
        let mut rows = Vec::new();
        if self.expanded.contains("") {
            self.children(&self.root, "", 0, &mut rows);
        }
        self.rows = rows;
    }

    fn children(&self, value: &Value, path: &str, depth: usize, rows: &mut Vec<JsonRow>) {
        let entries: Vec<(String, &Value)> = match value {
            Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v)).collect(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v))
                .collect(),
            _ => return,
        };
        for (key, child) in entries {
            let child_path = format!("{path}/{}", escape_pointer(&key));
            let (kind, value) = summary(child);
            let expanded = self.expanded.contains(&child_path);
            rows.push(JsonRow {
                depth,
                key,
                value: if expanded { String::new() } else { value },
                kind,
                expanded,
                path: child_path.clone(),
            });
            if expanded {
                self.children(child, &child_path, depth + 1, rows);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn keys(tree: &JsonTree) -> Vec<String> {
        tree.rows()
            .iter()
            .map(|row| format!("{}{}={}", "  ".repeat(row.depth), row.key, row.value))
            .collect()
    }

    #[test]
    fn starts_with_the_top_level_and_expands_on_toggle() {
        let mut tree = JsonTree::new(json!({
            "Args": [],
            "Id": "abc",
            "State": {"OOMKilled": false, "Pid": 42, "Status": "running"},
            "a/b": {"x": null},
        }));
        assert_eq!(
            keys(&tree),
            [
                "Args=[\u{2026}] 0 items",
                "Id=\"abc\"",
                "State={\u{2026}} 3 keys",
                "a/b={\u{2026}} 1 key",
            ],
        );
        assert!(!tree.toggle(0), "an empty array has nothing to show");
        assert!(!tree.toggle(1), "a string has no children");
        assert!(tree.toggle(2));
        assert_eq!(
            keys(&tree),
            [
                "Args=[\u{2026}] 0 items",
                "Id=\"abc\"",
                "State=",
                "  OOMKilled=false",
                "  Pid=42",
                "  Status=\"running\"",
                "a/b={\u{2026}} 1 key",
            ],
        );
        assert_eq!(tree.rows()[6].path, "/a~1b");
        assert!(tree.toggle(6));
        assert_eq!(tree.rows()[7].path, "/a~1b/x");
        tree.replace(json!({"State": {"Status": "exited"}, "a/b": {"x": 1}}));
        assert_eq!(
            keys(&tree),
            ["State=", "  Status=\"exited\"", "a/b=", "  x=1"],
            "expanded nodes stay expanded",
        );
        assert!(tree.toggle(0));
        assert_eq!(tree.rows().len(), 3);
        assert!(tree.pretty().contains("\"Status\": \"exited\""));
    }
}

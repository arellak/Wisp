//! What rustfmt leaves alone: a macro call whose arguments span several lines and end on a line
//! of their own, like `assert_eq!(\n    a,\n    b\n)`, needs a comma after the last argument
//! (CONTRIBUTING.md, GH-93). `cargo xtask commas --fix` adds the missing ones.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail};

use crate::util::workspace_root;

const ROOTS: [&str; 2] = ["crates", "xtask"];
/// Macros whose single argument takes no comma: the `windows` crate's string literals.
const NO_COMMA: [&str; 3] = ["w", "s", "h"];

#[derive(clap::Args)]
pub struct CommasArgs {
    /// Add the missing commas instead of listing them
    #[arg(long)]
    fix: bool,
}

/// Where a comma is missing: after the byte at `after`, in the macro call that closes on `line`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Missing {
    pub line: usize,
    pub after: usize,
}

pub fn check() -> anyhow::Result<()> {
    run(CommasArgs { fix: false })
}

pub fn run(args: CommasArgs) -> anyhow::Result<()> {
    let root = workspace_root();
    let mut found = 0;
    for path in rust_files(&root)? {
        let source =
            fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        let missing = missing_commas(&source);
        if missing.is_empty() {
            continue;
        }
        found += missing.len();
        let shown = path.strip_prefix(&root).unwrap_or(&path).display();
        if args.fix {
            fs::write(&path, add_commas(&source, &missing))
                .with_context(|| format!("cannot write {}", path.display()))?;
            println!("{shown}: added {} commas", missing.len());
        } else {
            for m in &missing {
                println!(
                    "{shown}:{}: missing trailing comma in a multi-line macro call",
                    m.line,
                );
            }
        }
    }
    if found > 0 && !args.fix {
        bail!(
            "{found} multi-line macro calls lack a trailing comma; run `cargo xtask commas --fix`",
        );
    }
    Ok(())
}

fn rust_files(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut dirs: Vec<PathBuf> = ROOTS.iter().map(|dir| root.join(dir)).collect();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("cannot list {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                if path.file_name().is_none_or(|name| name != "target") {
                    dirs.push(path);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

pub fn add_commas(source: &str, missing: &[Missing]) -> String {
    let mut out = String::with_capacity(source.len() + missing.len());
    let mut from = 0;
    for m in missing {
        out.push_str(&source[from..=m.after]);
        out.push(',');
        from = m.after + 1;
    }
    out.push_str(&source[from..]);
    out
}

struct Open {
    macro_call: bool,
    line: usize,
}

/// Scans Rust source token by token: strings, raw strings, char literals and comments are
/// skipped, so text inside them never counts.
pub fn missing_commas(source: &str) -> Vec<Missing> {
    let bytes = source.as_bytes();
    let mut missing = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    let mut line = 1;
    let mut last: Option<usize> = None;
    let mut first_on_line = true;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\n' => {
                line += 1;
                first_on_line = true;
                i += 1;
                continue;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 0;
                while i < bytes.len() {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        if bytes[i] == b'\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                }
                continue;
            }
            _ => {}
        }
        if let Some(end) = raw_string_end(bytes, i) {
            line += bytes[i..end].iter().filter(|&&c| c == b'\n').count();
            i = end;
        } else if b == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'\n') {
                    line += 1;
                }
                i += 1;
            }
            i += 1;
        } else if b == b'\'' {
            i = char_literal_end(source, i).unwrap_or(i + 1);
        } else {
            match b {
                b'(' | b'[' | b'{' => open.push(Open {
                    macro_call: b == b'('
                        && macro_name(bytes, i).is_some_and(|name| !NO_COMMA.contains(&name)),
                    line,
                }),
                b')' | b']' | b'}' => {
                    if let Some(group) = open.pop()
                        && group.macro_call
                        && first_on_line
                        && group.line < line
                        && let Some(after) = last
                        && !matches!(bytes[after], b',' | b'(')
                    {
                        missing.push(Missing { line, after });
                    }
                }
                _ => {}
            }
            i += 1;
        }
        last = Some(i - 1);
        first_on_line = false;
    }
    missing
}

/// The name of the macro whose `(` is at `paren`, as in `name!(`.
fn macro_name(bytes: &[u8], paren: usize) -> Option<&str> {
    let bang = paren.checked_sub(1).filter(|&bang| bytes[bang] == b'!')?;
    let start = bytes[..bang]
        .iter()
        .rposition(|&b| !is_ident(b))
        .map_or(0, |at| at + 1);
    (start < bang)
        .then(|| std::str::from_utf8(&bytes[start..bang]).ok())
        .flatten()
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The end of `r"…"`, `r#"…"#`, `br"…"` or `cr"…"` starting at `i`.
fn raw_string_end(bytes: &[u8], i: usize) -> Option<usize> {
    let prefix = match bytes[i] {
        b'r' => 1,
        b'b' | b'c' if bytes.get(i + 1) == Some(&b'r') => 2,
        _ => return None,
    };
    if i > 0 && is_ident(bytes[i - 1]) {
        return None;
    }
    let hashes = bytes[i + prefix..]
        .iter()
        .take_while(|&&c| c == b'#')
        .count();
    let quote = i + prefix + hashes;
    if bytes.get(quote) != Some(&b'"') {
        return None;
    }
    let mut j = quote + 1;
    while j < bytes.len() {
        if bytes[j] == b'"'
            && bytes[j + 1..]
                .iter()
                .take(hashes)
                .filter(|&&c| c == b'#')
                .count()
                == hashes
        {
            return Some(j + 1 + hashes);
        }
        j += 1;
    }
    Some(bytes.len())
}

/// `'a'`, `'\n'`, `'\''` or `'é'`; `None` for a lifetime or label.
fn char_literal_end(source: &str, i: usize) -> Option<usize> {
    let rest = &source[i + 1..];
    if let Some(escaped) = rest.strip_prefix('\\') {
        let close = escaped.get(1..)?.find('\'')?;
        return Some(i + 3 + close + 1);
    }
    let c = rest.chars().next()?;
    (rest[c.len_utf8()..].starts_with('\'')).then(|| i + 1 + c.len_utf8() + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(source: &str) -> Vec<usize> {
        missing_commas(source).iter().map(|m| m.line).collect()
    }

    #[test]
    fn finds_a_multi_line_macro_call_without_a_trailing_comma() {
        let source = "fn f() {\n    assert_eq!(\n        a,\n        b\n    );\n}\n";
        assert_eq!(lines(source), [5]);
        let fixed = add_commas(source, &missing_commas(source));
        assert_eq!(
            fixed,
            "fn f() {\n    assert_eq!(\n        a,\n        b,\n    );\n}\n",
        );
        assert!(missing_commas(&fixed).is_empty());
    }

    #[test]
    fn leaves_correct_and_other_calls_alone() {
        for source in [
            "assert_eq!(a, b);",
            "assert_eq!(\n    a,\n    b,\n);",
            "call(\n    a,\n    b\n);",
            "let v = vec![\n    1,\n    2\n];",
            "if !(\n    a && b\n) {}",
            "json!({\n    \"a\": 1\n})",
            "matches!(x, Y {\n    z\n})",
            "foo!(\n    // only a comment\n);",
            "assert!(\n    x, // why\n);",
            "x!(\n);",
            "let key = w!(\n    r\"SOFTWARE\\Microsoft\"\n);",
        ] {
            assert!(lines(source).is_empty(), "{source}");
        }
    }

    #[test]
    fn nested_calls_are_checked_each() {
        let source = "assert!(matches!(\n    x,\n    Y\n));";
        assert_eq!(lines(source), [4]);
        let source = "assert!(\n    matches!(\n        x,\n        Y\n    ),\n    \"msg\"\n);";
        assert_eq!(lines(source), [5, 7]);
    }

    #[test]
    fn text_in_strings_comments_and_chars_does_not_count() {
        for source in [
            "let s = \"assert!(\n    a\n)\";",
            "let s = r#\"assert!(\n    \"a\"\n)\"#;",
            "let s = br\"x!(\n a\n)\";",
            "// assert!(\n/* x!(\n a\n) */",
            "let c = '(';\nlet d = '\\'';\nlet e = 'é';",
            "fn f<'a>(x: &'a str) {}",
        ] {
            assert!(lines(source).is_empty(), "{source}");
        }
        let source = "let c = ')';\nformat!(\n    \"{}\",\n    c\n)";
        assert_eq!(lines(source), [5]);
    }
}

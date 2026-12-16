use std::io::{self, Write};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{
    LIMIT, Output,
    command::{Kind, List},
};

struct Buffer<'a> {
    bytes: &'a mut Vec<u8>,
    remaining: usize,
}

impl<'a> Buffer<'a> {
    fn new(bytes: &'a mut Vec<u8>) -> Self {
        Self {
            remaining: LIMIT.saturating_sub(bytes.len()),
            bytes,
        }
    }
}

impl Write for Buffer<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(data.len())
            .ok_or_else(|| io::Error::other("Docker output exceeds 4 MiB"))?;
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Template(Vec<Expression>);

struct Expression {
    json: bool,
    fields: Vec<String>,
}

// A sequence of space-separated fields covers common status queries. Leave
// arbitrary text, conditionals, loops and template functions to docker.exe.
pub(super) fn expressions(text: &str) -> Option<Vec<&str>> {
    let body = text.strip_prefix("{{")?.strip_suffix("}}")?;
    let fields = body.split("}} {{").map(str::trim).collect::<Vec<_>>();
    (fields.len() <= 16
        && fields
            .iter()
            .all(|s| !s.is_empty() && !s.contains(['{', '}'])))
    .then_some(fields)
}

impl Template {
    pub fn parse(format: &str) -> Option<Self> {
        expressions(format)?
            .into_iter()
            .map(Expression::parse)
            .collect::<Option<Vec<_>>>()
            .map(Self)
    }
}

impl Expression {
    fn parse(expr: &str) -> Option<Self> {
        let json = expr.strip_prefix("json ");
        let path = json.unwrap_or(expr).trim().strip_prefix('.')?;
        if path.is_empty() && json.is_some() {
            return Some(Self {
                json: true,
                fields: vec![],
            });
        }
        let mut fields = Vec::new();
        for field in path.split('.') {
            if field.is_empty()
                || !field
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return None;
            }
            fields.push(field.to_owned());
        }
        Some(Self {
            json: json.is_some(),
            fields,
        })
    }
}

pub(super) fn inspect(data: &Value, format: Option<Template>) -> Result<Output> {
    let mut result = Output::default();
    let mut out = Buffer::new(&mut result.stdout);
    if let Some(format) = format {
        for (index, expr) in format.0.into_iter().enumerate() {
            if index != 0 {
                out.write_all(b" ")?;
            }
            let mut field_value = data;
            for field in expr.fields {
                field_value = field_value
                    .get(&field)
                    .with_context(|| format!("no Docker inspect field {field}"))?;
            }
            if expr.json {
                serde_json::to_writer(&mut out, field_value)?;
            } else if let Some(text) = field_value.as_str() {
                out.write_all(text.as_bytes())?;
            } else {
                ensure!(
                    field_value.is_boolean() || field_value.is_number(),
                    "use a json template for non-scalar inspect fields",
                );
                serde_json::to_writer(&mut out, field_value)?;
            }
        }
    } else {
        serde_json::to_writer_pretty(&mut out, &[data])?;
    }
    writeln!(out)?;
    Ok(result)
}

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or_default()
}

fn image_tag(tag: &str) -> (&str, &str) {
    match tag.rsplit_once(':') {
        Some((repository, version)) if !version.contains('/') => (repository, version),
        _ => (tag, "<none>"),
    }
}

fn cell(out: &mut Buffer<'_>, value: &str) -> io::Result<()> {
    if value.contains(char::is_control) {
        for c in value.chars() {
            if c.is_control() {
                write!(out, "{}", c.escape_default())?;
            } else {
                write!(out, "{c}")?;
            }
        }
        Ok(())
    } else {
        out.write_all(value.as_bytes())
    }
}

fn row(out: &mut Buffer<'_>, list: &List, item: &Value, tag: &str) -> Result<()> {
    let id = text(item, "Id");
    let id = if list.full {
        id
    } else {
        let short = id.strip_prefix("sha256:").unwrap_or(id);
        short.get(..12).unwrap_or(short)
    };
    let (repo, version) = image_tag(tag);
    let single;
    let fields = if let Some(field) = list.field.as_deref() {
        single = [field];
        &single[..]
    } else if list.quiet {
        if list.kind == Kind::Volume {
            &["Name"][..]
        } else {
            &["ID"][..]
        }
    } else {
        match list.kind {
            Kind::Container => &["ID", "Image", "Status", "Names"][..],
            Kind::Image => &["Repository", "Tag", "ID", "Size"][..],
            Kind::Volume => &["Driver", "Name"][..],
            Kind::Network => &["ID", "Name", "Driver", "Scope"][..],
        }
    };
    for (index, &field) in fields.iter().enumerate() {
        if index != 0 {
            out.write_all(b"\t")?;
        }
        match field {
            "ID" => cell(out, id)?,
            "Names" => {
                let names = item["Names"].as_array().into_iter().flatten();
                for (i, name) in names.filter_map(Value::as_str).enumerate() {
                    if i != 0 {
                        out.write_all(b",")?;
                    }
                    cell(out, name.trim_start_matches('/'))?;
                }
            }
            "Repository" => cell(out, repo)?,
            "Tag" => cell(out, version)?,
            "Size" => write!(out, "{}", item["Size"].as_u64().unwrap_or_default())?,
            _ => cell(out, text(item, field))?,
        }
    }
    writeln!(out)?;
    Ok(())
}

pub(super) fn warnings(data: &Value, output: &mut Output) -> Result<()> {
    let mut out = Buffer::new(&mut output.stderr);
    for warning in data["Warnings"].as_array().into_iter().flatten() {
        if let Some(message) = warning.as_str() {
            out.write_all(b"WARNING: ")?;
            cell(&mut out, message)?;
            writeln!(out)?;
        }
    }
    Ok(())
}

pub(super) fn list(options: &List, data: &Value) -> Result<Output> {
    let mut result = Output::default();
    let mut out = Buffer::new(&mut result.stdout);
    if !options.quiet && options.field.is_none() {
        let headers = match options.kind {
            Kind::Container => "CONTAINER ID\tIMAGE\tSTATUS\tNAMES",
            Kind::Image => "REPOSITORY\tTAG\tIMAGE ID\tSIZE (BYTES)",
            Kind::Network => "NETWORK ID\tNAME\tDRIVER\tSCOPE",
            Kind::Volume => "DRIVER\tVOLUME NAME",
        };
        writeln!(out, "{headers}")?;
    }
    let entries = if options.kind == Kind::Volume {
        data.get("Volumes").context("missing Docker volume list")?
    } else {
        data
    };
    ensure!(
        entries.is_array() || entries.is_null(),
        "invalid Docker list",
    );
    for item in entries.as_array().into_iter().flatten() {
        if options.kind == Kind::Image
            && let Some(tags) = item["RepoTags"].as_array()
            && !tags.is_empty()
        {
            for tag in tags {
                row(&mut out, options, item, tag.as_str().unwrap_or("<none>"))?;
            }
        } else {
            row(&mut out, options, item, "<none>")?;
        }
    }
    if options.kind == Kind::Volume {
        warnings(data, &mut result)?;
        ensure!(
            result.stdout.len() + result.stderr.len() <= LIMIT,
            "Docker output exceeds 4 MiB",
        );
    }
    Ok(result)
}

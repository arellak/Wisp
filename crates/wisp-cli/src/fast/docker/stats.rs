//! Satisfy gauge-only formats with a single current sample. Docker's default
//! CPU column needs a previous sample, so the normal client still handles it.

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{LIMIT, Output, api::Engine, command::name, display::expressions, process::object_id};

#[derive(Clone, Copy)]
enum Column {
    Id,
    Name,
    Memory,
    Percent,
    Pids,
}

pub(super) struct Plan {
    columns: Vec<Column>,
    targets: Vec<String>,
    full: bool,
}

impl Plan {
    pub fn parse(args: &[String]) -> Option<Self> {
        let mut words = args.iter().map(String::as_str);
        let mut format = None;
        let mut snapshot = false;
        let mut full = false;
        let mut targets = Vec::new();
        while let Some(word) = words.next() {
            match word {
                "--no-stream" => snapshot = true,
                "--no-trunc" => full = true,
                "--format" if format.is_none() => format = Some(words.next()?),
                target if name(target) => targets.push(target.to_owned()),
                _ if format.is_none() => format = Some(word.strip_prefix("--format=")?),
                _ => return None,
            }
        }
        if !snapshot {
            return None;
        }
        let columns = expressions(format?)?
            .into_iter()
            .map(|field| match field {
                ".ID" => Some(Column::Id),
                ".Name" => Some(Column::Name),
                ".MemUsage" => Some(Column::Memory),
                ".MemPerc" => Some(Column::Percent),
                ".PIDs" => Some(Column::Pids),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            columns,
            targets,
            full,
        })
    }

    fn render(&self, sample: &Value) -> Result<String> {
        let id = sample["id"]
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .context("missing Docker stats ID")?;
        let id = if self.full { id } else { &id[..12] };
        let label = sample["name"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('/');
        ensure!(
            label.len() <= 256 && name(label),
            "invalid Docker stats name",
        );
        let mem = &sample["memory_stats"];
        let usage = mem["usage"].as_u64();
        let limit = mem["limit"].as_u64();
        let inactive = mem["stats"]["inactive_file"].as_u64().unwrap_or(0);
        let used = usage.map(|n| if inactive < n { n - inactive } else { n });
        let mut fields = Vec::with_capacity(self.columns.len());
        for field in &self.columns {
            fields.push(match *field {
                Column::Id => id.to_owned(),
                Column::Name => label.to_owned(),
                Column::Pids => sample["pids_stats"]["current"]
                    .as_u64()
                    .map_or_else(|| "--".into(), |n| n.to_string()),
                Column::Memory => match (used, limit) {
                    (Some(n), Some(max)) => format!("{} / {}", bytes(n), bytes(max)),
                    _ => "-- / --".into(),
                },
                Column::Percent => match (used, limit) {
                    (Some(n), Some(max)) if max > 0 => {
                        format!("{:.2}%", (n as f64) * 100.0 / max as f64)
                    }
                    _ => "--".into(),
                },
            });
        }
        Ok(fields.join(" ") + "\n")
    }
}

// Docker displays binary units with four significant digits.
fn bytes(count: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if value >= 1000.0 {
        0
    } else if value >= 100.0 {
        1
    } else if value >= 10.0 {
        2
    } else {
        3
    };
    let formatted = format!("{value:.digits$}");
    let formatted = if digits > 0 {
        formatted.trim_end_matches('0').trim_end_matches('.')
    } else {
        &formatted
    };
    format!("{}{}", formatted, UNITS[unit])
}

async fn one(engine: &Engine, plan: &Plan, target: Option<&String>) -> Result<String> {
    let Some(target) = target else {
        return Ok(String::new());
    };
    let path = format!("/containers/{target}/stats?stream=false&one-shot=true");
    let sample = engine
        .get(&path)
        .await?
        .with_context(|| format!("no such container: {target}"))?;
    plan.render(&sample)
}

pub(super) async fn snapshot(engine: &Engine, mut plan: Plan) -> Result<Output> {
    if plan.targets.is_empty() {
        let list = engine
            .get("/containers/json")
            .await?
            .context("no Docker container list")?;
        for entry in list.as_array().context("unexpected container list")? {
            plan.targets.push(object_id(entry)?.to_owned());
        }
    }
    let mut out = Output::default();
    // Bound open pipes and working memory even on a large daemon. Keep input order.
    for batch in plan.targets.chunks(4) {
        let (a, b, c, d) = tokio::try_join!(
            one(engine, &plan, batch.first()),
            one(engine, &plan, batch.get(1)),
            one(engine, &plan, batch.get(2)),
            one(engine, &plan, batch.get(3)),
        )?;
        for row in [a, b, c, d] {
            ensure!(
                out.stdout.len() + row.len() <= LIMIT,
                "Docker output exceeds 4 MiB",
            );
            out.stdout.extend_from_slice(row.as_bytes());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_units_keep_significant_zeroes() {
        assert_eq!(bytes(0), "0B");
        assert_eq!(bytes(1000), "1000B");
        assert_eq!(bytes(1536), "1.5KiB");
        assert_eq!(bytes(123456700), "117.7MiB");
    }
}

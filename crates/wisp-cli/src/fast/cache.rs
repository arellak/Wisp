//! Generate an explicit Compose override. Never inspect a project or mutate its files.

use anyhow::{Result, bail, ensure};
use serde_json::{Map, json};

use super::Output;

#[cfg(test)]
mod tests;

fn component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn covers(parent: &str, path: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

fn cache_target(path: &str) -> bool {
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    relative.contains('/')
        && relative.split('/').all(component)
        && ![
            "/bin",
            "/boot",
            "/dev",
            "/etc",
            "/lib",
            "/lib64",
            "/proc",
            "/run",
            "/sbin",
            "/sys",
            "/usr/bin",
            "/usr/lib",
            "/usr/sbin",
            "/usr/local/bin",
            "/usr/local/sbin",
            "/var/run",
        ]
        .iter()
        .any(|dir| covers(dir, path))
}

fn volume_key(service: &str, target: &str) -> Result<String> {
    // Escape before introducing separators. A literal underscore and a path
    // boundary must never resolve to the same persistent volume.
    let service = service.replace('_', "_u");
    let target = target.replace('_', "_u").replace('/', "_s");
    let key = format!("wisp_cache_{service}_{target}");
    ensure!(key.len() <= 180, "service and cache path are too long");
    Ok(key)
}

pub(super) fn compose(args: &[String]) -> Result<Output> {
    let no_copy = args.first().is_some_and(|arg| arg == "--no-copy");
    let [service, targets @ ..] = &args[usize::from(no_copy)..] else {
        bail!("expected compose-cache [--no-copy] SERVICE /path/to/cache […]");
    };
    ensure!(
        component(service) && service.as_bytes()[0].is_ascii_alphanumeric(),
        "expected a Compose service name starting with a letter or digit",
    );
    ensure!(
        (1..=32).contains(&targets.len()),
        "expected between one and 32 container cache directories",
    );
    let mut volumes = Map::new();
    let mut mounts = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        ensure!(
            cache_target(target),
            "expected a nested, absolute Linux cache directory with simple path components",
        );
        ensure!(
            !targets[..index]
                .iter()
                .any(|other| covers(other, target) || covers(target, other)),
            "cache directories must be distinct and cannot contain one another",
        );
        let key = volume_key(service, target)?;
        let mut mount = json!({
            "type": "volume",
            "source": key,
            "target": target,
        });
        if no_copy {
            mount["volume"] = json!({"nocopy": true});
        }
        // Compose supplies the project prefix unless a global name is set.
        volumes.insert(key, json!({}));
        mounts.push(mount);
    }
    let mut stdout = serde_json::to_vec_pretty(&json!({
        "services": { (service): { "volumes": mounts } },
        "volumes": volumes,
    }))?;
    stdout.push(b'\n');
    Ok(Output {
        stdout,
        ..Output::default()
    })
}

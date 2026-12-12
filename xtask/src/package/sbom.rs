use serde_json::{Value, json};

use super::{notices::Notices, stage::StagedFile};
use crate::{arch::Arch, download::sha256_file};

fn hash(digest: &str) -> Value {
    json!({"alg": "SHA-256", "content": digest})
}

fn component(kind: &str, name: &str, version: &str, license: &str) -> Value {
    let mut entry = json!({"type": kind, "name": name, "version": version});
    if !license.is_empty() && license != "see the license file" {
        entry["licenses"] = json!([{"license": {"name": license}}]);
    }
    entry
}

pub(super) fn render(
    notices: &Notices,
    arch: Arch,
    msi_sha256: &str,
    files: &[StagedFile],
) -> anyhow::Result<Value> {
    let mut components = Vec::new();
    for program in &notices.programs {
        let mut entry = component(
            "application",
            &program.name,
            &program.version,
            &program.license,
        );
        entry["externalReferences"] = json!([{"type": "vcs", "url": program.source}]);
        components.push(entry);
    }
    for package in &notices.apk_packages {
        let mut entry = component("library", &package.name, &package.version, &package.license);
        entry["group"] = json!("alpine");
        entry["properties"] = json!([{"name":"wisp:apk:origin","value":package.origin}]);
        components.push(entry);
    }
    for krate in &notices.crates {
        let mut entry = component("library", &krate.name, &krate.version, &krate.license);
        entry["purl"] = json!(format!(
            "pkg:cargo/{}@{}",
            krate.name,
            krate.version.replace('+', "%2B"),
        ));
        components.push(entry);
    }
    for file in files {
        let relative = file.relative().to_string_lossy().replace('\\', "/");
        components.push(json!({
            "type": "file",
            "name": relative,
            "hashes": [hash(&sha256_file(&file.path)?)],
        }));
    }
    Ok(json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "name": "Wisp",
                "version": notices.wisp_version,
                "hashes": [hash(msi_sha256)],
                "properties": [
                    {"name":"wisp:windows:target", "value":arch.windows()},
                    {"name":"wisp:linux:target", "value":arch.linux()},
                    {"name":"wisp:alpine:version", "value":notices.alpine_version},
                ],
            }
        },
        "components": components,
    }))
}

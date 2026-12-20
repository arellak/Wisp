use serde_json::{Value, json};

use super::*;

fn output(args: &[&str]) -> Result<Value> {
    let args: Vec<_> = args.iter().map(|arg| (*arg).to_string()).collect();
    let result = compose(&args)?;
    assert_eq!(result.code, 0);
    assert!(result.stderr.is_empty());
    assert!(result.stdout.ends_with(b"\n"));
    Ok(serde_json::from_slice(&result.stdout)?)
}

#[test]
fn caches_are_per_service_per_target_and_scoped_by_compose() {
    let first = output(&["ui", "/app/node_modules", "/root/.npm"]).unwrap();
    let second = output(&["ui", "/root/.npm", "/app/node_modules"]).unwrap();
    let other = output(&["api", "/app/node_modules"]).unwrap();
    let mounts = &first["services"]["ui"]["volumes"];
    assert_eq!(mounts.as_array().unwrap().len(), 2);
    assert_eq!(mounts[0]["target"], "/app/node_modules");
    assert_eq!(mounts[1]["target"], "/root/.npm");
    assert_ne!(mounts[0]["source"], mounts[1]["source"]);
    assert_eq!(first["volumes"], second["volumes"]);
    assert_ne!(
        mounts[0]["source"],
        other["services"]["api"]["volumes"][0]["source"],
    );
    for mount in mounts.as_array().unwrap() {
        let key = mount["source"].as_str().unwrap();
        assert_eq!(first["volumes"][key], json!({}));
        assert_eq!(mount["type"], "volume");
        assert!(mount.get("volume").is_none());
    }
}

#[test]
fn no_copy_is_explicit_and_never_renames_a_volume() {
    let default = output(&["web", "/app/vendor"]).unwrap();
    let empty = output(&["--no-copy", "web", "/app/vendor"]).unwrap();
    assert_eq!(default["volumes"], empty["volumes"]);
    assert_eq!(
        empty["services"]["web"]["volumes"][0]["volume"],
        json!({"nocopy": true}),
    );
}

#[test]
fn distinct_components_do_not_collapse_to_the_same_volume() {
    let result = output(&["app_v2", "/src/a_b/c", "/src/a/b_c", "/src/a/b_cache"]).unwrap();
    assert_eq!(result["volumes"].as_object().unwrap().len(), 3);
}

#[test]
fn invalid_arguments_cannot_add_host_binds_or_overlapping_mounts() {
    for case in [
        &[][..],
        &["app"],
        &["--no-copy", "app"],
        &["--other", "app", "/src/cache"],
        &["$SERVICE", "/app/vendor"],
        &["app", "/app/$CACHE"],
        &["app", "/app//cache"],
        &["app", "/app/./cache"],
        &["app", "/app/cache/"],
        &["app", "/app/../bin"],
        &["app", "/app/cache:ro"],
        &["app", "/app/\ncache"],
        &["app", "C:\\cache"],
        &["app", "/app\\cache"],
        &["app", "app/cache"],
        &["app", "/"],
        &["app", "/usr"],
        &["app", "/proc/self/fd"],
        &["app", "/var/run/docker.sock"],
        &["app", "/etc/passwd"],
        &["app", "/app/cache", "/app/cache"],
        &["app", "/app/cache", "/app/cache/pip"],
        &["app", "/app/cache/pip", "/app/cache"],
    ] {
        assert!(output(case).is_err(), "{case:?}");
    }
}

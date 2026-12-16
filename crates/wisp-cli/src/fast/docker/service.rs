//! A running Compose service can be addressed directly by the labels that
//! Compose already set. This explicit verb does not load a Compose file.

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::{Engine, Output, command::name, process};

const PROJECT: &str = "com.docker.compose.project";
const SERVICE: &str = "com.docker.compose.service";
const ONEOFF: &str = "com.docker.compose.oneoff";

fn target(project: &str, service: &str) -> Result<String> {
    ensure!(
        name(project) && name(service) && project.len() <= 128 && service.len() <= 128,
        "expected a Compose project and service name",
    );
    // The two labels are query parameters. Only URI-unreserved characters
    // are accepted in names, so all encoded punctuation below is constant.
    Ok(format!(
        "/containers/json?filters=%7B%22label%22%3A%7B%22{PROJECT}%3D{project}%22%3Atrue%2C%22{SERVICE}%3D{service}%22%3Atrue%7D%7D",
    ))
}

fn select<'a>(data: &'a Value, project: &str, service: &str) -> Result<&'a str> {
    let mut found = None;
    for item in data.as_array().context("unexpected container list")? {
        let labels = &item["Labels"];
        if labels[PROJECT] == project
            && labels[SERVICE] == service
            && labels[ONEOFF]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("false"))
            && item["State"] == "running"
        {
            ensure!(
                found.is_none(),
                "multiple running replicas, use exec with a container ID",
            );
            found = Some(process::object_id(item)?);
        }
    }
    found.context("no single running instance of this Compose service")
}

pub(super) async fn execute(engine: &Engine, args: &[String]) -> Result<Output> {
    let [project, service, rest @ ..] = args else {
        bail!("expected compose-exec PROJECT SERVICE -- COMMAND [ARG…]");
    };
    let argv = if rest.first().is_some_and(|s| s == "--") {
        &rest[1..]
    } else {
        rest
    };
    ensure!(
        argv.first().is_some_and(|s| !s.is_empty()) && argv.iter().all(|s| !s.contains('\0')),
        "missing or invalid command",
    );
    let path = target(project, service)?;
    let list = engine
        .get(&path)
        .await?
        .context("container list unavailable")?;
    let id = select(&list, project, service)?;
    process::exec(engine, id, argv.to_vec(), super::Channels::Buffered(None)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_picks_a_one_off_or_an_arbitrary_replica() {
        let id = "a".repeat(64);
        let mut row = serde_json::json!({
            "Id": id, "State": "running",
            "Labels": { (PROJECT): "proj", (SERVICE): "db", (ONEOFF): "False" }
        });
        let rows = |row: &Value| Value::Array(vec![row.clone()]);
        assert_eq!(select(&rows(&row), "proj", "db").unwrap(), id);
        assert!(select(&rows(&row), "other", "db").is_err());
        assert!(select(&Value::Array(vec![row.clone(), row.clone()]), "proj", "db").is_err());
        row["Labels"][ONEOFF] = Value::String("True".into());
        assert!(select(&rows(&row), "proj", "db").is_err());
        assert!(target("proj", "db&all=1").is_err());
        assert!(
            target("proj", "db-worker")
                .unwrap()
                .contains("service%3Ddb-worker"),
        );
    }
}

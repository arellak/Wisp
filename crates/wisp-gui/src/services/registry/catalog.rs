//! Explicit, read-only browsing of HTTPS Distribution registries using Basic auth.
use std::{io::Read, process::Stdio, time::Duration};

use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::Value;
use ureq::http::HeaderValue;

use super::{CONFIG, Client, ConfigFile, HELPER, HUB, Result, execute, hidden, server};
use crate::state::reference::parse_tag_target;

const LOGIN: &str = "Log in to this registry with Wisp before browsing.";
const UNSUPPORTED: &str = "This registry does not provide a compatible catalog. Use the registry website to find repositories and tags.";
const DENIED: &str =
    "Cannot list this registry. Check your login, catalog permissions and registry sign-in method.";
const FAILED: &str = "Could not read the registry over HTTPS. Check its address and certificate.";
const LIMIT: u64 = 1024 * 1024;

fn valid_repository(name: &str) -> bool {
    name.len() <= 255
        && !name.contains(':')
        && name.trim() == name
        && parse_tag_target(&format!("example.test/{name}")).is_ok()
}

fn url(registry: &str, repo: &str) -> Result<String> {
    let host = server(registry)?;
    if host == HUB || host != registry {
        return Err(UNSUPPORTED);
    }
    if repo.is_empty() {
        Ok(format!("https://{host}/v2/_catalog?n=100"))
    } else if valid_repository(repo) {
        Ok(format!("https://{host}/v2/{repo}/tags/list?n=100"))
    } else {
        Err("Select a repository name without a tag.")
    }
}

fn auth(bytes: &[u8]) -> Result<HeaderValue> {
    let login: Value = serde_json::from_slice(bytes).map_err(|_| LOGIN)?;
    let user = login["Username"].as_str().ok_or(LOGIN)?;
    let secret = login["Secret"].as_str().ok_or(LOGIN)?;
    if user.is_empty() || user == "<token>" || user.contains(':') || secret.is_empty() {
        return Err(UNSUPPORTED);
    }
    let encoded = BASE64_STANDARD.encode(format!("{user}:{secret}"));
    let mut value = HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|_| LOGIN)?;
    value.set_sensitive(true);
    Ok(value)
}

fn parse(body: &[u8], repo: &str) -> Result<Vec<String>> {
    let json: Value = serde_json::from_slice(body).map_err(|_| UNSUPPORTED)?;
    let key = if repo.is_empty() {
        "repositories"
    } else {
        "tags"
    };
    if !repo.is_empty() && json["name"].as_str() != Some(repo) {
        return Err(UNSUPPORTED);
    }
    if json.get(key).is_some_and(Value::is_null) {
        return Ok(vec![]);
    }
    json[key]
        .as_array()
        .ok_or(UNSUPPORTED)?
        .iter()
        .take(100)
        .map(|item| {
            let name = item.as_str().ok_or(UNSUPPORTED)?;
            let valid = if repo.is_empty() {
                valid_repository(name)
            } else {
                parse_tag_target(&format!("image:{name}"))
                    .is_ok_and(|image| image.tag.as_deref() == Some(name))
            };
            valid.then(|| name.to_owned()).ok_or(UNSUPPORTED)
        })
        .collect()
}

fn read(url: &str, repo: &str, header: HeaderValue) -> Result<Vec<String>> {
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_global(Some(Duration::from_secs(20)));
    #[cfg(windows)]
    let config = config.tls_config(
        ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build(),
    );
    let response = config
        .build()
        .new_agent()
        .get(url)
        .header("Authorization", header)
        .call()
        .map_err(|_| FAILED)?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err(DENIED),
        _ => return Err(UNSUPPORTED),
    }
    let mut bytes = vec![];
    response
        .into_body()
        .into_reader()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FAILED)?;
    if bytes.len() as u64 > LIMIT {
        return Err("The registry returned too many entries. Use its website to browse.");
    }
    parse(&bytes, repo)
}

impl Client {
    pub(crate) async fn browse(&self, registry: String, repo: String) -> Result<Vec<String>> {
        let url = url(&registry, &repo)?;
        let file = ConfigFile::load(&self.config).map_err(|_| CONFIG)?;
        if file
            .config
            .other
            .get("credHelpers")
            .and_then(|v| v.get(&registry))
            .and_then(Value::as_str)
            != Some("wincred")
        {
            return Err(LOGIN);
        }
        let mut cmd = hidden(&self.bin.join(HELPER));
        cmd.arg("get").stdout(Stdio::piped());
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            execute(cmd, registry.as_bytes(), LOGIN),
        )
        .await
        .map_err(|_| LOGIN)??;
        let header = auth(&bytes)?;
        drop(bytes);
        tokio::task::spawn_blocking(move || read(&url, &repo, header))
            .await
            .map_err(|_| FAILED)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_catalog_names_stay_on_the_selected_https_origin() {
        assert_eq!(url("docker.io", ""), Err(UNSUPPORTED));
        assert_eq!(
            url("private.example:5000", "team/app").unwrap(),
            "https://private.example:5000/v2/team/app/tags/list?n=100",
        );
        for bad in [
            "../other",
            "//evil",
            "http://evil",
            "other?q=x",
            "a#bad",
            "a:v1",
        ] {
            assert!(url("private.example:5000", bad).is_err());
        }
        assert_eq!(
            parse(br#"{"repositories":["team/app"]}"#, "").unwrap(),
            ["team/app"],
        );
        assert_eq!(
            parse(br#"{"name":"team/app","tags":["v1","v2"]}"#, "team/app").unwrap(),
            ["v1", "v2"],
        );
        assert_eq!(
            parse(br#"{"repositories":["../other"]}"#, ""),
            Err(UNSUPPORTED),
        );
        assert_eq!(parse(br#"{"error":"private text"}"#, ""), Err(UNSUPPORTED));
        assert!(
            auth(br#"{"Username":"test","Secret":"sample-token"}"#)
                .unwrap()
                .is_sensitive(),
        );
    }
}

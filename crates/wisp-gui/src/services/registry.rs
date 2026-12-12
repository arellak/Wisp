//! Use an isolated CLI config for login. Save the helper route and clear replaced inline credentials.
mod catalog;
mod publish;

pub(crate) use publish::destination;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::json;
use tokio::{io::AsyncWriteExt, process::Command};
use wisp_core::Paths;
use wisp_engine::context::{ConfigFile, DockerConfig, docker_config_dir};

const HUB: &str = "https://index.docker.io/v1/";
const HELPER: &str = "docker-credential-wincred.exe";
const CONFIG: &str = "Cannot read Docker config.json. Check the file and retry.";
const BUNDLE: &str = "The bundled Docker CLI and wincred helper are required.";
const LIST: &str = "Cannot list the registries in Windows Credential Manager.";
type Result<T> = std::result::Result<T, &'static str>;

pub(crate) enum Request {
    Refresh,
    Login {
        registry: String,
        username: String,
        secret: String,
    },
    Logout(String),
}

pub(crate) struct Entry {
    pub name: String,
    pub managed: bool,
}

pub(crate) struct Client {
    bin: PathBuf,
    host: String,
    config: PathBuf,
}

fn server(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    if matches!(value.as_str(), "docker.io" | "index.docker.io" | HUB) {
        return Ok(HUB.to_owned());
    }
    let invalid =
        "Use a registry hostname with an optional port, such as registry.example.com:5000.";
    let host = match value.split_once(':') {
        Some((host, port)) => {
            if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().unwrap_or(0) == 0 {
                return Err(invalid);
            }
            host
        }
        None => value.as_str(),
    };
    if host.len() > 253
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(invalid);
    }
    Ok(value)
}

fn entries(config: &DockerConfig, stored: &[u8]) -> Result<Vec<Entry>> {
    let saved: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(stored).map_err(|_| LIST)?;
    let mut keys = saved.keys().cloned().collect::<BTreeSet<_>>();
    if let Some(auths) = config.other.get("auths").filter(|v| !v.is_null()) {
        keys.extend(auths.as_object().ok_or(CONFIG)?.keys().cloned());
    }
    Ok(keys
        .into_iter()
        .map(|name| Entry {
            managed: saved.contains_key(&name),
            name,
        })
        .collect())
}

fn route(config: &mut DockerConfig, key: &str) -> Result<()> {
    let helpers = config
        .other
        .entry("credHelpers")
        .or_insert_with(|| json!({}));
    let map = helpers.as_object_mut().ok_or(CONFIG)?;
    if let Some(current) = map.get(key)
        && current != "wincred"
    {
        return Err("This registry already uses a different credential helper.");
    }
    map.insert(key.to_owned(), json!("wincred"));
    if let Some(auths) = config.other.get_mut("auths").filter(|v| !v.is_null())
        && let Some(auth) = auths.as_object_mut().ok_or(CONFIG)?.get_mut(key)
        && !auth.is_null()
    {
        auth.as_object_mut().ok_or(CONFIG)?.retain(|field, _| {
            !matches!(
                field.to_ascii_lowercase().as_str(),
                "auth" | "username" | "password" | "identitytoken" | "registrytoken",
            )
        });
    }
    Ok(())
}

fn hidden(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.kill_on_drop(true)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .stdout(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

async fn execute(mut cmd: Command, input: &[u8], error: &'static str) -> Result<Vec<u8>> {
    let mut child = cmd.spawn().map_err(|_| error)?;
    let mut stdin = child.stdin.take().ok_or(error)?;
    stdin.write_all(input).await.map_err(|_| error)?;
    drop(stdin);
    let output = child.wait_with_output().await.map_err(|_| error)?;
    if !output.status.success() {
        return Err(error);
    }
    Ok(output.stdout)
}

impl Client {
    pub fn new(paths: &Paths, pipe: &str) -> Result<Self> {
        let bin = [
            paths.bin_dir(),
            paths.resources_dir.join("bin"),
            paths.resources_dir.clone(),
        ]
        .into_iter()
        .find(|dir| {
            dir.is_absolute() && dir.join("docker.exe").is_file() && dir.join(HELPER).is_file()
        })
        .ok_or(BUNDLE)?;
        Ok(Self {
            bin,
            host: format!("npipe:////./pipe/{pipe}"),
            config: docker_config_dir().map_err(|_| CONFIG)?,
        })
    }

    #[cfg(all(test, windows))]
    pub(crate) fn for_test(paths: &Paths, pipe: &str, config: PathBuf) -> Result<Self> {
        let mut client = Self::new(paths, pipe)?;
        client.config = config;
        Ok(client)
    }

    async fn list(&self) -> Result<Vec<Entry>> {
        let file = ConfigFile::load(&self.config).map_err(|_| CONFIG)?;
        let mut cmd = hidden(&self.bin.join(HELPER));
        cmd.arg("list").stdout(Stdio::piped());
        let stored = execute(cmd, b"", LIST).await?;
        entries(&file.config, &stored)
    }

    fn docker(&self, dir: &Path) -> Command {
        let mut cmd = hidden(&self.bin.join("docker.exe"));
        cmd.current_dir(&self.bin)
            .env("PATH", &self.bin)
            .env("DOCKER_CONFIG", dir)
            .env_remove("DOCKER_CONTEXT")
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_AUTH_CONFIG")
            .args(["--host", &self.host]);
        cmd
    }

    fn login_command(&self, dir: &Path, key: &str, user: &str) -> Command {
        let mut cmd = self.docker(dir);
        cmd.args(["login", "--password-stdin", "--username", user]);
        if key != HUB {
            cmd.arg(key);
        }
        cmd
    }

    async fn login(&self, registry: &str, username: &str, secret: String) -> Result<()> {
        let key = server(registry)?;
        let user = username.trim();
        if user.is_empty()
            || user.contains(char::is_control)
            || secret.is_empty()
            || secret.contains(['\r', '\n', '\0'])
        {
            return Err("Enter a username and a single-line password or access token.");
        }
        let mut file = ConfigFile::load(&self.config).map_err(|_| CONFIG)?;
        route(&mut file.config, &key)?;
        let temp = tempfile::tempdir().map_err(|_| "Cannot prepare the login directory.")?;
        std::fs::write(
            temp.path().join("config.json"),
            br#"{"credsStore":"wincred"}"#,
        )
        .map_err(|_| "Cannot configure the bundled helper.")?;
        let cmd = self.login_command(temp.path(), &key, user);
        execute(
            cmd,
            secret.as_bytes(),
            "Login failed. Check the address, credentials and engine.",
        )
        .await?;
        drop(secret);
        file.save().map_err(|_| "Credentials saved in wincred, but Docker config changed or could not be saved. Refresh and retry.")?;
        Ok(())
    }

    pub async fn apply(&self, request: Request) -> Result<(Vec<Entry>, &'static str)> {
        tokio::time::timeout(Duration::from_secs(60), async {
            let note = match request {
                Request::Refresh => "",
                Request::Login {
                    registry,
                    username,
                    secret,
                } => {
                    self.login(&registry, &username, secret).await?;
                    "Logged in. The Docker CLI can now use this login."
                }
                Request::Logout(key) => {
                    if !self
                        .list()
                        .await?
                        .iter()
                        .any(|entry| entry.managed && entry.name == key)
                    {
                        return Err("This entry is managed outside wincred. Use docker logout.");
                    }
                    let mut cmd = hidden(&self.bin.join(HELPER));
                    cmd.arg("erase");
                    execute(
                        cmd,
                        key.as_bytes(),
                        "Cannot remove this login from wincred.",
                    )
                    .await?;
                    "Removed the login from Windows Credential Manager."
                }
            };
            Ok((self.list().await?, note))
        })
        .await
        .map_err(|_| "Registry operation timed out. Refresh to check the login.")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_a_host_not_a_path_or_option() {
        for bad in [
            "",
            "-h",
            "x/y",
            "user@host",
            "a:0",
            "a:65536",
            "a:12:34",
            "a\nb",
        ] {
            assert!(server(bad).is_err(), "{bad:?}");
        }
        assert_eq!(server("Docker.io").unwrap(), HUB);
        assert_eq!(server(" Localhost:5000 ").unwrap(), "localhost:5000");
    }

    #[test]
    fn list_unions_names_without_returning_usernames_or_auth_values() {
        let mut config = DockerConfig::default();
        config
            .other
            .insert("auths".into(), json!({"a":{"auth":"fake"}, "b":{}}));
        let list = entries(&config, br#"{"b":"bob","c":"alice"}"#).unwrap();
        assert_eq!(
            list.iter()
                .map(|e| (e.name.as_str(), e.managed))
                .collect::<Vec<_>>(),
            [("a", false), ("b", true), ("c", true)],
        );
        assert!(entries(&config, b"broken").is_err());
    }

    #[test]
    fn login_is_scoped_to_the_bundled_helper_pipe_and_scratch_config() {
        let temp = tempfile::tempdir().unwrap();
        let client = Client {
            bin: temp.path().join("bin"),
            config: temp.path().join("profile"),
            host: "npipe:////./pipe/wisp-test-registry".to_owned(),
        };
        let dir = temp.path().join("isolated");
        let login = client.login_command(&dir, "registry.example.com", "user");
        let cmd = login.as_std();
        assert_eq!(cmd.get_program(), client.bin.join("docker.exe"));
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--host",
                &client.host,
                "login",
                "--password-stdin",
                "--username",
                "user",
                "registry.example.com"
            ],
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "DOCKER_CONFIG" && value == Some(dir.as_os_str())),
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "PATH" && value == Some(client.bin.as_os_str())),
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "DOCKER_CONTEXT" && value.is_none()),
        );
    }

    #[test]
    fn replace_inline_credentials_only_on_successful_login() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let original = br#"{
            "auths": {
                "private.example.com": {
                    "auth":"old", "IdentityToken":"id", "registrytoken":"token",
                    "username":"user", "password":"pw", "custom":true
                },
                "other": {"auth":"untouched"}
            }
        }"#;
        std::fs::write(&path, original).unwrap();
        let mut file = ConfigFile::load(tmp.path()).unwrap();
        route(&mut file.config, "private.example.com").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        file.save().unwrap();
        let saved = ConfigFile::load(tmp.path()).unwrap().config;
        assert_eq!(saved.other["credHelpers"]["private.example.com"], "wincred");
        assert_eq!(
            saved.other["auths"]["private.example.com"],
            json!({"custom": true}),
        );
        assert_eq!(saved.other["auths"]["other"], json!({"auth":"untouched"}));
    }

    #[test]
    fn malformed_inline_entries_cannot_be_silently_replaced() {
        for auths in [json!([]), json!({"private.example.com": "unknown"})] {
            let mut config = DockerConfig::default();
            config.other.insert("auths".into(), auths);
            assert_eq!(route(&mut config, "private.example.com"), Err(CONFIG));
        }
    }

    #[test]
    fn save_changes_only_the_requested_registry_route() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        std::fs::write(
            &path,
            br#"{"auths":{"other":{}},"credsStore":"desktop","credHelpers":{"old":"pass"}}"#,
        )
        .unwrap();
        let mut file = ConfigFile::load(tmp.path()).unwrap();
        assert!(route(&mut file.config, "old").is_err());
        route(&mut file.config, "private.example.com").unwrap();
        file.save().unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            saved,
            json!({"auths":{"other":{}},"credsStore":"desktop","credHelpers":{"old":"pass","private.example.com":"wincred"}}),
        );
    }
}

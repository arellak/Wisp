//! Removes secrets from what goes into a diagnostics bundle: registry logins, tokens, passwords,
//! credentials in URLs, environment values, the user's home directory and the computer's name.

use serde_json::{Map, Value};

pub const REDACTED: &str = "<redacted>";
const HOME: &str = "%USERPROFILE%";
pub const HOSTNAME: &str = "<hostname>";

const SECRET_KEYS: [&str; 10] = [
    "auth",
    "auths",
    "password",
    "passwd",
    "secret",
    "credentials",
    "httpheaders",
    "apikey",
    "privatekey",
    "authorization",
];
const SECRET_SUFFIXES: [&str; 4] = ["password", "token", "secret", "apikey"];
const ENV_KEYS: [&str; 3] = ["env", "environment", "envs"];

fn normalized(key: &str) -> String {
    let last = key.rsplit('.').next().unwrap_or(key);
    last.chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// A key whose value is a secret wherever it appears.
pub fn is_secret_key(key: &str) -> bool {
    let key = normalized(key);
    SECRET_KEYS.contains(&key.as_str()) || SECRET_SUFFIXES.iter().any(|s| key.ends_with(s))
}

/// A key whose children are environment variables: their names stay, their values go.
pub fn is_env_key(key: &str) -> bool {
    ENV_KEYS.contains(&normalized(key).as_str())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redactor {
    home: Option<String>,
    hostname: Option<String>,
}

impl Redactor {
    /// Also replaces `home`, the user's profile directory, with `%USERPROFILE%`.
    pub fn new(home: Option<String>) -> Self {
        Self {
            home: home.filter(|home| home.len() > 3),
            hostname: None,
        }
    }

    /// Also replaces the computer's name, as a whole word, with `<hostname>`.
    pub fn with_hostname(mut self, hostname: Option<String>) -> Self {
        self.hostname = hostname
            .map(|name| name.trim().to_owned())
            .filter(|name| name.len() > 1);
        self
    }

    pub fn from_env() -> Self {
        let var = |names: [&str; 2]| {
            names
                .into_iter()
                .find_map(std::env::var_os)
                .map(|value| value.to_string_lossy().into_owned())
        };
        Self::new(var(["USERPROFILE", "HOME"])).with_hostname(var(["COMPUTERNAME", "HOSTNAME"]))
    }

    /// One line or a block of free text, such as a log.
    pub fn text(&self, text: &str) -> String {
        let text = url_credentials(text);
        let text = bearer_tokens(&text);
        let text = secret_pairs(&text);
        let text = self.home_dir(&text);
        match &self.hostname {
            Some(hostname) => replace_word_ignore_case(&text, hostname, HOSTNAME),
            None => text,
        }
    }

    fn home_dir(&self, text: &str) -> String {
        let Some(home) = &self.home else {
            return text.to_owned();
        };
        let mut out = replace_ignore_case(text, home, HOME);
        let slashed = home.replace('\\', "/");
        if slashed != *home {
            out = replace_ignore_case(&out, &slashed, HOME);
        }
        out
    }

    pub fn json(&self, value: &mut Value) {
        match value {
            Value::Object(map) => self.object(map),
            Value::Array(items) => items.iter_mut().for_each(|item| self.json(item)),
            Value::String(text) => *text = self.text(text),
            _ => {}
        }
    }

    fn object(&self, map: &mut Map<String, Value>) {
        for (key, value) in map.iter_mut() {
            if is_secret_key(key) {
                if !value.is_null() {
                    *value = Value::String(REDACTED.to_owned());
                }
            } else if is_env_key(key) {
                env_values(value);
            } else {
                self.json(value);
            }
        }
    }

    /// A TOML document such as `config.toml`. Text that does not parse is redacted line by line.
    pub fn toml(&self, text: &str) -> String {
        let parsed = toml::from_str::<toml::Table>(text)
            .ok()
            .and_then(|table| serde_json::to_value(table).ok());
        let Some(mut value) = parsed else {
            return self.assignments(text);
        };
        self.json(&mut value);
        toml::to_string_pretty(&value).unwrap_or_else(|_| self.assignments(text))
    }

    /// `key = value` lines, as in `.wslconfig`.
    pub fn assignments(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut in_env = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(section) = trimmed.strip_prefix('[') {
                let name = section.trim_end_matches(']').trim_matches(['[', ']', ' ']);
                in_env = is_env_key(name);
            }
            let redacted = match trimmed.split_once(['=', ':']) {
                Some((key, _)) if !trimmed.starts_with(['#', ';', '[']) => {
                    let key = key.trim().trim_matches('"');
                    if in_env || is_secret_key(key) || is_env_key(key) {
                        let indent = &line[..line.len() - line.trim_start().len()];
                        format!("{indent}{key} = {REDACTED}")
                    } else {
                        self.text(line)
                    }
                }
                _ => self.text(line),
            };
            out.push_str(&redacted);
            out.push('\n');
        }
        out
    }
}

fn env_values(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for value in map.values_mut() {
                *value = Value::String(REDACTED.to_owned());
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = match item {
                    Value::String(pair) => match pair.split_once('=') {
                        Some((name, _)) => Value::String(format!("{name}={REDACTED}")),
                        None => Value::String(pair.clone()),
                    },
                    _ => Value::String(REDACTED.to_owned()),
                };
            }
        }
        Value::Null => {}
        other => *other = Value::String(REDACTED.to_owned()),
    }
}

fn replace_ignore_case(text: &str, needle: &str, with: &str) -> String {
    let lower_text = text.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    while let Some(found) = lower_text[rest..].find(&lower_needle) {
        let at = rest + found;
        out.push_str(&text[rest..at]);
        out.push_str(with);
        rest = at + needle.len();
    }
    out.push_str(&text[rest..]);
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_')
}

/// Like [`replace_ignore_case`], but only where `needle` is not part of a longer name.
fn replace_word_ignore_case(text: &str, needle: &str, with: &str) -> String {
    let lower_text = text.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut from = 0;
    while let Some(found) = lower_text[from..].find(&lower_needle) {
        let at = from + found;
        let end = at + needle.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        if before.is_some_and(is_word_char) || after.is_some_and(is_word_char) {
            from = at + lower_needle.chars().next().map_or(1, char::len_utf8);
            continue;
        }
        out.push_str(&text[copied..at]);
        out.push_str(with);
        copied = end;
        from = end;
    }
    out.push_str(&text[copied..]);
    out
}

fn is_value_end(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '&' | ')' | ']' | '}')
}

/// `scheme://user:password@host` keeps the scheme and the host.
fn url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| is_value_end(c) || matches!(c, '/' | '?' | '#'))
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        match authority.rfind('@') {
            Some(user_end) => {
                out.push_str(REDACTED);
                out.push_str(&authority[user_end..]);
            }
            None => out.push_str(authority),
        }
        rest = &tail[authority_end..];
    }
    out.push_str(rest);
    out
}

/// `Authorization: Bearer <token>` and `Basic <credentials>`.
fn bearer_tokens(text: &str) -> String {
    let mut out = text.to_owned();
    for scheme in ["bearer ", "basic "] {
        let mut from = 0;
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(found) = lower[from..].find(scheme) else {
                break;
            };
            let start = from + found + scheme.len();
            let end = out[start..]
                .find(is_value_end)
                .map_or(out.len(), |end| start + end);
            if end > start && !out[start..].starts_with(REDACTED) {
                out.replace_range(start..end, REDACTED);
            }
            from = start + REDACTED.len().min(out.len() - start);
        }
    }
    out
}

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

/// `password=x`, `token: x` and `"secret":"x"` keep the key and lose the value.
fn secret_pairs(text: &str) -> String {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < chars.len() {
        if !is_key_char(chars[i].1) || (i > 0 && is_key_char(chars[i - 1].1)) {
            i += 1;
            continue;
        }
        let key_start = i;
        while i < chars.len() && is_key_char(chars[i].1) {
            i += 1;
        }
        let key = &text[chars[key_start].0..chars.get(i).map_or(text.len(), |c| c.0)];
        let mut j = i;
        if j < chars.len() && chars[j].1 == '"' {
            j += 1;
        }
        while j < chars.len() && chars[j].1 == ' ' {
            j += 1;
        }
        if j >= chars.len() || !matches!(chars[j].1, '=' | ':') || !is_secret_key(key) {
            continue;
        }
        j += 1;
        while j < chars.len() && chars[j].1 == ' ' {
            j += 1;
        }
        let quoted = j < chars.len() && matches!(chars[j].1, '"' | '\'');
        if quoted {
            j += 1;
        }
        let value_start = j;
        while j < chars.len() && !is_value_end(chars[j].1) {
            j += 1;
        }
        if j == value_start {
            i = j;
            continue;
        }
        let start = chars[value_start].0;
        let end = chars.get(j).map_or(text.len(), |c| c.0);
        let scheme = text[start..end].eq_ignore_ascii_case("bearer")
            || text[start..end].eq_ignore_ascii_case("basic");
        if !scheme && !text[start..].starts_with(REDACTED) {
            out.push_str(&text[copied..start]);
            out.push_str(REDACTED);
            copied = end;
        }
        i = j;
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn redactor() -> Redactor {
        Redactor::new(Some(r"C:\Users\Alice".to_owned()))
    }

    #[test]
    fn secret_keys_are_recognized() {
        for key in [
            "auth",
            "auths",
            "Password",
            "identitytoken",
            "registry_token",
            "HttpHeaders",
            "proxy.http-password",
            "client_secret",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in [
            "author",
            "credsStore",
            "currentContext",
            "tokens_used_count",
        ] {
            assert!(!is_secret_key(key), "{key}");
        }
        assert!(is_env_key("Env"));
        assert!(!is_env_key("envoy"));
    }

    #[test]
    fn docker_config_loses_its_logins() {
        let mut config = json!({
            "auths": {
                "registry.example.com": {"auth": "YWxpY2U6aHVudGVyMg=="},
                "ghcr.io": {"identitytoken": "ghp_secret"},
            },
            "credsStore": "wincred",
            "currentContext": "wisp",
            "proxies": {"default": {"httpProxy": "http://alice:hunter2@proxy:3128"}},
            "HttpHeaders": {"X-Meta-Token": "abc"},
        });
        redactor().json(&mut config);
        let text = config.to_string();
        assert_eq!(config["auths"], REDACTED);
        assert_eq!(config["credsStore"], "wincred");
        assert_eq!(config["HttpHeaders"], REDACTED);
        assert_eq!(
            config["proxies"]["default"]["httpProxy"],
            "http://<redacted>@proxy:3128",
        );
        for secret in [
            "YWxpY2U6aHVudGVyMg==",
            "ghp_secret",
            "hunter2",
            "registry.example.com",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }

    #[test]
    fn env_values_go_and_names_stay() {
        let mut inspect = json!({
            "Config": {"Env": ["PATH=/usr/bin", "DB_PASSWORD=hunter2", "FLAG"]},
            "environment": {"API_KEY": "k", "MODE": "prod"},
        });
        redactor().json(&mut inspect);
        assert_eq!(
            inspect["Config"]["Env"],
            json!(["PATH=<redacted>", "DB_PASSWORD=<redacted>", "FLAG"]),
        );
        assert_eq!(
            inspect["environment"],
            json!({"API_KEY": REDACTED, "MODE": REDACTED}),
        );
    }

    #[test]
    fn wisp_config_keeps_settings_and_loses_credentials() {
        let text = r#"
[engine]
idle_timeout = "5m"

[docker.daemon]
registry-mirrors = ["https://bob:pa55@mirror.example.com/v2"]

[docker.daemon.proxies]
http-proxy = "http://alice:hunter2@proxy:3128"
no-proxy = "localhost"
password = "plain"
"#;
        let out = redactor().toml(text);
        assert!(out.contains("idle_timeout = \"5m\""), "{out}");
        assert!(
            out.contains("https://<redacted>@mirror.example.com/v2"),
            "{out}"
        );
        assert!(out.contains("http://<redacted>@proxy:3128"), "{out}");
        assert!(out.contains("no-proxy = \"localhost\""), "{out}");
        for secret in ["pa55", "hunter2", "plain", "alice", "bob"] {
            assert!(!out.contains(secret), "{secret} leaked: {out}");
        }
    }

    #[test]
    fn broken_toml_is_redacted_line_by_line() {
        let out = redactor().toml("[docker\ntoken = \"abc\"\nmemory = 4GiB\n");
        assert_eq!(out, "[docker\ntoken = <redacted>\nmemory = 4GiB\n");
    }

    #[test]
    fn wslconfig_lines_are_redacted() {
        let text = "[wsl2]\nmemory=8GB\nkernelCommandLine = token=abc\n[env]\nFOO=bar\n";
        let out = redactor().assignments(text);
        assert_eq!(
            out,
            "[wsl2]\nmemory=8GB\nkernelCommandLine = token=<redacted>\n[env]\nFOO = <redacted>\n",
        );
    }

    #[test]
    fn log_lines_lose_tokens_and_the_home_directory() {
        let r = redactor();
        assert_eq!(
            r.text(r"INFO wispd: config C:\Users\alice\AppData\Roaming\Wisp\config.toml"),
            r"INFO wispd: config %USERPROFILE%\AppData\Roaming\Wisp\config.toml",
        );
        assert_eq!(
            r.text("GET /v2/ Authorization: Bearer eyJhbGciOi.payload.sig"),
            "GET /v2/ Authorization: Bearer <redacted>",
        );
        assert_eq!(
            r.text(r#"login password=hunter2 user=alice {"token":"abc","n":1}"#),
            r#"login password=<redacted> user=alice {"token":"<redacted>","n":1}"#,
        );
        assert_eq!(
            r.text("pull https://alice:hunter2@registry.local/v2/x and ftp://host/y"),
            "pull https://<redacted>@registry.local/v2/x and ftp://host/y",
        );
        assert_eq!(r.text("C:/Users/Alice/x"), "%USERPROFILE%/x");
        assert_eq!(r.text("no secrets here: 3 of 4"), "no secrets here: 3 of 4");
        assert_eq!(r.text("ünïcode token=ä ok"), "ünïcode token=<redacted> ok");
    }

    #[test]
    fn the_computer_name_goes_but_longer_names_stay() {
        let r = redactor().with_hostname(Some("BUILD-BOX".to_owned()));
        assert_eq!(
            r.text(r#"{"Name":"build-box","Domain":"build-box.local","Other":"build-box2"}"#),
            r#"{"Name":"<hostname>","Domain":"<hostname>.local","Other":"build-box2"}"#,
        );
        assert_eq!(r.text("not-build-box here"), "not-build-box here");
        let mut info = json!({"Name": "build-box", "Labels": ["host=BUILD-BOX"]});
        r.json(&mut info);
        assert_eq!(
            info,
            json!({"Name": "<hostname>", "Labels": ["host=<hostname>"]})
        );
        assert_eq!(r.text(&r.text("on build-box")), "on <hostname>");
        assert_eq!(
            Redactor::default()
                .with_hostname(Some("x".to_owned()))
                .text("x y"),
            "x y",
        );
    }

    #[test]
    fn redaction_is_idempotent() {
        let r = redactor();
        let once = r.text("password=<redacted> Bearer <redacted> https://<redacted>@h");
        assert_eq!(
            once,
            "password=<redacted> Bearer <redacted> https://<redacted>@h"
        );
    }
}

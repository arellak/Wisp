//! Removes secrets from what goes into a diagnostics bundle: registry logins, tokens, passwords,
//! credentials in URLs, environment values, the user's home directory and name, and the
//! computer's name. Every pass over a text is linear in its length (GH-100).

use std::path::Path;

use serde_json::{Map, Value};
use wisp_core::secrets::{is_secret_name, url_user_info};
use wisp_platform::short_path::short_path;

pub const REDACTED: &str = "<redacted>";
pub const HOME: &str = "%USERPROFILE%";
pub const USER: &str = "<user>";
pub const HOSTNAME: &str = "<hostname>";

/// Keys of the docker CLI config whose values are secret although their names do not say so.
const SECRET_SECTIONS: [&str; 1] = ["httpheaders"];
const ENV_KEYS: [&str; 3] = ["env", "environment", "envs"];
/// The docker CLI config's map from registry host names to credential helpers.
const CRED_HELPERS: &str = "credhelpers";
/// Headers whose whole value is a credential.
const CREDENTIAL_HEADERS: [&str; 4] = [
    "authorization",
    "proxyauthorization",
    "xregistryauth",
    "xregistryconfig",
];
const SCHEMES: [&str; 2] = ["bearer", "basic"];
const MAX_SCHEME: usize = 24;
/// Words a user name must not be, or the placeholders would be replaced again.
const PLACEHOLDER_WORDS: [&str; 4] = ["redacted", "user", "userprofile", "hostname"];

fn normalized(key: &str) -> String {
    let last = key.rsplit('.').next().unwrap_or(key);
    last.chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// A key whose value is a secret wherever it appears.
pub fn is_secret_key(key: &str) -> bool {
    is_secret_name(key) || SECRET_SECTIONS.contains(&normalized(key).as_str())
}

/// A key whose children are environment variables: their names stay, their values go.
pub fn is_env_key(key: &str) -> bool {
    ENV_KEYS.contains(&normalized(key).as_str())
}

fn is_credential_header(key: &str) -> bool {
    CREDENTIAL_HEADERS.contains(&normalized(key).as_str())
}

/// Bytes ≥ 0x80 belong to non-ASCII characters, which count as letters.
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') || b >= 0x80
}

fn is_key_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_line_end(b: u8) -> bool {
    matches!(b, b'\n' | b'\r')
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

/// The characters of an RFC 7235 `token68`, as in `Bearer` and `Basic` credentials.
fn is_token68(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
}

fn is_unquoted_end(bytes: &[u8], at: usize) -> bool {
    let b = bytes[at];
    b.is_ascii_whitespace()
        || matches!(b, b'"' | b'\'' | b'&' | b';' | b'<' | b'>' | b'`')
        || (b == b'\\' && bytes.get(at + 1) == Some(&b'"'))
}

fn skip_while(bytes: &[u8], mut at: usize, keep: impl Fn(u8) -> bool) -> usize {
    while at < bytes.len() && keep(bytes[at]) {
        at += 1;
    }
    at
}

/// A Windows path matched with either slash, any number of them and any case, so that
/// `C:/Users/Alice` and the Debug-escaped `C:\\Users\\Alice` match `C:\Users\Alice`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PathPattern(Vec<Vec<u8>>);

impl PathPattern {
    fn new(path: &str) -> Option<Self> {
        let parts: Vec<Vec<u8>> = path
            .split(['\\', '/'])
            .filter(|part| !part.is_empty())
            .map(|part| part.as_bytes().to_ascii_lowercase())
            .collect();
        (parts.len() >= 2).then_some(Self(parts))
    }

    fn last(&self) -> Option<String> {
        self.0
            .last()
            .map(|part| String::from_utf8_lossy(part).into_owned())
    }

    /// Where the path ends, when `lower[at..]` starts with it and no longer name follows; `~`
    /// continues a name, so `C:\Users\ALICE~1` is not `C:\Users\Alice` followed by `~1`.
    fn match_at(&self, lower: &[u8], at: usize) -> Option<usize> {
        let mut pos = at;
        for (i, part) in self.0.iter().enumerate() {
            if i > 0 {
                let separators = skip_while(lower, pos, |b| matches!(b, b'\\' | b'/'));
                if separators == pos {
                    return None;
                }
                pos = separators;
            }
            if !lower[pos..].starts_with(part) {
                return None;
            }
            pos += part.len();
        }
        let continues = lower
            .get(pos)
            .is_some_and(|&b| is_word_byte(b) || b == b'~');
        (!continues).then_some(pos)
    }
}

/// A user or computer name, replaced as a whole word in any case.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    lower: Vec<u8>,
    with: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redactor {
    homes: Vec<PathPattern>,
    words: Vec<Word>,
}

impl Redactor {
    /// Also replaces `home`, the user's profile directory, with `%USERPROFILE%`, and its last
    /// part, the user name, with `<user>`.
    pub fn new(home: Option<String>) -> Self {
        Self::default().with_home(home)
    }

    /// Another form of the home directory, such as its 8.3 short name `C:\Users\ALEXAN~1`.
    pub fn with_home(mut self, home: Option<String>) -> Self {
        let Some(pattern) = home
            .filter(|home| home.len() > 3)
            .and_then(|home| PathPattern::new(&home))
        else {
            return self;
        };
        let user = pattern.last();
        if !self.homes.contains(&pattern) {
            self.homes.push(pattern);
        }
        self.with_user(user)
    }

    /// Also replaces the user's name, as a whole word, with `<user>`.
    pub fn with_user(self, user: Option<String>) -> Self {
        let user = user.filter(|user| {
            !PLACEHOLDER_WORDS
                .iter()
                .any(|word| user.trim().eq_ignore_ascii_case(word))
        });
        self.with_word(user, USER)
    }

    /// Also replaces the computer's name, as a whole word, with `<hostname>`.
    pub fn with_hostname(self, hostname: Option<String>) -> Self {
        self.with_word(hostname, HOSTNAME)
    }

    fn with_word(mut self, word: Option<String>, with: &'static str) -> Self {
        let Some(lower) = word
            .map(|word| word.trim().as_bytes().to_ascii_lowercase())
            .filter(|word| word.len() > 1)
        else {
            return self;
        };
        if !self.words.iter().any(|known| known.lower == lower) {
            self.words.push(Word { lower, with });
            self.words
                .sort_by_key(|word| std::cmp::Reverse(word.lower.len()));
        }
        self
    }

    pub fn from_env() -> Self {
        let var = |names: [&str; 2]| {
            names
                .into_iter()
                .find_map(std::env::var_os)
                .map(|value| value.to_string_lossy().into_owned())
        };
        let home = var(["USERPROFILE", "HOME"]);
        let short_home = home
            .as_deref()
            .and_then(|home| short_path(Path::new(home)))
            .map(|short| short.to_string_lossy().into_owned());
        Self::new(home)
            .with_home(short_home)
            .with_user(var(["USERNAME", "USER"]))
            .with_hostname(var(["COMPUTERNAME", "HOSTNAME"]))
    }

    /// One line or a block of free text, such as a log.
    pub fn text(&self, text: &str) -> String {
        let text = url_credentials(text);
        let text = secret_values(&text);
        let text = self.home_dirs(&text);
        self.words(&text)
    }

    fn home_dirs(&self, text: &str) -> String {
        if self.homes.is_empty() {
            return text.to_owned();
        }
        let lower = text.as_bytes().to_ascii_lowercase();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut at = 0;
        while at < lower.len() {
            let starts_word = at == 0 || !is_word_byte(lower[at - 1]);
            match starts_word
                .then(|| self.homes.iter().find_map(|home| home.match_at(&lower, at)))
                .flatten()
            {
                Some(end) => {
                    out.push_str(&text[copied..at]);
                    out.push_str(HOME);
                    copied = end;
                    at = end;
                }
                None => at += 1,
            }
        }
        out.push_str(&text[copied..]);
        out
    }

    fn words(&self, text: &str) -> String {
        if self.words.is_empty() {
            return text.to_owned();
        }
        let lower = text.as_bytes().to_ascii_lowercase();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut at = 0;
        while at < lower.len() {
            if at > 0 && is_word_byte(lower[at - 1]) {
                at += 1;
                continue;
            }
            let found = self.words.iter().find(|word| {
                let end = at + word.lower.len();
                lower[at..].starts_with(&word.lower)
                    && !lower.get(end).copied().is_some_and(is_word_byte)
            });
            match found {
                Some(word) => {
                    out.push_str(&text[copied..at]);
                    out.push_str(word.with);
                    at += word.lower.len();
                    copied = at;
                }
                None => at += 1,
            }
        }
        out.push_str(&text[copied..]);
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
            } else if normalized(key) == CRED_HELPERS {
                self.cred_helpers(value);
            } else {
                self.json(value);
            }
        }
    }

    /// The registries are private host names; the helper names stay.
    fn cred_helpers(&self, value: &mut Value) {
        let Value::Object(helpers) = value else {
            return self.json(value);
        };
        *helpers = std::mem::take(helpers)
            .into_iter()
            .enumerate()
            .map(|(i, (_, mut helper))| {
                self.json(&mut helper);
                (format!("<registry-{}>", i + 1), helper)
            })
            .collect();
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

/// `scheme://user:password@host` keeps the scheme and the host.
fn url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut from = 0;
    while let Some(found) = text[from..].find("://") {
        let start = from + found + 3;
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
            .map_or(text.len(), |end| start + end);
        if let Some(info) = url_user_info(&text[start..end])
            && &text[start..start + info.end] != REDACTED
        {
            out.push_str(&text[copied..start]);
            out.push_str(REDACTED);
            copied = start + info.end;
        }
        from = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// How a value is quoted: `"x"` and `'x'`, or `\"x\"` inside a Debug-escaped string, where
/// every backslash of the inner text is doubled.
#[derive(Debug, Clone, Copy)]
enum Quote {
    Plain(u8),
    Escaped,
}

impl Quote {
    /// The quote that opens at `at`, and its length.
    fn at(bytes: &[u8], at: usize) -> Option<(Self, usize)> {
        match bytes.get(at)? {
            b'"' => Some((Self::Plain(b'"'), 1)),
            b'\'' => Some((Self::Plain(b'\''), 1)),
            b'\\' if bytes.get(at + 1) == Some(&b'"') => Some((Self::Escaped, 2)),
            _ => None,
        }
    }

    /// Where the quoted text from `from` ends: at its closing quote, else at the line's end.
    fn content_end(self, bytes: &[u8], from: usize) -> usize {
        let mut at = from;
        match self {
            Self::Plain(quote) => {
                while at < bytes.len() && bytes[at] != quote && !is_line_end(bytes[at]) {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
            }
            Self::Escaped => {
                while let Some((unit, width)) = escaped_unit(bytes, at) {
                    if unit == b'"' || (is_line_end(unit) && width == 1) {
                        break;
                    }
                    at += width;
                    if unit == b'\\'
                        && let Some((_, escaped)) = escaped_unit(bytes, at)
                    {
                        at += escaped;
                    }
                }
            }
        }
        at.min(bytes.len())
    }
}

/// One character of a Debug-escaped string: `\\` is a backslash, `\"` a quote.
fn escaped_unit(bytes: &[u8], at: usize) -> Option<(u8, usize)> {
    match *bytes.get(at)? {
        b'\\' => bytes.get(at + 1).map(|&b| (b, 2)),
        b => Some((b, 1)),
    }
}

/// `Basic dXNlcjpwdw==`: where the credentials after a scheme name start, if `bytes[at..end]`
/// starts with one.
fn after_scheme(bytes: &[u8], at: usize, end: usize) -> Option<usize> {
    let name_end = skip_while(&bytes[..end], at, |b| b.is_ascii_alphabetic());
    let credentials = skip_while(&bytes[..end], name_end, is_blank);
    (name_end > at && name_end - at <= MAX_SCHEME && credentials > name_end && credentials < end)
        .then_some(credentials)
}

fn is_scheme(word: &[u8]) -> bool {
    SCHEMES
        .iter()
        .any(|scheme| word.eq_ignore_ascii_case(scheme.as_bytes()))
}

/// What to do with the key at `at`.
enum Step {
    /// Nothing to redact; go on at this position.
    Skip(usize),
    /// Replace this range with [`REDACTED`].
    Redact(usize, usize),
}

fn secret_value(text: &str, at: usize, key_end: usize) -> Step {
    let bytes = text.as_bytes();
    let key = &text[at..key_end];
    if is_scheme(key.as_bytes()) {
        let start = skip_while(bytes, key_end, is_blank);
        let end = skip_while(bytes, start, is_token68);
        return if start > key_end && end > start {
            Step::Redact(start, end)
        } else {
            Step::Skip(key_end)
        };
    }
    let mut separator = key_end;
    if let Some((_, width)) = Quote::at(bytes, separator) {
        separator += width;
    }
    separator = skip_while(bytes, separator, is_blank);
    if !matches!(bytes.get(separator), Some(b'=' | b':')) || !is_secret_key(key) {
        return Step::Skip(key_end);
    }
    let value = skip_while(bytes, separator + 1, is_blank);
    let header = is_credential_header(key);
    let (start, end) = match Quote::at(bytes, value) {
        Some((quote, width)) => (value + width, quote.content_end(bytes, value + width)),
        None if header => (value, skip_while(bytes, value, |b| !is_line_end(b))),
        None => {
            let mut end = value;
            while end < bytes.len() && !is_unquoted_end(bytes, end) {
                end += 1;
            }
            if is_scheme(&bytes[value..end]) {
                return Step::Skip(value);
            }
            (value, end)
        }
    };
    let start = if header {
        after_scheme(bytes, start, end).unwrap_or(start)
    } else {
        start
    };
    if start == end || bytes[start..end].starts_with(REDACTED.as_bytes()) {
        Step::Skip(end.max(key_end))
    } else {
        Step::Redact(start, end)
    }
}

/// `password=x`, `token: "x"`, `"secret":"x"`, `Authorization: token x` and `Bearer x` keep
/// the key or scheme and lose the value.
fn secret_values(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if !is_key_byte(bytes[at]) || (at > 0 && is_key_byte(bytes[at - 1])) {
            at += 1;
            continue;
        }
        let key_end = skip_while(bytes, at, is_key_byte);
        at = match secret_value(text, at, key_end) {
            Step::Skip(next) => next,
            Step::Redact(start, end) => {
                out.push_str(&text[copied..start]);
                out.push_str(REDACTED);
                copied = end;
                end
            }
        };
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
            "AWS_SECRET_ACCESS_KEY",
            "SECRET_KEY",
            "X-Registry-Auth",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in ["author", "credsStore", "credHelpers", "currentContext"] {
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
            "{out}",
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
            r#"login password=<redacted> user=<user> {"token":"<redacted>","n":1}"#,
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
            json!({"Name": "<hostname>", "Labels": ["host=<hostname>"]}),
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
            "password=<redacted> Bearer <redacted> https://<redacted>@h",
        );
    }

    fn alexandra() -> Redactor {
        Redactor::new(Some(r"C:\Users\Alexandra".to_owned()))
            .with_home(Some(r"C:\Users\ALEXAN~1".to_owned()))
            .with_hostname(Some("BUILD-BOX".to_owned()))
    }

    /// GH-100 TC-1.
    #[test]
    fn tc1_every_form_of_the_home_directory_and_the_user_name_goes() {
        let r = alexandra();
        for (input, expected) in [
            (
                r"C:\Users\Alexandra\AppData\Local",
                r"%USERPROFILE%\AppData\Local",
            ),
            (r"c:/users/alexandra/x", r"%USERPROFILE%/x"),
            (
                r#"path="C:\\Users\\Alexandra\\AppData\\Roaming\\Wisp""#,
                r#"path="%USERPROFILE%\\AppData\\Roaming\\Wisp""#,
            ),
            (
                r"swapFile=C:\\Users\\alexandra\\swap.vhdx",
                r"swapFile=%USERPROFILE%\\swap.vhdx",
            ),
            (r"\\?\C:\Users\Alexandra", r"\\?\%USERPROFILE%"),
            (r"/mnt/c/Users/alexandra/src", r"/mnt/c/Users/<user>/src"),
            (
                r"/run/desktop/mnt/host/c/Users/alexandra",
                r"/run/desktop/mnt/host/c/Users/<user>",
            ),
            (
                r"TEMP=C:\Users\ALEXAN~1\AppData\Local\Temp",
                r"TEMP=%USERPROFILE%\AppData\Local\Temp",
            ),
            (r"/mnt/c/Users/ALEXAN~1/x", r"/mnt/c/Users/<user>/x"),
            (r"C:\Users\Alexandra~2\x", r"C:\Users\<user>~2\x"),
            (
                "signed in as alexandra on build-box",
                "signed in as <user> on <hostname>",
            ),
            (r"C:\Users\Alexandra2\x", r"C:\Users\Alexandra2\x"),
            (
                "alexandra2 xalexandra alexandra_b",
                "alexandra2 xalexandra alexandra_b",
            ),
        ] {
            assert_eq!(r.text(input), expected, "{input}");
        }
        let wslconfig = r.assignments("[wsl2]\nswapFile=C:\\\\Users\\\\alexandra\\\\swap.vhdx\n");
        assert_eq!(wslconfig, "[wsl2]\nswapFile=%USERPROFILE%\\\\swap.vhdx\n");
        let placeholders = Redactor::new(Some(r"C:\Users\user".to_owned()));
        assert_eq!(
            placeholders.text(r"C:\Users\user\x <user>"),
            r"%USERPROFILE%\x <user>",
        );
    }

    /// GH-100 TC-2.
    #[test]
    fn tc2_every_shape_of_a_secret_goes_whole() {
        let r = Redactor::default();
        for (input, expected) in [
            (
                "Authorization: token ghp_abc",
                "Authorization: token <redacted>",
            ),
            (
                "Authorization: Digest username=\"bob\", response=\"6629fae4\"",
                "Authorization: Digest <redacted>",
            ),
            ("authorization: eyJhbGciOi", "authorization: <redacted>"),
            (
                "X-Registry-Auth: eyJ1c2VybmFtZSI6ImJvYiJ9",
                "X-Registry-Auth: <redacted>",
            ),
            (
                r#"{"X-Registry-Auth":"eyJ1c2Vy"}"#,
                r#"{"X-Registry-Auth":"<redacted>"}"#,
            ),
            (
                r#"password="hunter two words" ok"#,
                r#"password="<redacted>" ok"#,
            ),
            ("password='hunter two' ok", "password='<redacted>' ok"),
            ("password=abc,def ok", "password=<redacted> ok"),
            (
                r#"{"token":"ab\"cdleak","n":1}"#,
                r#"{"token":"<redacted>","n":1}"#,
            ),
            (
                r#"body="{\"token\":\"ab\\\"cdleak\",\"n\":1}""#,
                r#"body="{\"token\":\"<redacted>\",\"n\":1}""#,
            ),
            ("https://bob:pa/ss@host/v2", "https://<redacted>@host/v2"),
            ("https://bob:p#ss@host", "https://<redacted>@host"),
            ("https://bob:p@ss@host", "https://<redacted>@host"),
            ("https://example.com/a@b", "https://example.com/a@b"),
            (
                "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI",
                "AWS_SECRET_ACCESS_KEY=<redacted>",
            ),
            ("SECRET_KEY=s3cr3t", "SECRET_KEY=<redacted>"),
            ("aws_session_token: FwoGZX", "aws_session_token: <redacted>"),
            ("auth: Basic YWxpY2U6cHc=", "auth: Basic <redacted>"),
            ("Bearer eyJ.a.b, next", "Bearer <redacted>, next"),
        ] {
            assert_eq!(r.text(input), expected, "{input}");
        }
        for leaked in [
            "ghp_abc", "6629fae4", "two", "def", "cdleak", "ss@host", "p#ss", "wJalr",
        ] {
            let all = [
                "Authorization: token ghp_abc",
                "Authorization: Digest username=\"bob\", response=\"6629fae4\"",
                r#"password="hunter two words""#,
                "password=abc,def",
                r#"{"token":"ab\"cdleak"}"#,
                "https://bob:pa/ss@host https://bob:p#ss@host",
                "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI",
            ]
            .map(|input| r.text(input))
            .join("\n");
            assert!(!all.contains(leaked), "{leaked} leaked: {all}");
        }
    }

    /// GH-100 TC-3: every pass is linear, also for the inputs that made the old ones quadratic.
    #[test]
    fn tc3_two_mebibytes_are_redacted_quickly() {
        const SIZE: usize = 2 << 20;
        let r = alexandra();
        let limit = if cfg!(debug_assertions) {
            std::time::Duration::from_secs(4)
        } else {
            std::time::Duration::from_millis(200)
        };
        for unit in [
            "basic ",
            "bearer ",
            "Authorization: ",
            "password=",
            "token:\"",
            "https://",
            "a@b://",
            r"C:\Users\",
            "alexandr ",
            "\\\"",
        ] {
            let input = unit.repeat(SIZE / unit.len());
            let started = std::time::Instant::now();
            let out = r.text(&input);
            let elapsed = started.elapsed();
            eprintln!("{unit:?}: {elapsed:?}");
            assert!(!out.is_empty());
            assert!(elapsed < limit, "{unit:?}: {elapsed:?}");
        }
    }

    /// GH-100 TC-4.
    #[test]
    fn tc4_credential_helper_registries_go_and_helper_names_stay() {
        let mut config = json!({
            "credHelpers": {
                "registry.corp.example": "ecr-login",
                "123456789012.dkr.ecr.eu-west-1.amazonaws.com": "ecr-login",
                "gcr.io": "gcloud",
            },
        });
        redactor().json(&mut config);
        let text = config.to_string();
        for host in ["corp.example", "123456789012", "gcr.io"] {
            assert!(!text.contains(host), "{host} leaked: {text}");
        }
        let helpers = config["credHelpers"].as_object().unwrap();
        assert_eq!(helpers.len(), 3);
        let mut names: Vec<&str> = helpers.values().filter_map(Value::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["ecr-login", "ecr-login", "gcloud"]);
        assert!(helpers.keys().all(|key| key.starts_with("<registry-")));
    }
}

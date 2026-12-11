//! Which names and values hold secrets. Shared by the GUI's environment masking and the
//! diagnostics bundle's redaction, so both hide the same things (GH-100).

/// Name parts that mark a variable as secret anywhere in its name, e.g. `PGPASSWORD`,
/// `dbPassword`, `GITHUB_TOKENS`.
const SECRET_PARTS: &[&str] = &[
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "PASS",
    "PWD",
    "SECRET",
    "TOKEN",
    "KEY",
    "CREDENTIAL",
    "AUTH",
    "PRIVATE",
    "SALT",
    "DSN",
];

/// Harmless words that contain a secret part. They are cut out of the name before matching, so
/// `KEYBOARD_LAYOUT` stays visible while `KEYBOARD_API_KEY` is still masked.
const HARMLESS_PARTS: &[&str] = &[
    "AUTHOR",
    "BYPASS",
    "COMPASS",
    "HOCKEY",
    "KEYBOARD",
    "KEYCLOAK",
    "KEYMAP",
    "KEYSPACE",
    "MONKEY",
    "PASSENGER",
    "PASSIVE",
    "PASSTHROUGH",
    "PASSPORT",
    "TOKENIZER",
];

/// Strong parts win over the harmless list: `AUTHORIZATION` holds a bearer token.
const STRONG_PARTS: &[&str] = &["AUTHORIZATION", "PASSWORD", "PASSPHRASE", "SECRET"];

/// Shell bookkeeping that matches a secret part but holds none.
const NOT_SECRET: &[&str] = &["PWD", "OLDPWD"];

/// `key=value` pairs inside a value that carry a secret, as in connection strings
/// (`Password=…;`, `AccountKey=…`) and query strings (`?password=…`). Lowercase.
const SECRET_PAIRS: &[&str] = &[
    "password=",
    "passwd=",
    "passphrase=",
    "secret=",
    "token=",
    "apikey=",
    "api_key=",
    "accountkey=",
    "sharedaccesskey=",
    "sharedaccesssignature=",
];

/// Short pair names that only count at the start of a pair, so `oldpwd=` is no match.
const SHORT_PAIRS: &[&str] = &["pwd=", "sig="];

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// A name such as an environment variable, a JSON key or a header whose value is a secret.
pub fn is_secret_name(name: &str) -> bool {
    let mut upper = name.as_bytes().to_ascii_uppercase();
    if NOT_SECRET.iter().any(|known| known.as_bytes() == upper) {
        return false;
    }
    if STRONG_PARTS
        .iter()
        .any(|part| contains(&upper, part.as_bytes()))
    {
        return true;
    }
    for harmless in HARMLESS_PARTS {
        let harmless = harmless.as_bytes();
        let mut at = 0;
        while at + harmless.len() <= upper.len() {
            if &upper[at..at + harmless.len()] == harmless {
                upper[at..at + harmless.len()].fill(b'_');
                at += harmless.len();
            } else {
                at += 1;
            }
        }
    }
    SECRET_PARTS
        .iter()
        .any(|part| contains(&upper, part.as_bytes()))
}

fn has_value(rest: &str) -> bool {
    rest.chars()
        .next()
        .is_some_and(|c| !matches!(c, ';' | '&' | ',' | '"' | '\'') && !c.is_whitespace())
}

/// A connection or query string with a secret pair, such as `Password=…;` or `?sig=…`.
pub fn has_secret_pair(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let long = SECRET_PAIRS.iter().any(|pair| {
        lower
            .match_indices(pair)
            .any(|(at, _)| has_value(&lower[at + pair.len()..]))
    });
    long || SHORT_PAIRS.iter().any(|pair| {
        lower.match_indices(pair).any(|(at, _)| {
            let starts_pair = lower[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
            starts_pair && has_value(&lower[at + pair.len()..])
        })
    })
}

/// The user info of a URL, found in `rest`, the text after `://` up to the URL's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserInfo {
    /// Where the user info ends: the position of the `@` before the host.
    pub end: usize,
    pub has_password: bool,
}

/// The user info of `scheme://user:password@host`. It reaches to the last `@`, because a
/// password may hold an unencoded `@`, `/` or `#`; a `host:port/path@x` or a `host/path@x` is
/// told apart by the `/` in its user or by its numeric port.
pub fn url_user_info(rest: &str) -> Option<UserInfo> {
    let end = rest.rfind('@')?;
    let info = &rest[..end];
    let is_delimiter = |c: char| matches!(c, '/' | '?' | '#');
    let Some((user, password)) = info.split_once(':') else {
        return (!info.is_empty() && !info.contains(is_delimiter)).then_some(UserInfo {
            end,
            has_password: false,
        });
    };
    if user.contains(is_delimiter) {
        return None;
    }
    if password.contains(is_delimiter) {
        let port = password.split(is_delimiter).next().unwrap_or_default();
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(UserInfo {
        end,
        has_password: !password.is_empty(),
    })
}

/// `scheme://user:password@host` carries a password even under a harmless name.
pub fn has_url_password(value: &str) -> bool {
    value.match_indices("://").any(|(at, _)| {
        let rest = &value[at + 3..];
        let rest = rest.split(char::is_whitespace).next().unwrap_or_default();
        url_user_info(rest).is_some_and(|info| info.has_password)
    })
}

/// An environment variable whose value should not be shown.
pub fn looks_secret(key: &str, value: &str) -> bool {
    !value.is_empty() && (is_secret_name(key) || has_secret_pair(value) || has_url_password(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_with_a_secret_part_are_secret() {
        for name in [
            "auth",
            "auths",
            "Authorization",
            "X-Registry-Auth",
            "identitytoken",
            "AWS_SECRET_ACCESS_KEY",
            "SECRET_KEY",
            "aws_session_token",
            "KEYBOARD_API_KEY",
            "proxy.http-password",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "author",
            "credsStore",
            "currentContext",
            "KEYBOARD_LAYOUT",
            "PWD",
            "PATH",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn user_info_reaches_to_the_last_at() {
        fn info(rest: &str) -> Option<(&str, bool)> {
            url_user_info(rest).map(|info| (&rest[..info.end], info.has_password))
        }
        assert_eq!(info("alice:pa/ss@host/x"), Some(("alice:pa/ss", true)));
        assert_eq!(info("alice:p#ss@host"), Some(("alice:p#ss", true)));
        assert_eq!(info("alice:p@ss@host"), Some(("alice:p@ss", true)));
        assert_eq!(info("git@host"), Some(("git", false)));
        assert_eq!(info(":pw@cache:6379"), Some((":pw", true)));
        assert_eq!(info("example.com/a@b"), None);
        assert_eq!(info("example.com:8080/a@b"), None);
        assert_eq!(info("host/path?q=a:b@c"), None);
        assert_eq!(info("host/x"), None);
    }
}

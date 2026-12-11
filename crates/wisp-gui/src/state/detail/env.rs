/// Name parts that mark a variable as secret, e.g. `DB_PASSWORD`, `GITHUB_TOKEN`, `API_KEY`.
const SECRET_WORDS: &[&str] = &[
    "PASSWORD",
    "PASSWD",
    "PASS",
    "PWD",
    "SECRET",
    "TOKEN",
    "KEY",
    "APIKEY",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTH",
    "PRIVATE",
    "SALT",
    "DSN",
];

/// Shell bookkeeping that matches a secret word but holds none.
const NOT_SECRET: &[&str] = &["PWD", "OLDPWD"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
    pub secret: bool,
}

/// `scheme://user:password@host` carries a password even under a harmless name.
fn has_url_password(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit_once('@').is_some_and(|(user_info, _)| {
        user_info
            .split_once(':')
            .is_some_and(|(_, p)| !p.is_empty())
    })
}

pub fn looks_secret(key: &str, value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    if NOT_SECRET.contains(&upper.as_str()) {
        return has_url_password(value);
    }
    upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| SECRET_WORDS.contains(&word))
        || has_url_password(value)
}

/// `Config.Env` entries (`KEY=value`), in the container's order.
pub fn parse(env: &[String]) -> Vec<EnvVar> {
    env.iter()
        .map(|entry| {
            let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
            EnvVar {
                key: key.to_owned(),
                value: value.to_owned(),
                secret: looks_secret(key, value),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_values_whose_names_look_secret() {
        for key in [
            "DB_PASSWORD",
            "POSTGRES_PASSWORD",
            "GITHUB_TOKEN",
            "api_key",
            "AWS_SECRET_ACCESS_KEY",
            "SENTRY_DSN",
            "MYSQL_ROOT_PASS",
            "app.secret",
        ] {
            assert!(looks_secret(key, "x"), "{key}");
        }
        for key in [
            "PATH",
            "HOME",
            "PWD",
            "KEYBOARD_LAYOUT",
            "TOKENIZER_PARALLELISM_X",
            "LANG",
        ] {
            assert!(!looks_secret(key, "x"), "{key}");
        }
        assert!(!looks_secret("DB_PASSWORD", ""), "nothing to hide");
    }

    #[test]
    fn masks_urls_with_a_password() {
        assert!(looks_secret(
            "DATABASE_URL",
            "postgres://app:hunter2@db:5432/app"
        ));
        assert!(!looks_secret("DATABASE_URL", "postgres://app@db:5432/app"));
        assert!(!looks_secret("HOMEPAGE", "https://example.com/a@b"));
    }

    #[test]
    fn splits_at_the_first_equals_sign() {
        let vars = parse(&["A=b=c".to_owned(), "EMPTY=".to_owned(), "BARE".to_owned()]);
        assert_eq!(
            vars,
            [
                EnvVar {
                    key: "A".to_owned(),
                    value: "b=c".to_owned(),
                    secret: false,
                },
                EnvVar {
                    key: "EMPTY".to_owned(),
                    value: String::new(),
                    secret: false,
                },
                EnvVar {
                    key: "BARE".to_owned(),
                    value: String::new(),
                    secret: false,
                },
            ],
        );
    }
}

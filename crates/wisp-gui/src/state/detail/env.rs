use serde_json::Value;
use wisp_core::secrets::looks_secret;

pub const MASK: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
    pub secret: bool,
}

fn split(entry: &str) -> (&str, &str) {
    entry.split_once('=').unwrap_or((entry, ""))
}

/// `Config.Env` entries (`KEY=value`), in the container's order.
pub fn parse(env: &[String]) -> Vec<EnvVar> {
    env.iter()
        .map(|entry| {
            let (key, value) = split(entry);
            EnvVar {
                key: key.to_owned(),
                value: value.to_owned(),
                secret: looks_secret(key, value),
            }
        })
        .collect()
}

/// Masks the secret values of `Config.Env` in an inspect document, for the Inspect tab and its
/// copy. The Env tab shows them on request.
pub fn mask_inspect(json: &mut Value) {
    let Some(Value::Array(env)) = json.pointer_mut("/Config/Env") else {
        return;
    };
    for entry in env {
        if let Value::String(text) = entry {
            let (key, value) = split(text);
            if looks_secret(key, value) {
                *text = format!("{key}={MASK}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// GH-97 TC-4.
    #[test]
    fn masks_secrets_by_name_and_by_value() {
        for (key, value) in [
            ("DB_PASSWORD", "x"),
            ("POSTGRES_PASSWORD", "x"),
            ("PGPASSWORD", "x"),
            ("GPG_PASSPHRASE", "x"),
            ("GITHUB_TOKEN", "x"),
            ("GITHUB_TOKENS", "x"),
            ("dbPassword", "x"),
            ("MYSQL_ROOTPASSWORD", "x"),
            ("MYSQL_ROOT_PASS", "x"),
            ("api_key", "x"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("SENTRY_DSN", "x"),
            ("app.secret", "x"),
            ("HTTP_AUTHORIZATION", "Bearer x"),
            ("KEYBOARD_API_KEY", "x"),
            ("DATABASE_URL", "postgres://app:hunter2@db:5432/app"),
            ("DATABASE_URL", "postgres://app:a/b@db:5432/app"),
            ("BROKERS", "amqp://a@h1, amqp://u:p@h2"),
            ("SQL", "Server=db;Database=app;User Id=sa;Password=hunter2;"),
            (
                "STORAGE",
                "DefaultEndpointsProtocol=https;AccountName=a;AccountKey=abc==;",
            ),
            (
                "BUS",
                "Endpoint=sb://x/;SharedAccessKeyName=n;SharedAccessKey=k",
            ),
            ("JDBC", "jdbc:mysql://db:3306/app?user=app&password=hunter2"),
            ("JAVA_OPTS", "-Xmx1g -Ddb.password=hunter2"),
            ("ODBC", "Driver={x};Server=db;Uid=sa;Pwd=hunter2"),
            ("BLOB", "https://a.blob.core.windows.net/c?sv=1&sig=abc"),
        ] {
            assert!(looks_secret(key, value), "{key}={value}");
        }
        for (key, value) in [
            ("PATH", "/usr/bin"),
            ("HOME", "/root"),
            ("PWD", "/app"),
            ("OLDPWD", "/"),
            ("KEYBOARD_LAYOUT", "de"),
            ("TOKENIZERS_PARALLELISM", "false"),
            ("AUTHOR_NAME", "me"),
            ("PASSENGER_APP_ENV", "production"),
            ("KEYCLOAK_URL", "https://auth.example.com"),
            ("LANG", "C.UTF-8"),
            ("DATABASE_URL", "postgres://app@db:5432/app"),
            ("HOMEPAGE", "https://example.com/a@b"),
            ("MIRROR", "https://example.com:8080/a@b"),
            ("SQL", "Server=db;Integrated Security=true;Password=;"),
            ("SHELL_STATE", "oldpwd=/"),
        ] {
            assert!(!looks_secret(key, value), "{key}={value}");
        }
        assert!(!looks_secret("DB_PASSWORD", ""), "nothing to hide");
    }

    #[test]
    fn masks_config_env_in_the_inspect_document() {
        let mut json = json!({
            "Config": {
                "Env": ["PATH=/usr/bin", "PGPASSWORD=hunter2", "URL=redis://:pw@cache:6379"],
                "Image": "postgres",
            },
        });
        mask_inspect(&mut json);
        assert_eq!(
            json,
            json!({
                "Config": {
                    "Env": ["PATH=/usr/bin", format!("PGPASSWORD={MASK}"), format!("URL={MASK}")],
                    "Image": "postgres",
                },
            }),
        );
        let mut without = json!({"Config": {}});
        mask_inspect(&mut without);
        assert_eq!(without, json!({"Config": {}}));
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

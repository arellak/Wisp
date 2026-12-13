//! Explicit requests to an operator-provided Ollama loopback service.
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpStream;

type Result<T> = std::result::Result<T, &'static str>;
const OFFLINE: &str = "Start a trusted, local-only Ollama runner on 127.0.0.1:11434 and retry.";
const INVALID: &str = "Unexpected reply from the local model runner.";
const SMALL: usize = 2 * 1024 * 1024;
const ADDRESS: &str = "127.0.0.1:11434";

async fn request(method: Method, path: &str, body: Value) -> Result<Value> {
    let stream = TcpStream::connect(ADDRESS).await.map_err(|_| OFFLINE)?;
    exchange(stream, method, path, body).await
}

async fn exchange(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    method: Method,
    path: &str,
    body: Value,
) -> Result<Value> {
    let (mut client, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| OFFLINE)?;
    let io = tokio::spawn(connection);
    let bytes = if body.is_null() {
        Bytes::new()
    } else {
        Bytes::from(body.to_string())
    };
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", ADDRESS)
        .header("content-type", "application/json")
        .header("connection", "close")
        .body(Full::new(bytes))
        .map_err(|_| INVALID)?;
    let reply = client.send_request(req).await.map_err(|_| OFFLINE)?;
    if !reply.status().is_success() {
        return Err(
            "Ollama rejected this action. Check the model, available memory and free disk space.",
        );
    }
    let body = Limited::new(reply.into_body(), SMALL)
        .collect()
        .await
        .map_err(|_| INVALID)?
        .to_bytes();
    io.abort();
    if body.is_empty() {
        return Ok(Value::Null);
    }
    let value: Value = serde_json::from_slice(&body).map_err(|_| INVALID)?;
    if value.get("error").is_some() {
        return Err("The runner reported a model error.");
    }
    Ok(value)
}

fn valid_name(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    (1..=128).contains(&model.len())
        && model.as_bytes()[0].is_ascii_alphanumeric()
        && model
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
        && model.matches(':').count() <= 1
        && !model.ends_with(':')
        && !lower.contains("cloud")
}

fn local(entry: &Value) -> Option<&str> {
    let name = entry["name"].as_str()?;
    (valid_name(name)
        && entry["remote_model"].is_null()
        && entry["remote_host"].is_null()
        && entry["size"].as_u64().is_some_and(|size| size > 0))
    .then_some(name)
}

fn inventory(models: &[Value]) -> String {
    const LIMIT: usize = 100;
    let mut lines = Vec::new();
    let mut count = 0;
    for item in models {
        let Some(name) = local(item) else { continue };
        count += 1;
        if count <= LIMIT {
            let size = item["size"].as_u64().unwrap_or_default();
            lines.push(format!("{name}    {:.1} MiB", size as f64 / 1048576.0));
        }
    }
    if count == 0 {
        return "No compatible local models in this list.".into();
    }
    if count > LIMIT {
        lines.insert(
            0,
            format!("Showing {LIMIT} of {count} compatible models. Enter a name and tag to manage another model."),
        );
    }
    lines.join("\n")
}

fn generation(model: &str, prompt: &str, stop: bool, cpu: bool) -> Value {
    if stop {
        return json!({"model":model, "keep_alive":0, "stream":false});
    }
    let mut body = json!({"model":model, "prompt":prompt, "stream":false,
        "options":{"num_ctx":2048,"num_predict":256}, "keep_alive":"5m"});
    if cpu {
        body["options"]["num_gpu"] = json!(0);
    }
    body
}

pub(super) async fn execute(action: &str, model: &str, prompt: &str, cpu: bool) -> Result<String> {
    if action != "list" && action != "running" && !valid_name(model) {
        return Err(
            "Use a local model name with an optional tag. Cloud models and custom registries are unsupported.",
        );
    }
    if action == "pull" {
        let response = request(
            Method::POST,
            "/api/pull",
            json!({"model":model,"stream":false}),
        )
        .await?;
        return if response["status"] == "success" {
            Ok("Download complete. Refresh the installed list.".into())
        } else {
            Err("Download was not confirmed. Check installed models.")
        };
    }
    let endpoint = if action == "running" {
        "/api/ps"
    } else {
        "/api/tags"
    };
    let data = request(Method::GET, endpoint, Value::Null).await?;
    let models = data["models"].as_array().ok_or(INVALID)?;
    if matches!(action, "list" | "running") {
        return Ok(inventory(models));
    }
    let name = if model.contains(':') {
        model.to_owned()
    } else {
        format!("{model}:latest")
    };
    if !models
        .iter()
        .any(|m| local(m).is_some_and(|n| n == name || n == model))
    {
        return Err("Choose an installed local model. Use Download to install it first.");
    }
    match action {
        "remove" => {
            request(Method::DELETE, "/api/delete", json!({"model":model})).await?;
            Ok("Model removed.".into())
        }
        "load" | "run" | "stop" => {
            let prompt = if action == "run" {
                if prompt.is_empty() || prompt.len() > 8192 {
                    return Err("Enter a prompt of up to 8 KiB.");
                }
                prompt
            } else {
                ""
            };
            let response = request(
                Method::POST,
                "/api/generate",
                generation(model, prompt, action == "stop", cpu),
            )
            .await?;
            if response["done"] != true {
                return Err(INVALID);
            }
            match action {
                "load" => Ok("Model loaded.".into()),
                "stop" => Ok("Model unloaded.".into()),
                _ => Ok(response["response"]
                    .as_str()
                    .ok_or(INVALID)?
                    .chars()
                    .take(16384)
                    .collect()),
            }
        }
        _ => Err("Unknown model action."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_entries_do_not_hide_installed_or_running_models() {
        let mut models = vec![json!({"name":"remote:cloud","size":1}); 100];
        assert_eq!(
            inventory(&models),
            "No compatible local models in this list.",
        );
        models.push(json!({"name":"demo:latest","size":1572864}));
        assert_eq!(inventory(&models), "demo:latest    1.5 MiB");
    }

    #[test]
    fn reports_only_compatible_models_beyond_the_display_limit() {
        let mut models: Vec<_> = (0..100)
            .map(|index| json!({"name":format!("demo{index}:1"),"size":1048576}))
            .collect();
        models.push(json!({"name":"hidden:latest","size":1,"remote_host":"other"}));
        let full = inventory(&models);
        assert_eq!(full.lines().count(), 100);
        assert!(full.contains("demo99:1"));
        models.push(json!({"name":"extra:latest","size":1}));
        let limited = inventory(&models);
        assert!(limited.starts_with("Showing 100 of 101 compatible models."));
        assert!(limited.ends_with(&full));
        assert!(!limited.contains("extra:latest"));
        assert!(!limited.contains("hidden:latest"));
    }

    #[tokio::test]
    async fn local_http_handles_offline_malformed_redirect_and_unload() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (status, data, expected) in [
            ("200 OK", r#"{"done":true}"#, true),
            ("200 OK", "bad response", false),
            ("302 Found", r#"{"done":true}"#, false),
        ] {
            let (stream, mut runner) = tokio::io::duplex(8192);
            let body = generation("demo", "", true, false);
            let text = body.to_string();
            let reply = async {
                let mut bytes = Vec::new();
                while !bytes.ends_with(text.as_bytes()) {
                    bytes.push(runner.read_u8().await.unwrap());
                }
                let request = String::from_utf8(bytes).unwrap();
                assert!(request.starts_with("POST /api/generate HTTP/1.1"));
                assert!(request.contains("127.0.0.1:11434"));
                let message = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                    data.len(),
                );
                runner.write_all(message.as_bytes()).await.unwrap();
            };
            let ((), response) =
                tokio::join!(reply, exchange(stream, Method::POST, "/api/generate", body));
            assert_eq!(response.is_ok(), expected);
        }
        let (stream, runner) = tokio::io::duplex(256);
        drop(runner);
        assert_eq!(
            exchange(stream, Method::GET, "/api/tags", Value::Null).await,
            Err(OFFLINE),
        );
    }

    #[test]
    fn limits_local_inference_and_explicitly_unloads() {
        let body = generation("demo", "hello", false, true);
        assert_eq!(body["options"]["num_gpu"], 0);
        assert_eq!(body["options"]["num_predict"], 256);
        let stop = generation("demo", "private", true, false);
        assert_eq!(stop["keep_alive"], 0);
        assert!(stop.get("prompt").is_none());
    }
    #[test]
    fn excludes_remote_entries_and_alternate_origins() {
        for name in [
            "",
            "x:cloud",
            "x:7b-cloud",
            "https://host/name",
            "registry/name",
            "--other",
            "x:",
        ] {
            assert!(!valid_name(name));
        }
        assert_eq!(
            local(&json!({"name":"example:1","size":20})),
            Some("example:1"),
        );
        assert!(local(&json!({"name":"example","size":20,"remote_host":"other"})).is_none());
    }
}

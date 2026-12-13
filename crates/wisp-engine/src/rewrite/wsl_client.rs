use serde_json::{Map, Value};
use wisp_platform::PathError;

use super::paths::field;
use super::{ApiRoute, MountType, Outcome, RequestRewriter, RewriteError};

/// For clients in another WSL distro, which reach Wisp through the WSL bridge (GH-225). Their
/// Linux paths name files in their own distro, which the engine cannot see; dockerd would
/// silently bind the engine distro's path of the same name instead. Windows drives under
/// `/mnt/<drive>` and the engine's Docker socket are the same on both sides.
pub struct WslClientRewriter;

const ENGINE_SOCKETS: [&str; 2] = ["/var/run/docker.sock", "/run/docker.sock"];

fn visible_to_engine(source: &str) -> bool {
    if ENGINE_SOCKETS.contains(&source.trim_end_matches('/')) {
        return true;
    }
    let Some(rest) = source.strip_prefix("/mnt/") else {
        return false;
    };
    let mut parts = rest.split('/');
    let drive = parts.next().unwrap_or("");
    drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() && parts.all(|part| part != "..")
}

fn private(source: &str) -> Option<PathError> {
    (source.starts_with('/') && !visible_to_engine(source)).then(|| PathError::WslPrivate {
        src: source.to_owned(),
    })
}

fn objects<'a>(
    object: &'a Map<String, Value>,
    name: &str,
) -> impl Iterator<Item = &'a Map<String, Value>> {
    field(object, name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn check_container(body: &Map<String, Value>) -> Result<(), RewriteError> {
    let Some(host) = field(body, "HostConfig").and_then(Value::as_object) else {
        return Ok(());
    };
    for spec in field(host, "Binds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(spec) = spec.as_str() else { continue };
        let source = spec.split(':').next().unwrap_or("");
        if let Some(reason) = private(source) {
            return Err(RewriteError::Bind {
                spec: spec.to_owned(),
                reason,
            });
        }
    }
    for mount in objects(host, "Mounts") {
        if field(mount, "Type").and_then(Value::as_str) != Some("bind") {
            continue;
        }
        let source = field(mount, "Source").and_then(Value::as_str).unwrap_or("");
        if let Some(reason) = private(source) {
            return Err(RewriteError::Mount {
                mount_type: MountType::Bind,
                reason,
            });
        }
    }
    Ok(())
}

/// `docker volume create --opt o=bind --opt device=/path`, which Compose writes for
/// `driver_opts`, binds a host folder as well.
fn check_volume(body: &Map<String, Value>) -> Result<(), RewriteError> {
    let Some(options) = field(body, "DriverOpts").and_then(Value::as_object) else {
        return Ok(());
    };
    let text = |name| field(options, name).and_then(Value::as_str).unwrap_or("");
    if !text("o")
        .split(',')
        .any(|option| matches!(option.trim(), "bind" | "rbind"))
    {
        return Ok(());
    }
    let device = text("device");
    match private(device) {
        Some(reason) => Err(RewriteError::VolumeDevice {
            device: device.to_owned(),
            reason,
        }),
        None => Ok(()),
    }
}

impl RequestRewriter for WslClientRewriter {
    fn handles(&self, route: ApiRoute) -> bool {
        matches!(route, ApiRoute::ContainerCreate | ApiRoute::VolumeCreate)
    }

    fn rewrite(&self, route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        let Some(body) = body.as_object() else {
            return Ok(Outcome::Unchanged);
        };
        match route {
            ApiRoute::ContainerCreate => check_container(body)?,
            ApiRoute::VolumeCreate => check_volume(body)?,
            _ => {}
        }
        Ok(Outcome::Unchanged)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn create(body: Value) -> Result<Outcome, RewriteError> {
        WslClientRewriter.rewrite(ApiRoute::ContainerCreate, &mut body.clone())
    }

    #[test]
    fn windows_drives_named_volumes_and_the_engine_socket_pass() {
        let body = json!({"HostConfig": {
            "Binds": [
                "/mnt/c/Users/dev/app:/app",
                "/mnt/d:/data:ro",
                "cache:/cache",
                "/var/run/docker.sock:/var/run/docker.sock",
            ],
            "Mounts": [
                {"Type": "bind", "Source": "/mnt/c/src", "Target": "/src"},
                {"Type": "volume", "Source": "data", "Target": "/data"},
                {"Type": "tmpfs", "Target": "/tmp"},
            ],
        }});
        assert_eq!(create(body).unwrap(), Outcome::Unchanged);
        assert_eq!(
            create(json!({"Image": "alpine"})).unwrap(),
            Outcome::Unchanged,
        );
    }

    #[test]
    fn paths_private_to_the_client_distro_are_refused() {
        for spec in [
            "/home/dev/app:/app",
            "/mnt/wsl/x:/x",
            "/mnt/c/../../home:/h",
            "/:/host",
        ] {
            let err = create(json!({"HostConfig": {"Binds": [spec]}})).unwrap_err();
            assert!(
                matches!(err.reason().unwrap(), PathError::WslPrivate { .. }),
                "{spec}",
            );
            assert!(err.to_string().contains("inside your WSL distro"), "{err}");
            assert_eq!(err.status(), 400);
        }
        let err = create(json!({"hostconfig": {"mounts": [
            {"type": "bind", "source": "/home/dev/src", "target": "/src"}
        ]}}))
        .unwrap_err();
        assert!(matches!(
            err,
            RewriteError::Mount {
                mount_type: MountType::Bind,
                ..
            },
        ));
    }

    #[test]
    fn bind_volumes_follow_the_same_rule() {
        let volume = |options: Value| {
            WslClientRewriter.rewrite(
                ApiRoute::VolumeCreate,
                &mut json!({"Name": "v", "DriverOpts": options}),
            )
        };
        assert!(volume(json!({"type": "none", "o": "bind", "device": "/home/dev/data"})).is_err());
        assert!(volume(json!({"type": "none", "o": "rbind,ro", "device": "/srv"})).is_err());
        for ok in [
            json!({"type": "none", "o": "bind", "device": "/mnt/c/data"}),
            json!({"type": "tmpfs", "o": "size=64m", "device": "tmpfs"}),
            json!({"type": "cifs", "o": "addr=server", "device": "//server/share"}),
        ] {
            assert_eq!(volume(ok).unwrap(), Outcome::Unchanged);
        }
    }

    #[test]
    fn only_creates_are_checked() {
        assert!(WslClientRewriter.handles(ApiRoute::ContainerCreate));
        assert!(WslClientRewriter.handles(ApiRoute::VolumeCreate));
        assert!(!WslClientRewriter.handles(ApiRoute::ServiceCreate));
    }
}

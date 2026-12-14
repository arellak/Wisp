use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ApiRoute {
    ContainerCreate,
    VolumeCreate,
    ServiceCreate,
    ServiceUpdate,
    ExecCreate,
}

impl ApiRoute {
    /// Matches like dockerd's router: on the percent-decoded path, after an optional
    /// `/v[0-9.]+` version prefix.
    pub fn parse(method: &str, target: &str) -> Option<Self> {
        if method != "POST" {
            return None;
        }
        let raw = target.split_once('?').map_or(target, |(path, _)| path);
        let path = percent_decode(raw)?;
        match strip_api_version(&path) {
            "/containers/create" => Some(Self::ContainerCreate),
            "/volumes/create" => Some(Self::VolumeCreate),
            "/services/create" => Some(Self::ServiceCreate),
            other => {
                let id_route = |prefix: &str, suffix: &str, route| {
                    other
                        .strip_prefix(prefix)
                        .and_then(|rest| rest.strip_suffix(suffix))
                        .filter(|id| !id.is_empty() && !id.contains('/'))
                        .map(|_| route)
                };
                id_route("/services/", "/update", Self::ServiceUpdate)
                    .or_else(|| id_route("/containers/", "/exec", Self::ExecCreate))
            }
        }
    }
}

/// A `POST /containers/{id}/start` or `/restart`; `docker run` creates and then starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerStart {
    /// The ID, ID prefix or name the client sent.
    pub container: String,
    pub restart: bool,
}

impl ContainerStart {
    pub fn parse(method: &str, target: &str) -> Option<Self> {
        if method != "POST" {
            return None;
        }
        let raw = target.split_once('?').map_or(target, |(path, _)| path);
        let path = percent_decode(raw)?;
        let rest = strip_api_version(&path).strip_prefix("/containers/")?;
        let (container, restart) = if let Some(container) = rest.strip_suffix("/start") {
            (container, false)
        } else {
            (rest.strip_suffix("/restart")?, true)
        };
        if container.is_empty() || container.contains('/') {
            return None;
        }
        Some(Self {
            container: container.to_owned(),
            restart,
        })
    }
}

/// `GET` or `HEAD /_ping`, the health probe clients and IDEs poll.
pub fn is_ping(method: &str, target: &str) -> bool {
    (method == "GET" || method == "HEAD") && path_is(target, "/_ping")
}

pub fn is_event_stream(method: &str, target: &str) -> bool {
    method == "GET" && path_is(target, "/events")
}

/// Requests that read or write image layers and leave page cache behind (#39): pulls, pushes,
/// builds and BuildKit sessions, image loads, saves and imports, commits, exports, archives
/// and prunes.
pub fn is_heavy(method: &str, target: &str) -> bool {
    let raw = target.split_once('?').map_or(target, |(path, _)| path);
    let Some(path) = percent_decode(raw) else {
        return false;
    };
    let path = strip_api_version(&path).trim_start_matches('/');
    let Some((resource, rest)) = path.split_once('/') else {
        return method == "POST" && matches!(path, "build" | "session" | "grpc" | "commit");
    };
    if method == "POST" && rest == "prune" {
        return true;
    }
    match (method, resource) {
        ("POST", "images") => {
            matches!(rest, "create" | "load") || rest.rsplit('/').next() == Some("push")
        }
        ("GET", "images") => rest.rsplit('/').next() == Some("get"),
        ("GET" | "PUT", "containers") => rest.split_once('/').is_some_and(|(_, action)| {
            action == "archive" || (method == "GET" && action == "export")
        }),
        _ => false,
    }
}

/// Paths longer than this are cut in a [`request_summary`].
const SUMMARY_PATH_CHARS: usize = 120;

/// `GET /containers/json` for `GET /v1.47/containers/json?all=1`: without the query, whose
/// values can be filters or credentials, and with a bounded path.
pub fn request_summary(method: &str, target: &str) -> String {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let path = strip_api_version(path);
    let mut summary = format!("{method} ");
    summary.extend(path.chars().take(SUMMARY_PATH_CHARS));
    if path.chars().nth(SUMMARY_PATH_CHARS).is_some() {
        summary.push('…');
    }
    summary
}

fn path_is(target: &str, expected: &str) -> bool {
    let raw = target.split_once('?').map_or(target, |(path, _)| path);
    percent_decode(raw).is_some_and(|path| strip_api_version(&path) == expected)
}

fn strip_api_version(path: &str) -> &str {
    let Some(rest) = path.strip_prefix("/v") else {
        return path;
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let version = &rest[..end];
    let is_version =
        !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if is_version { &rest[end..] } else { path }
}

/// `None` for a malformed escape or a result that is not UTF-8; Go's server rejects both.
fn percent_decode(path: &str) -> Option<Cow<'_, str>> {
    if !path.contains('%') {
        return Some(Cow::Borrowed(path));
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let high = char::from(hex[0]).to_digit(16)?;
            let low = char::from(hex[1]).to_digit(16)?;
            decoded.push(u8::try_from(high * 16 + low).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok().map(Cow::Owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_summaries_leave_out_version_and_query() {
        assert_eq!(
            request_summary("GET", "/v1.47/containers/json?all=1&filters=%7B%7D"),
            "GET /containers/json",
        );
        assert_eq!(request_summary("POST", "/build"), "POST /build");
        assert_eq!(request_summary("GET", "/vendor/x"), "GET /vendor/x");
        let long = format!("/containers/{}/json", "a".repeat(200));
        let summary = request_summary("GET", &long);
        assert_eq!(
            summary.chars().count(),
            "GET ".len() + SUMMARY_PATH_CHARS + 1,
        );
        assert!(summary.ends_with('…'), "{summary}");
    }

    #[test]
    fn matches_versioned_and_unversioned_paths() {
        let rows = [
            (
                "POST",
                "/containers/create",
                Some(ApiRoute::ContainerCreate),
            ),
            (
                "POST",
                "/v1.43/containers/create?name=app-1",
                Some(ApiRoute::ContainerCreate),
            ),
            (
                "POST",
                "/v1.24/volumes/create",
                Some(ApiRoute::VolumeCreate),
            ),
            ("POST", "/services/create", Some(ApiRoute::ServiceCreate)),
            (
                "POST",
                "/v1.47/services/abc123/update?version=4",
                Some(ApiRoute::ServiceUpdate),
            ),
            ("GET", "/containers/create", None),
            ("post", "/containers/create", None),
            ("POST", "/containers/create/", None),
            ("POST", "/vx.y/containers/create", None),
            ("POST", "/v/containers/create", None),
            ("POST", "/v1.4a/containers/create", None),
            ("POST", "/v1.43/containers/abc/start", None),
            ("POST", "/services//update", None),
            (
                "POST",
                "/v1.52/containers/app-1/exec",
                Some(ApiRoute::ExecCreate),
            ),
            ("POST", "/containers//exec", None),
            ("POST", "/containers/a/b/exec", None),
            ("GET", "/containers/app/exec", None),
            ("POST", "/services/a/b/update", None),
            ("POST", "/networks/create", None),
        ];
        for (method, target, expected) in rows {
            assert_eq!(
                ApiRoute::parse(method, target),
                expected,
                "{method} {target}",
            );
        }
    }

    #[test]
    fn container_starts_name_their_container() {
        let start = |container: &str, restart| {
            Some(ContainerStart {
                container: container.to_owned(),
                restart,
            })
        };
        for (method, target, expected) in [
            ("POST", "/containers/abc/start", start("abc", false)),
            (
                "POST",
                "/v1.52/containers/web-1/start?detachKeys=x",
                start("web-1", false),
            ),
            (
                "POST",
                "/v1.52/containers/%61pp/restart?t=3",
                start("app", true),
            ),
            ("GET", "/containers/abc/start", None),
            ("POST", "/containers//start", None),
            ("POST", "/containers/a/b/start", None),
            ("POST", "/containers/abc/stop", None),
            ("POST", "/exec/abc/start", None),
            ("POST", "/containers/start", None),
        ] {
            assert_eq!(
                ContainerStart::parse(method, target),
                expected,
                "{method} {target}",
            );
        }
    }

    #[test]
    fn pings_are_recognized_with_and_without_a_version() {
        for (method, target, expected) in [
            ("GET", "/_ping", true),
            ("HEAD", "/_ping", true),
            ("GET", "/v1.52/_ping?x=1", true),
            ("HEAD", "/%5Fping", true),
            ("POST", "/_ping", false),
            ("GET", "/_ping/x", false),
            ("GET", "/version", false),
            ("GET", "/vx/_ping", false),
        ] {
            assert_eq!(is_ping(method, target), expected, "{method} {target}");
        }
    }

    #[test]
    fn event_streams_are_recognized_with_and_without_a_version() {
        for (method, target, expected) in [
            ("GET", "/events", true),
            ("GET", "/v1.52/events?filters=%7B%7D", true),
            ("GET", "/%65vents", true),
            ("POST", "/events", false),
            ("GET", "/events/x", false),
            ("GET", "/containers/json", false),
        ] {
            assert_eq!(
                is_event_stream(method, target),
                expected,
                "{method} {target}",
            );
        }
    }

    #[test]
    fn heavy_requests_are_recognized() {
        for (method, target, expected) in [
            ("POST", "/v1.52/images/create?fromImage=alpine&tag=3", true),
            ("POST", "/images/load?quiet=1", true),
            ("POST", "/v1.52/build?t=app", true),
            ("POST", "/session", true),
            ("POST", "/grpc", true),
            ("POST", "/v1.52/build/prune", true),
            ("POST", "/images/prune", true),
            ("POST", "/containers/prune", true),
            ("POST", "/commit?container=abc", true),
            ("GET", "/images/get?names=alpine", true),
            ("GET", "/images/registry.example%2Fapp/get", true),
            ("POST", "/images/registry.example/app/push?tag=1", true),
            ("POST", "/images/push", true),
            ("GET", "/containers/abc/export", true),
            ("PUT", "/containers/abc/archive?path=%2Ftmp", true),
            ("GET", "/containers/abc/def/export", false),
            ("POST", "/containers/abc/prune", false),
            ("GET", "/images/a/get/more", false),
            ("GET", "/images/json", false),
            ("POST", "/containers/create", false),
            ("POST", "/containers/abc/start", false),
            ("GET", "/build", false),
            ("DELETE", "/images/alpine", false),
            ("POST", "/images/%zz/push", false),
        ] {
            assert_eq!(is_heavy(method, target), expected, "{method} {target}");
        }
    }

    #[test]
    fn three_part_versions_and_percent_encoded_paths_match() {
        let rows = [
            (
                "/v1.44.0/containers/create",
                Some(ApiRoute::ContainerCreate),
            ),
            ("/v1/containers/create", Some(ApiRoute::ContainerCreate)),
            ("/containers/%63reate", Some(ApiRoute::ContainerCreate)),
            (
                "/v1.44/%76olumes/create?x=%2F",
                Some(ApiRoute::VolumeCreate),
            ),
            (
                "/%761.44/containers/create",
                Some(ApiRoute::ContainerCreate),
            ),
            ("/services/a%2Fb/update", None),
            ("/containers/%6", None),
            ("/containers/%zzreate", None),
            ("/containers/%ffreate", None),
        ];
        for (target, expected) in rows {
            assert_eq!(ApiRoute::parse("POST", target), expected, "{target}");
        }
    }
}

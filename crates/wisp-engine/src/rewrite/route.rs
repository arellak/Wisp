#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ApiRoute {
    ContainerCreate,
    VolumeCreate,
    ServiceCreate,
    ServiceUpdate,
}

impl ApiRoute {
    pub fn parse(method: &str, target: &str) -> Option<Self> {
        if method != "POST" {
            return None;
        }
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        match strip_api_version(path) {
            "/containers/create" => Some(Self::ContainerCreate),
            "/volumes/create" => Some(Self::VolumeCreate),
            "/services/create" => Some(Self::ServiceCreate),
            other => other
                .strip_prefix("/services/")
                .and_then(|rest| rest.strip_suffix("/update"))
                .filter(|id| !id.is_empty() && !id.contains('/'))
                .map(|_| Self::ServiceUpdate),
        }
    }
}

fn strip_api_version(path: &str) -> &str {
    let Some(rest) = path.strip_prefix("/v") else {
        return path;
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let is_version = rest[..end]
        .split_once('.')
        .is_some_and(|(major, minor)| is_digits(major) && is_digits(minor));
    if is_version { &rest[end..] } else { path }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ("POST", "/v1.43/containers/abc/start", None),
            ("POST", "/services//update", None),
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
}

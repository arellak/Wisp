#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReferenceError {
    #[error("Enter an image reference, for example nginx:latest")]
    Empty,
    #[error("Image references contain no spaces")]
    Whitespace,
    #[error("Invalid repository {0:?}: use lowercase letters, digits and . _ - between slashes")]
    Repository(String),
    #[error(
        "Invalid tag {0:?}: use up to 128 letters, digits, . _ and -, not starting with . or -"
    )]
    Tag(String),
    #[error("Invalid digest {0:?}")]
    Digest(String),
    #[error("A tag cannot carry a digest")]
    DigestNotAllowed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReference {
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

pub const DOCKER_HUB: &str = "docker.io";

impl ImageReference {
    /// The reference to pull, in the short form the engine lists it under (`nginx:latest`):
    /// with a tag, `latest` when none was given, or with the digest. Without either, the engine
    /// would pull every tag of the repository.
    pub fn pull_name(&self) -> String {
        self.with_suffix(&self.familiar())
    }

    /// The fully qualified reference, as `docker pull` prints it: `docker.io/library/nginx:1.27`.
    pub fn canonical(&self) -> String {
        let (domain, path) = self.split();
        let path = if domain == DOCKER_HUB && !path.contains('/') {
            format!("library/{path}")
        } else {
            path.to_owned()
        };
        self.with_suffix(&format!("{domain}/{path}"))
    }

    /// The registry to log in to for this image.
    pub fn registry(&self) -> &str {
        self.split().0
    }

    /// The repository without `docker.io/` and `library/`, as the engine names Docker Hub images.
    pub fn familiar(&self) -> String {
        let (domain, path) = self.split();
        if domain != DOCKER_HUB {
            return self.repository.clone();
        }
        path.strip_prefix("library/")
            .filter(|rest| !rest.contains('/'))
            .unwrap_or(path)
            .to_owned()
    }

    fn split(&self) -> (&str, &str) {
        match self.repository.split_once('/') {
            Some((first, rest)) if is_domain(first) => match first {
                "index.docker.io" => (DOCKER_HUB, rest),
                _ => (first, rest),
            },
            _ => (DOCKER_HUB, &self.repository),
        }
    }

    fn with_suffix(&self, repository: &str) -> String {
        match (&self.tag, &self.digest) {
            (Some(tag), Some(digest)) => format!("{repository}:{tag}@{digest}"),
            (None, Some(digest)) => format!("{repository}@{digest}"),
            (Some(tag), None) => format!("{repository}:{tag}"),
            (None, None) => format!("{repository}:latest"),
        }
    }

    pub fn tag_or_latest(&self) -> &str {
        self.tag.as_deref().unwrap_or("latest")
    }
}

/// A simplified form of the distribution reference grammar the engine enforces: the engine
/// stays the authority, this only catches typos before a request.
pub fn parse(input: &str) -> Result<ImageReference, ReferenceError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ReferenceError::Empty);
    }
    if input.chars().any(char::is_whitespace) {
        return Err(ReferenceError::Whitespace);
    }
    let (name, digest) = match input.split_once('@') {
        Some((name, digest)) => {
            check_digest(digest)?;
            (name, Some(digest.to_owned()))
        }
        None => (input, None),
    };
    let last = name.rsplit('/').next().unwrap_or(name);
    let (repository, tag) = match last.rsplit_once(':') {
        Some((_, tag)) => {
            check_tag(tag)?;
            (&name[..name.len() - tag.len() - 1], Some(tag.to_owned()))
        }
        None => (name, None),
    };
    check_repository(repository)?;
    Ok(ImageReference {
        repository: repository.to_owned(),
        tag,
        digest,
    })
}

/// The target of `docker tag`: a repository with an optional tag, never a digest.
pub fn parse_tag_target(input: &str) -> Result<ImageReference, ReferenceError> {
    let reference = parse(input)?;
    if reference.digest.is_some() {
        return Err(ReferenceError::DigestNotAllowed);
    }
    Ok(reference)
}

fn check_tag(tag: &str) -> Result<(), ReferenceError> {
    let valid = !tag.is_empty()
        && tag.len() <= 128
        && !tag.starts_with(['.', '-'])
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        Ok(())
    } else {
        Err(ReferenceError::Tag(tag.to_owned()))
    }
}

fn check_digest(digest: &str) -> Result<(), ReferenceError> {
    let valid = digest.split_once(':').is_some_and(|(algorithm, hex)| {
        !algorithm.is_empty()
            && algorithm
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '+')
            && hex.len() >= 32
            && hex.chars().all(|c| c.is_ascii_hexdigit())
    });
    if valid {
        Ok(())
    } else {
        Err(ReferenceError::Digest(digest.to_owned()))
    }
}

fn check_repository(repository: &str) -> Result<(), ReferenceError> {
    let error = || ReferenceError::Repository(repository.to_owned());
    let mut components: Vec<&str> = repository.split('/').collect();
    let first = components.first().copied().unwrap_or_default();
    if components.len() > 1 && is_domain(first) {
        let (host, port) = first.split_once(':').unwrap_or((first, ""));
        let host_ok = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
        let port_ok = port.is_empty() || port.parse::<u16>().is_ok();
        if !host_ok || !port_ok || first.ends_with(':') {
            return Err(error());
        }
        components.remove(0);
    }
    let path_ok = components.iter().all(|component| {
        let edges_ok = component
            .chars()
            .next()
            .zip(component.chars().last())
            .is_some_and(|(a, z)| a.is_ascii_alphanumeric() && z.is_ascii_alphanumeric());
        edges_ok
            && component.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
            })
    });
    if path_ok { Ok(()) } else { Err(error()) }
}

/// `splitDockerDomain` of distribution/reference: the first component names a registry when it
/// has a dot or port, is `localhost`, or has uppercase letters.
fn is_domain(first: &str) -> bool {
    first.contains(['.', ':']) || first == "localhost" || first.chars().any(char::is_uppercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_common_references() {
        for (input, pull) in [
            ("nginx", "nginx:latest"),
            (" nginx:1.27 ", "nginx:1.27"),
            ("library/alpine:3.20", "alpine:3.20"),
            ("docker.io/library/alpine:3.20", "alpine:3.20"),
            ("index.docker.io/bitnami/redis", "bitnami/redis:latest"),
            ("localhost:5000/team/app", "localhost:5000/team/app:latest"),
            ("ghcr.io/acme/api:7.5-rc_1", "ghcr.io/acme/api:7.5-rc_1"),
            (
                "alpine@sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
                "alpine@sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
            ),
        ] {
            let reference = parse(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(reference.pull_name(), pull, "{input}");
        }
        let tagged = parse("localhost:5000/app").unwrap();
        assert_eq!(tagged.registry(), "localhost:5000");
        assert_eq!(tagged.repository, "localhost:5000/app");
        assert_eq!(tagged.tag_or_latest(), "latest");
    }

    #[test]
    fn rejects_typos() {
        assert_eq!(parse("  "), Err(ReferenceError::Empty));
        assert_eq!(parse("my image"), Err(ReferenceError::Whitespace));
        assert!(matches!(parse("Nginx"), Err(ReferenceError::Repository(_))));
        assert!(matches!(parse("nginx:"), Err(ReferenceError::Tag(_))));
        assert!(matches!(parse("nginx:-x"), Err(ReferenceError::Tag(_))));
        assert!(matches!(
            parse("app/-x"),
            Err(ReferenceError::Repository(_)),
        ));
        assert!(matches!(
            parse("alpine@sha256:xyz"),
            Err(ReferenceError::Digest(_)),
        ));
        assert_eq!(
            parse_tag_target(
                "alpine@sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d"
            ),
            Err(ReferenceError::DigestNotAllowed),
        );
    }

    #[test]
    fn names_the_registry_and_the_canonical_reference() {
        for (input, canonical, registry, familiar) in [
            (
                "nginx",
                "docker.io/library/nginx:latest",
                "docker.io",
                "nginx",
            ),
            (
                "bitnami/redis:7.2",
                "docker.io/bitnami/redis:7.2",
                "docker.io",
                "bitnami/redis",
            ),
            (
                "docker.io/library/alpine:3.20",
                "docker.io/library/alpine:3.20",
                "docker.io",
                "alpine",
            ),
            (
                "index.docker.io/library/alpine",
                "docker.io/library/alpine:latest",
                "docker.io",
                "alpine",
            ),
            (
                "ghcr.io/acme/api:1",
                "ghcr.io/acme/api:1",
                "ghcr.io",
                "ghcr.io/acme/api",
            ),
            (
                "localhost:5000/app",
                "localhost:5000/app:latest",
                "localhost:5000",
                "localhost:5000/app",
            ),
            (
                "docker.io/library/a/b",
                "docker.io/library/a/b:latest",
                "docker.io",
                "library/a/b",
            ),
        ] {
            let reference = parse(input).unwrap();
            assert_eq!(reference.canonical(), canonical, "{input}");
            assert_eq!(reference.registry(), registry, "{input}");
            assert_eq!(reference.familiar(), familiar, "{input}");
        }
        let pinned = parse(
            "nginx:1.27@sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
        )
        .unwrap();
        assert_eq!(
            pinned.canonical(),
            "docker.io/library/nginx:1.27@sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
        );
    }
}

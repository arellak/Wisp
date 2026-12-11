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

impl ImageReference {
    /// The reference to pull: with a tag, `latest` when none was given, or with the digest.
    /// Without either, the engine would pull every tag of the repository.
    pub fn pull_name(&self) -> String {
        match (&self.tag, &self.digest) {
            (_, Some(digest)) => match &self.tag {
                Some(tag) => format!("{}:{tag}@{digest}", self.repository),
                None => format!("{}@{digest}", self.repository),
            },
            (Some(tag), None) => format!("{}:{tag}", self.repository),
            (None, None) => format!("{}:latest", self.repository),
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
    let is_domain = components.len() > 1
        && (first.contains(['.', ':'])
            || first == "localhost"
            || first.chars().any(char::is_uppercase));
    if is_domain {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_common_references() {
        for (input, pull) in [
            ("nginx", "nginx:latest"),
            (" nginx:1.27 ", "nginx:1.27"),
            ("library/alpine:3.20", "library/alpine:3.20"),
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
}

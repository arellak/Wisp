use crate::state::reference::DOCKER_HUB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullFailure {
    NotFound,
    Denied,
    RateLimit,
    Network,
    Platform,
    Engine,
    Other,
}

const RATE_LIMIT: [&str; 3] = ["toomanyrequests", "rate limit", "429 too many requests"];

const DENIED: [&str; 7] = [
    "pull access denied",
    "unauthorized",
    "denied:",
    "authentication required",
    "insufficient_scope",
    "401 unauthorized",
    "403 forbidden",
];

const NETWORK: [&str; 16] = [
    "no such host",
    "dial tcp",
    "i/o timeout",
    "tls handshake timeout",
    "connection refused",
    "connection reset",
    "network is unreachable",
    "no route to host",
    "client.timeout exceeded",
    "context deadline exceeded",
    "request canceled while waiting for connection",
    "server misbehaving",
    "temporary failure in name resolution",
    "x509:",
    "proxyconnect",
    "unexpected eof",
];

const NOT_FOUND: [&str; 4] = ["manifest unknown", "name unknown", "not found", "404"];

impl PullFailure {
    /// Sorts an engine error by what the user can do about it. Docker Hub answers a pull of a
    /// repository that does not exist with "pull access denied", so that counts as denied.
    pub fn classify(message: &str) -> Self {
        let message = message.to_ascii_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|needle| message.contains(needle));
        if has(&RATE_LIMIT) {
            Self::RateLimit
        } else if has(&DENIED) {
            Self::Denied
        } else if message.contains("no matching manifest") {
            Self::Platform
        } else if has(&NETWORK) {
            Self::Network
        } else if has(&NOT_FOUND) {
            Self::NotFound
        } else {
            Self::Other
        }
    }

    pub fn title(self, registry: &str) -> String {
        match self {
            Self::NotFound => "No such image or tag".to_owned(),
            Self::Denied => format!("Access to the repository on {registry} was denied"),
            Self::RateLimit if registry == DOCKER_HUB => "Docker Hub rate limit reached".to_owned(),
            Self::RateLimit => format!("{registry} limits pulls right now"),
            Self::Network => format!("Cannot reach {registry}"),
            Self::Platform => "No build of this image for the engine".to_owned(),
            Self::Engine => "The engine did not start".to_owned(),
            Self::Other => "The pull failed".to_owned(),
        }
    }

    pub fn hint(self, registry: &str) -> String {
        match self {
            Self::NotFound => "Check the name and the tag. On Docker Hub, the Tags tab of the \
                               image lists the tags that exist."
                .to_owned(),
            Self::Denied => format!(
                "The repository does not exist, or it is private. Check the name, or log in to \
                 {registry} with an account that can read it.",
            ),
            Self::RateLimit if registry == DOCKER_HUB => "Docker Hub limits pulls without a \
                                                          login per IP address. Log in for a \
                                                          higher limit, or try again later."
                .to_owned(),
            Self::RateLimit => "Try again later, or log in for a higher limit.".to_owned(),
            Self::Network => "Check the network connection, VPN or proxy, then try again. The \
                              engine reaches registries through the Windows network."
                .to_owned(),
            Self::Platform => "The image has no variant for Linux on this CPU. Look for another \
                               tag, or an image built for linux/amd64 or linux/arm64."
                .to_owned(),
            Self::Engine => {
                "The Dashboard and Troubleshoot pages show why. Start the engine there, then \
                 pull again."
                    .to_owned()
            }
            Self::Other => String::new(),
        }
    }

    /// A login helps: the image may be private, or the registry may allow more pulls.
    pub fn offers_login(self) -> bool {
        matches!(self, Self::Denied | Self::RateLimit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_engine_errors() {
        for (message, failure) in [
            (
                "manifest for nginx:nope not found: manifest unknown: manifest unknown",
                PullFailure::NotFound,
            ),
            (
                "pull access denied for nosuch/thing, repository does not exist or may require \
                 'docker login': denied: requested access to the resource is denied",
                PullFailure::Denied,
            ),
            (
                "Head \"https://ghcr.io/v2/acme/private/manifests/1\": unauthorized",
                PullFailure::Denied,
            ),
            (
                "toomanyrequests: You have reached your unauthenticated pull rate limit. \
                 https://www.docker.com/increase-rate-limit",
                PullFailure::RateLimit,
            ),
            (
                "Get \"https://registry-1.docker.io/v2/\": dial tcp: lookup registry-1.docker.io \
                 on 10.255.255.254:53: no such host",
                PullFailure::Network,
            ),
            (
                "Get \"https://registry-1.docker.io/v2/\": net/http: request canceled while \
                 waiting for connection (Client.Timeout exceeded while awaiting headers)",
                PullFailure::Network,
            ),
            (
                "Get \"https://registry.example.com/v2/\": tls: failed to verify certificate: \
                 x509: certificate signed by unknown authority",
                PullFailure::Network,
            ),
            (
                "no matching manifest for linux/amd64 in the manifest list entries",
                PullFailure::Platform,
            ),
            ("invalid reference format", PullFailure::Other),
        ] {
            assert_eq!(PullFailure::classify(message), failure, "{message}");
        }
    }

    #[test]
    fn denied_and_rate_limits_offer_a_login() {
        assert!(PullFailure::Denied.offers_login());
        assert!(PullFailure::RateLimit.offers_login());
        assert!(!PullFailure::Network.offers_login());
        assert_eq!(
            PullFailure::RateLimit.title("docker.io"),
            "Docker Hub rate limit reached",
        );
        assert_eq!(
            PullFailure::Network.title("ghcr.io"),
            "Cannot reach ghcr.io",
        );
        assert!(
            PullFailure::Denied
                .hint("ghcr.io")
                .contains("log in to ghcr.io"),
        );
    }
}

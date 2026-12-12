use super::reference::{self, ImageReference, ReferenceError};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasteError {
    #[error(transparent)]
    Reference(#[from] ReferenceError),
    #[error("The docker {0} command names no image")]
    NoImage(String),
    #[error("Wisp reads docker pull, docker run and docker create commands, not docker {0}")]
    Command(String),
    #[error("This link is not an image page; paste the image name, for example nginx:1.27")]
    Link,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Text,
    Command(&'static str),
    Link(&'static str),
}

impl Source {
    pub fn note(self) -> String {
        match self {
            Self::Text => String::new(),
            Self::Command(verb) => format!("Read from the docker {verb} command"),
            Self::Link(site) => format!("Read from the {site} link"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pasted {
    /// The image as it was written in the pasted text.
    pub text: String,
    pub reference: ImageReference,
    pub source: Source,
}

/// Reads an image reference from what people copy: a reference, a `docker pull`/`run`/`create`
/// command, or a Docker Hub, GitHub Packages or Quay link.
pub fn normalize(input: &str) -> Result<Pasted, PasteError> {
    let line = first_line(input);
    let line = unquote(strip_prompt(&line));
    let (text, source) = if let Some(url) = web_address(line) {
        link(url)?
    } else {
        let words = words(line);
        let words = match words.split_first() {
            Some((sudo, rest)) if sudo == "sudo" => rest,
            _ => &words[..],
        };
        match words.split_first() {
            Some((program_name, args)) if program(program_name) => command(args)?,
            _ => (line.to_owned(), Source::Text),
        }
    };
    let reference = reference::parse(&text)?;
    Ok(Pasted {
        text,
        reference,
        source,
    })
}

/// Joins shell line continuations (bash `\`, PowerShell `` ` ``, cmd `^`) and keeps the first
/// non-empty line.
fn first_line(input: &str) -> String {
    let mut joined = input.replace("\r\n", "\n");
    for continuation in ["\\\n", "`\n", "^\n"] {
        joined = joined.replace(continuation, " ");
    }
    joined
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_owned()
}

fn strip_prompt(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix("PS ")
        && let Some((_, command)) = rest.split_once("> ")
    {
        return command.trim();
    }
    for prompt in ["$ ", "> ", "# "] {
        if let Some(rest) = line.strip_prefix(prompt) {
            return rest.trim();
        }
    }
    line
}

const QUOTES: [char; 7] = [
    '"', '\'', '`', '\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}',
];

fn unquote(mut text: &str) -> &str {
    loop {
        let trimmed = text.trim();
        let inner = trimmed
            .strip_prefix(QUOTES)
            .and_then(|rest| rest.strip_suffix(QUOTES));
        match inner {
            Some(inner) => text = inner,
            None => return trimmed,
        }
    }
}

/// Splits like a shell: on whitespace, with quoted parts kept together.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in line.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            None => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

fn program(word: &str) -> bool {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    matches!(name, "docker" | "podman" | "nerdctl")
}

/// `docker` options that come before the subcommand and take a value.
const GLOBAL_VALUES: [&str; 10] = [
    "--context",
    "-c",
    "--host",
    "-H",
    "--config",
    "--log-level",
    "-l",
    "--tlscacert",
    "--tlscert",
    "--tlskey",
];

const PULL_SWITCHES: [&str; 5] = [
    "-a",
    "--all-tags",
    "-q",
    "--quiet",
    "--disable-content-trust",
];

const RUN_SWITCHES: [&str; 16] = [
    "--detach",
    "--interactive",
    "--tty",
    "--rm",
    "--privileged",
    "--init",
    "--publish-all",
    "--read-only",
    "--sig-proxy",
    "--no-healthcheck",
    "--oom-kill-disable",
    "--quiet",
    "--disable-content-trust",
    "--use-api-socket",
    "--help",
    "--debug",
];

/// The one-letter switches of `docker run` and `docker create`, which combine like `-dit`.
const RUN_LETTERS: [char; 5] = ['d', 'i', 't', 'P', 'q'];

fn command(words: &[String]) -> Result<(String, Source), PasteError> {
    let mut rest = words;
    while let Some((word, tail)) = rest.split_first() {
        if !word.starts_with('-') {
            break;
        }
        rest = if GLOBAL_VALUES.contains(&word.as_str()) {
            tail.get(1..).unwrap_or_default()
        } else {
            tail
        };
    }
    let (verb, args) = match rest {
        [group, verb, args @ ..] if group == "image" && verb == "pull" => ("pull", args),
        [group, verb, args @ ..] if group == "container" && (verb == "run" || verb == "create") => {
            (if verb == "run" { "run" } else { "create" }, args)
        }
        [verb, args @ ..] if verb == "pull" => ("pull", args),
        [verb, args @ ..] if verb == "run" => ("run", args),
        [verb, args @ ..] if verb == "create" => ("create", args),
        [] => return Err(PasteError::NoImage("CLI".to_owned())),
        [other, ..] => return Err(PasteError::Command(other.clone())),
    };
    let image = if verb == "pull" {
        image_argument(args, |flag| PULL_SWITCHES.contains(&flag), &[])
    } else {
        image_argument(args, |flag| RUN_SWITCHES.contains(&flag), &RUN_LETTERS)
    };
    image
        .map(|image| (image.to_owned(), Source::Command(verb)))
        .ok_or_else(|| PasteError::NoImage(verb.to_owned()))
}

/// The first argument that is not an option or an option's value.
fn image_argument<'a>(
    args: &'a [String],
    switch: impl Fn(&str) -> bool,
    letters: &[char],
) -> Option<&'a str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next().map(String::as_str);
        }
        if let Some(long) = arg.strip_prefix("--") {
            if !long.contains('=') && !switch(arg) {
                args.next();
            }
            continue;
        }
        if let Some(short) = arg.strip_prefix('-').filter(|short| !short.is_empty()) {
            if switch(arg) {
                continue;
            }
            for (i, letter) in short.char_indices() {
                if letters.contains(&letter) {
                    continue;
                }
                if i + letter.len_utf8() == short.len() {
                    args.next();
                }
                break;
            }
            continue;
        }
        return Some(arg);
    }
    None
}

struct WebAddress<'a> {
    host: String,
    path: Vec<&'a str>,
    query: &'a str,
}

fn web_address(line: &str) -> Option<WebAddress<'_>> {
    let lower = line.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &line[8..]
    } else if lower.starts_with("http://") {
        &line[7..]
    } else if lower.starts_with("hub.docker.com/") || lower.starts_with("www.hub.docker.com/") {
        line
    } else {
        return None;
    };
    let rest = rest.split('#').next().unwrap_or_default();
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = address.split_once('/').unwrap_or((address, ""));
    Some(WebAddress {
        host: host.to_ascii_lowercase(),
        path: path.split('/').filter(|part| !part.is_empty()).collect(),
        query,
    })
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, value)| value)
        .filter(|value| !value.is_empty())
}

fn link(url: WebAddress<'_>) -> Result<(String, Source), PasteError> {
    let host = url.host.strip_prefix("www.").unwrap_or(&url.host);
    let path = url.path.as_slice();
    match host {
        "hub.docker.com" => {
            let (repository, rest) = match path {
                ["_", name, rest @ ..] => ((*name).to_owned(), rest),
                ["r", "library", name, rest @ ..] => ((*name).to_owned(), rest),
                ["r", namespace, name, rest @ ..] => (format!("{namespace}/{name}"), rest),
                ["layers", "library", name, tag, ..] => {
                    return Ok((format!("{name}:{tag}"), Source::Link("Docker Hub")));
                }
                ["layers", namespace, name, tag, ..] => {
                    return Ok((
                        format!("{namespace}/{name}:{tag}"),
                        Source::Link("Docker Hub"),
                    ));
                }
                _ => return Err(PasteError::Link),
            };
            let tag = match rest {
                ["tags", ..] => query_value(url.query, "name"),
                _ => None,
            };
            let text = match tag {
                Some(tag) => format!("{repository}:{tag}"),
                None => repository,
            };
            Ok((text, Source::Link("Docker Hub")))
        }
        "github.com" => match path {
            [owner, _, "pkgs", "container", name, ..]
            | [
                "users" | "orgs",
                owner,
                "packages",
                "container",
                "package",
                name,
                ..,
            ]
            | ["users" | "orgs", owner, "packages", "container", name, ..] => Ok((
                format!("ghcr.io/{}/{name}", owner.to_ascii_lowercase()),
                Source::Link("GitHub"),
            )),
            _ => Err(PasteError::Link),
        },
        "quay.io" => match path {
            ["repository", namespace, name, ..] => {
                let text = match query_value(url.query, "tag") {
                    Some(tag) => format!("quay.io/{namespace}/{name}:{tag}"),
                    None => format!("quay.io/{namespace}/{name}"),
                };
                Ok((text, Source::Link("Quay")))
            }
            _ => Err(PasteError::Link),
        },
        _ => Err(PasteError::Link),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d";

    fn pulled(input: &str) -> (String, String) {
        let pasted = normalize(input).unwrap_or_else(|e| panic!("{input:?}: {e}"));
        (pasted.reference.pull_name(), pasted.reference.canonical())
    }

    #[test]
    fn plain_references() {
        for (input, pull, canonical) in [
            ("nginx", "nginx:latest", "docker.io/library/nginx:latest"),
            ("nginx:1.27", "nginx:1.27", "docker.io/library/nginx:1.27"),
            (
                "  alpine:3.20\n",
                "alpine:3.20",
                "docker.io/library/alpine:3.20",
            ),
            (
                "\"alpine:3.20\"",
                "alpine:3.20",
                "docker.io/library/alpine:3.20",
            ),
            (
                "'alpine:3.20'",
                "alpine:3.20",
                "docker.io/library/alpine:3.20",
            ),
            (
                "`alpine:3.20`",
                "alpine:3.20",
                "docker.io/library/alpine:3.20",
            ),
            (
                "\u{201c}alpine:3.20\u{201d}",
                "alpine:3.20",
                "docker.io/library/alpine:3.20",
            ),
            (
                "ghcr.io/org/app:tag",
                "ghcr.io/org/app:tag",
                "ghcr.io/org/app:tag",
            ),
            (
                "bitnami/redis",
                "bitnami/redis:latest",
                "docker.io/bitnami/redis:latest",
            ),
            (
                "registry.example.com:5000/team/app:v2",
                "registry.example.com:5000/team/app:v2",
                "registry.example.com:5000/team/app:v2",
            ),
        ] {
            assert_eq!(
                pulled(input),
                (pull.to_owned(), canonical.to_owned()),
                "{input:?}",
            );
        }
        let (pull, canonical) = pulled(&format!("repo@{DIGEST}"));
        assert_eq!(pull, format!("repo@{DIGEST}"));
        assert_eq!(canonical, format!("docker.io/library/repo@{DIGEST}"));
        assert_eq!(normalize("nginx").unwrap().source, Source::Text);
    }

    #[test]
    fn docker_commands() {
        for (input, pull, verb) in [
            ("docker pull nginx:1.27", "nginx:1.27", "pull"),
            ("$ docker pull alpine:3.20", "alpine:3.20", "pull"),
            (
                "PS C:\\Users\\me> docker pull alpine:3.20",
                "alpine:3.20",
                "pull",
            ),
            (
                "docker image pull --platform linux/amd64 redis",
                "redis:latest",
                "pull",
            ),
            (
                "docker pull -q --platform=linux/arm64 redis:7",
                "redis:7",
                "pull",
            ),
            (
                "docker.exe pull ghcr.io/org/app:1",
                "ghcr.io/org/app:1",
                "pull",
            ),
            ("sudo docker pull nginx", "nginx:latest", "pull"),
            ("docker run nginx", "nginx:latest", "run"),
            (
                "docker run --rm -it -p 8080:80 -e A=b -v C:\\data:/data nginx:1.27 nginx -g 'daemon off;'",
                "nginx:1.27",
                "run",
            ),
            (
                "docker run -dit --name web alpine:3.20 sh",
                "alpine:3.20",
                "run",
            ),
            ("docker run -dp 80:80 nginx", "nginx:latest", "run"),
            ("docker run -p80:80 nginx", "nginx:latest", "run"),
            (
                "docker run --entrypoint /bin/sh alpine",
                "alpine:latest",
                "run",
            ),
            (
                "docker run --network=host --pull always nginx",
                "nginx:latest",
                "run",
            ),
            ("docker run -- alpine", "alpine:latest", "run"),
            ("docker container run -d redis", "redis:latest", "run"),
            (
                "docker create --name db postgres:16",
                "postgres:16",
                "create",
            ),
            (
                "docker --context wisp run -d \"nginx:1.27\"",
                "nginx:1.27",
                "run",
            ),
            (
                "docker run -d \\\n  -p 8080:80 \\\n  nginx:1.27",
                "nginx:1.27",
                "run",
            ),
            (
                "docker run -d `\r\n  -p 8080:80 `\r\n  nginx:1.27",
                "nginx:1.27",
                "run",
            ),
            (
                "podman pull quay.io/podman/hello",
                "quay.io/podman/hello:latest",
                "pull",
            ),
        ] {
            let pasted = normalize(input).unwrap_or_else(|e| panic!("{input:?}: {e}"));
            assert_eq!(pasted.reference.pull_name(), pull, "{input:?}");
            assert_eq!(pasted.source, Source::Command(verb), "{input:?}");
        }
        assert_eq!(
            normalize("docker run -d nginx").unwrap().source.note(),
            "Read from the docker run command",
        );
    }

    #[test]
    fn web_links() {
        for (input, pull, site) in [
            (
                "https://hub.docker.com/_/nginx",
                "nginx:latest",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/_/nginx/",
                "nginx:latest",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/_/alpine/tags?name=3.20",
                "alpine:3.20",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/_/alpine/tags?page=1&name=3.20",
                "alpine:3.20",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/r/bitnami/redis",
                "bitnami/redis:latest",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/r/bitnami/redis/tags?name=7.2",
                "bitnami/redis:7.2",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/r/library/nginx",
                "nginx:latest",
                "Docker Hub",
            ),
            (
                "https://hub.docker.com/layers/library/nginx/1.27/images/sha256-abc",
                "nginx:1.27",
                "Docker Hub",
            ),
            ("hub.docker.com/_/redis", "redis:latest", "Docker Hub"),
            (
                "HTTPS://HUB.DOCKER.COM/_/redis#readme",
                "redis:latest",
                "Docker Hub",
            ),
            (
                "https://github.com/Acme/api/pkgs/container/api",
                "ghcr.io/acme/api:latest",
                "GitHub",
            ),
            (
                "https://github.com/orgs/acme/packages/container/package/api",
                "ghcr.io/acme/api:latest",
                "GitHub",
            ),
            (
                "https://quay.io/repository/podman/hello?tab=tags&tag=latest",
                "quay.io/podman/hello:latest",
                "Quay",
            ),
        ] {
            let pasted = normalize(input).unwrap_or_else(|e| panic!("{input:?}: {e}"));
            assert_eq!(pasted.reference.pull_name(), pull, "{input:?}");
            assert_eq!(pasted.source, Source::Link(site), "{input:?}");
        }
    }

    #[test]
    fn rejects_what_is_not_an_image() {
        assert_eq!(
            normalize("   "),
            Err(PasteError::Reference(ReferenceError::Empty)),
        );
        assert_eq!(
            normalize("hello world"),
            Err(PasteError::Reference(ReferenceError::Whitespace)),
        );
        assert!(matches!(
            normalize("Nginx"),
            Err(PasteError::Reference(ReferenceError::Repository(_))),
        ));
        assert!(matches!(
            normalize("nginx:"),
            Err(PasteError::Reference(ReferenceError::Tag(_))),
        ));
        assert_eq!(
            normalize("docker run -d"),
            Err(PasteError::NoImage("run".to_owned())),
        );
        assert_eq!(
            normalize("docker pull"),
            Err(PasteError::NoImage("pull".to_owned())),
        );
        assert_eq!(
            normalize("docker compose up -d"),
            Err(PasteError::Command("compose".to_owned())),
        );
        assert_eq!(
            normalize("docker"),
            Err(PasteError::NoImage("CLI".to_owned())),
        );
        assert_eq!(
            normalize("https://example.com/nginx"),
            Err(PasteError::Link),
        );
        assert_eq!(
            normalize("https://hub.docker.com/search?q=nginx"),
            Err(PasteError::Link),
        );
        assert!(matches!(
            normalize("https://hub.docker.com/_/alpine/tags?name=bad tag"),
            Err(PasteError::Reference(_)),
        ));
    }
}

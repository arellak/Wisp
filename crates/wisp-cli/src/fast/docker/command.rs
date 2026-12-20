//! Recognize a complete invocation before opening a pipe. Docker owns every
//! option or positional form outside this small grammar.

use hyper::Method;
use serde_json::{Value, json};

use super::display::Template;

mod mounts;
mod service;
#[cfg(test)]
mod tests;

pub(super) enum Command {
    Stats(super::stats::Plan),
    List(List),
    CreateVolume(Value),
    Info(Template),
    Inspect {
        paths: Vec<String>,
        template: Option<Template>,
    },
    Port {
        path: String,
        private: u16,
    },
    Change {
        method: Method,
        path: String,
        name: String,
    },
    Create(Create),
    Exec {
        name: String,
        argv: Vec<String>,
        tty: bool,
    },
}

pub(super) enum Pipe {
    Exec { name: String, argv: Vec<String> },
    Run(Create),
}

impl Pipe {
    pub fn parse(words: &[String]) -> Option<Self> {
        Self::transfer(words, true)
    }

    pub fn transfer(words: &[String], stdin: bool) -> Option<Self> {
        if words.iter().any(|word| word.contains('\0')) {
            return None;
        }
        let (verb, rest) = words.split_first()?;
        match verb.as_str() {
            "exec" => {
                let rest = if stdin {
                    let (flag, rest) = rest.split_first()?;
                    if !matches!(flag.as_str(), "-i" | "--interactive") {
                        return None;
                    }
                    rest
                } else {
                    rest
                };
                let (target, argv) = rest.split_first()?;
                if !name(target) || argv.first()?.is_empty() {
                    return None;
                }
                Some(Self::Exec {
                    name: target.clone(),
                    argv: argv.to_vec(),
                })
            }
            "run" => create(Invocation::Stream { stdin }, rest).map(Self::Run),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Container,
    Image,
    Network,
    Volume,
}

pub(super) struct List {
    pub kind: Kind,
    pub all: bool,
    pub quiet: bool,
    pub full: bool,
    pub field: Option<String>,
}

pub(super) struct Create {
    pub path: String,
    pub body: Value,
    pub image: String,
    pub pull_if_missing: bool,
    pub run: bool,
    pub detached: bool,
}

pub(super) fn name(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn positive_decimal(value: &str) -> Option<u32> {
    if value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(super) fn port_number(value: &str) -> Option<u16> {
    u16::try_from(positive_decimal(value)?).ok()
}

// Docker uses just HostConfig.NetworkMode for one explicit network without
// endpoint options. Leave advanced syntax and reserved modes to docker.exe.
fn network_mode(value: &str) -> bool {
    if let Some(target) = value.strip_prefix("container:") {
        return name(target);
    }
    name(value)
        && !["host", "default", "container"]
            .iter()
            .any(|mode| value.eq_ignore_ascii_case(mode))
}

pub(super) fn image_reference(value: &str) -> bool {
    value.split('/').all(|segment| {
        !matches!(segment, "" | "." | "..")
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b':' | b'@'))
    }) && !value.starts_with('-')
}

impl Kind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "container" => Some(Self::Container),
            "image" => Some(Self::Image),
            "network" => Some(Self::Network),
            "volume" => Some(Self::Volume),
            _ => None,
        }
    }

    fn inspect_path(self, target: &str) -> Option<String> {
        match self {
            Self::Container if name(target) => Some(format!("/containers/{target}/json")),
            Self::Image if image_reference(target) => Some(format!("/images/{target}/json")),
            Self::Network if name(target) => Some(format!("/networks/{target}")),
            Self::Volume if name(target) => Some(format!("/volumes/{target}")),
            _ => None,
        }
    }
}

impl List {
    pub fn path(&self) -> &'static str {
        match self.kind {
            Kind::Container if self.all => "/containers/json?all=1",
            Kind::Container => "/containers/json",
            Kind::Image if self.all => "/images/json?all=1",
            Kind::Image => "/images/json",
            Kind::Network => "/networks",
            Kind::Volume => "/volumes",
        }
    }

    fn parse(kind: Kind, args: &[String]) -> Option<Command> {
        let mut list = Self {
            kind,
            all: false,
            quiet: false,
            full: false,
            field: None,
        };
        let mut words = args.iter().map(String::as_str);
        while let Some(word) = words.next() {
            match word {
                "-q" | "--quiet" => list.quiet = true,
                "--no-trunc" if kind != Kind::Volume => list.full = true,
                "-a" | "--all" | "-aq" | "-qa" if matches!(kind, Kind::Container | Kind::Image) => {
                    list.all = true;
                    list.quiet |= word.contains('q');
                }
                _ => {
                    let value = option(word, &mut words, &["--format"])?;
                    let field = value.strip_prefix("{{")?.strip_suffix("}}")?.trim();
                    let supported = match kind {
                        Kind::Container => {
                            matches!(field, ".ID" | ".Names" | ".Image" | ".Status" | ".State")
                        }
                        Kind::Image => matches!(field, ".ID" | ".Repository" | ".Tag"),
                        Kind::Network => matches!(field, ".ID" | ".Name" | ".Driver" | ".Scope"),
                        Kind::Volume => matches!(field, ".Name" | ".Driver"),
                    };
                    if !supported || list.field.is_some() {
                        return None;
                    }
                    list.field = Some(field[1..].to_owned());
                }
            }
        }
        if list.quiet && list.field.is_some() {
            return None;
        }
        Some(Command::List(list))
    }
}

pub(super) fn option<'a>(
    word: &'a str,
    words: &mut impl Iterator<Item = &'a str>,
    keys: &[&str],
) -> Option<&'a str> {
    if let Some((key, value)) = word.split_once('=') {
        keys.contains(&key).then_some(value)
    } else if keys.contains(&word) {
        words.next()
    } else {
        None
    }
}

pub(super) fn label(labels: &mut serde_json::Map<String, Value>, value: &str) -> Option<()> {
    let (key, value) = value.split_once('=').unwrap_or((value, ""));
    if !name(key)
        || value.chars().any(char::is_control)
        || labels.insert(key.to_owned(), json!(value)).is_some()
    {
        return None;
    }
    Some(())
}

fn inspect(mut kind: Option<Kind>, args: &[String]) -> Option<Command> {
    let generic = kind.is_none();
    let mut verbose = false;
    let mut template = None;
    let mut target = None;
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if let Some(value) = option(word, &mut words, &["--format", "-f"]) {
            if template.is_some() {
                return None;
            }
            template = Some(Template::parse(value)?);
        } else if let Some(value) = option(word, &mut words, &["--type"]) {
            if !generic || kind.is_some() {
                return None;
            }
            kind = Some(Kind::parse(value)?);
        } else if !generic
            && kind == Some(Kind::Network)
            && !verbose
            && matches!(word, "-v" | "--verbose")
        {
            verbose = true;
        } else if word.starts_with('-') || target.replace(word).is_some() {
            return None;
        }
    }
    let target = target?;
    let paths = if let Some(kind) = kind {
        let mut path = kind.inspect_path(target)?;
        if verbose {
            path.push_str("?verbose=true");
        }
        vec![path]
    } else {
        [Kind::Container, Kind::Image, Kind::Network, Kind::Volume]
            .into_iter()
            .filter_map(|kind| kind.inspect_path(target))
            .collect()
    };
    (!paths.is_empty()).then_some(Command::Inspect { paths, template })
}

fn change(verb: &str, args: &[String]) -> Option<Command> {
    let mut target = None;
    let mut time = None;
    let mut force = false;
    let mut volumes = false;
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if verb == "rm" && matches!(word, "-f" | "--force" | "-v" | "--volumes" | "-fv" | "-vf") {
            force |= matches!(word, "-f" | "--force" | "-fv" | "-vf");
            volumes |= matches!(word, "-v" | "--volumes" | "-fv" | "-vf");
        } else if name(word) && target.is_none() {
            target = Some(word);
        } else if matches!(verb, "stop" | "restart") && time.is_none() {
            let seconds = option(word, &mut words, &["-t", "--timeout", "--time"])?;
            time = Some(seconds.parse::<u32>().ok()?);
        } else {
            return None;
        }
    }
    let target = target?;
    let (method, path) = if verb == "rm" {
        let query = match (force, volumes) {
            (true, true) => "?force=1&v=1",
            (true, false) => "?force=1",
            (false, true) => "?v=1",
            (false, false) => "",
        };
        (Method::DELETE, format!("/containers/{target}{query}"))
    } else {
        let query = time.map(|t| format!("?t={t}")).unwrap_or_default();
        (Method::POST, format!("/containers/{target}/{verb}{query}"))
    };
    Some(Command::Change {
        method,
        path,
        name: target.to_owned(),
    })
}

#[derive(Clone, Copy)]
enum Invocation {
    Create,
    Run,
    Stream { stdin: bool },
}

fn create(mode: Invocation, args: &[String]) -> Option<Create> {
    let run = !matches!(mode, Invocation::Create);
    let local_only = matches!(mode, Invocation::Stream { .. });
    let pipe = matches!(mode, Invocation::Stream { stdin: true });
    let mut host = json!({});
    let mut aliases = Vec::new();
    let mut mounts = mounts::Mounts::default();
    let mut service = service::Options::default();
    let mut path = "/containers/create".to_owned();
    let mut pull_if_missing = !local_only;
    let mut interactive = false;
    let mut detached = false;
    let mut remove = false;
    let mut words = args.iter().map(String::as_str);
    let image = loop {
        let word = words.next()?;
        if !word.starts_with('-') {
            break word;
        }
        if word == "--" {
            break words.next()?;
        }
        if pipe && !interactive && matches!(word, "-i" | "--interactive") {
            interactive = true;
        } else if matches!(mode, Invocation::Run) && matches!(word, "-d" | "--detach") {
            detached = true;
        } else if word == "--init" {
            host["Init"] = Value::Bool(true);
        } else if word == "--rm" {
            remove = true;
            host["AutoRemove"] = Value::Bool(true);
        } else if let Some(value) = option(word, &mut words, &["-v", "--volume"]) {
            mounts.volume(value)?;
        } else if let Some(value) = option(word, &mut words, &["--mount"]) {
            mounts.mount(value)?;
        } else if let Some(value) = option(word, &mut words, &["--name"]) {
            if !name(value) || path.contains('?') {
                return None;
            }
            path.push_str("?name=");
            path.push_str(value);
        } else if let Some(value) = option(word, &mut words, &["--network", "--net"]) {
            if !host["NetworkMode"].is_null() || !network_mode(value) {
                return None;
            }
            host["NetworkMode"] = json!(value);
        } else if let Some(value) = option(word, &mut words, &["--network-alias"]) {
            if !name(value) {
                return None;
            }
            aliases.push(value);
        } else if let Some(value) = option(word, &mut words, &["--runtime"]) {
            if !name(value) {
                return None;
            }
            host["Runtime"] = json!(value);
        } else if let Some(value) = option(word, &mut words, &["--pull"]) {
            pull_if_missing = match value {
                "missing" if !local_only => true,
                "never" => false,
                _ => return None,
            };
        } else if !local_only {
            service.parse(word, &mut words)?;
        } else {
            return None;
        }
    };
    if !image_reference(image) || (run && !remove && !detached) || pipe != interactive {
        return None;
    }
    mounts.apply(&mut host);
    let mut body = json!({
        "Image":image,
        "HostConfig":host,
        "AttachStdout":!detached,
        "AttachStderr":!detached,
    });
    service.apply(&mut body)?;
    if !aliases.is_empty() {
        let network = host["NetworkMode"].as_str()?;
        if !name(network) || matches!(network, "bridge" | "none") {
            return None;
        }
        body["NetworkingConfig"] = json!({"EndpointsConfig": {(network): {"Aliases": aliases}}});
    }
    if interactive {
        body["AttachStdin"] = json!(true);
        body["OpenStdin"] = json!(true);
        body["StdinOnce"] = json!(true);
    }
    let argv: Vec<_> = words.collect();
    if !argv.is_empty() {
        body["Cmd"] = json!(argv);
    }
    Some(Create {
        path,
        body,
        image: image.to_owned(),
        pull_if_missing,
        run,
        detached,
    })
}

impl Command {
    pub fn parse(words: &[String]) -> Option<Self> {
        if words.iter().any(|word| word.contains('\0')) {
            return None;
        }
        let (first, rest) = words.split_first()?;
        let (kind, verb, args) = if let Some(kind) = Kind::parse(first) {
            let (verb, args) = rest.split_first()?;
            (Some(kind), verb.as_str(), args)
        } else {
            (None, first.as_str(), rest)
        };
        match (kind, verb) {
            (None, "ps") => List::parse(Kind::Container, args),
            (None, "images") => List::parse(Kind::Image, args),
            (None, "info") => {
                let mut words = args.iter().map(String::as_str);
                let format = option(words.next()?, &mut words, &["--format", "-f"])?;
                if words.next().is_some() {
                    return None;
                }
                Template::parse(format).map(Self::Info)
            }
            (Some(resource), "ls" | "list") => List::parse(resource, args),
            (_, "inspect") => inspect(kind, args),
            (Some(Kind::Volume), "create") => mounts::create_volume(args).map(Self::CreateVolume),
            (Some(Kind::Volume), "rm") => {
                let [volume] = args else { return None };
                if !mounts::volume_name(volume) {
                    return None;
                }
                Some(Self::Change {
                    method: Method::DELETE,
                    path: format!("/volumes/{volume}"),
                    name: volume.clone(),
                })
            }
            (Some(Kind::Image | Kind::Network | Kind::Volume), _) => None,
            (_, "port") => {
                let [target, port] = args else { return None };
                Some(Self::Port {
                    path: Kind::Container.inspect_path(target)?,
                    private: port_number(port.strip_suffix("/tcp").unwrap_or(port))?,
                })
            }
            (_, "stats") => super::stats::Plan::parse(args).map(Command::Stats),
            (_, "rm" | "start" | "stop" | "restart" | "pause" | "unpause") => change(verb, args),
            (_, "create") => create(Invocation::Create, args).map(Self::Create),
            (_, "run") => create(Invocation::Run, args).map(Self::Create),
            (_, "exec") => {
                let (tty, args) = match args {
                    [flag, rest @ ..] if matches!(flag.as_str(), "-t" | "--tty") => (true, rest),
                    _ => (false, args),
                };
                let (target, argv) = args.split_first()?;
                if !name(target) || argv.first()?.is_empty() {
                    return None;
                }
                Some(Self::Exec {
                    name: target.clone(),
                    argv: argv.to_vec(),
                    tty,
                })
            }
            _ => None,
        }
    }
}

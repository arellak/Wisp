//! Accelerate only quiet, offline builds with an exact list of small inputs.
//! No directory walk or partial implementation of Docker's ignore rules.

use std::{
    env, fs, io,
    path::{Component, Path, PathBuf, Prefix},
};

use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use wisp_platform::{
    DriveLetter,
    drives::{DriveState, drive_state, open_directory, redirected},
};

use super::{Archive, Engine, Output, Target, command};
use context::Input;

mod context;
#[cfg(test)]
mod tests;

const MAX_FILE: u64 = 64 * 1024;
const MAX_CONTEXT: u64 = 32 * 1024 * 1024;
const MAX_SOURCES: usize = 8;

pub(super) struct Plan {
    root: PathBuf,
    target: Target,
    no_cache: bool,
}

pub(super) struct Build {
    base: String,
    target: Target,
    archive: Archive,
}

impl Plan {
    pub(super) fn parse(cwd: &str, args: &[String]) -> Option<Self> {
        let (path, flags) = args.split_last()?;
        let (mut quiet, mut no_cache, mut isolated, mut load) = (false, false, false, false);
        let mut tag = None;
        let mut flags = flags.iter().map(String::as_str);
        while let Some(flag) = flags.next() {
            match flag {
                "-q" | "--quiet" if !quiet => quiet = true,
                "-t" | "--tag" if tag.is_none() => tag = Some(flags.next()?),
                "--no-cache" if !no_cache => no_cache = true,
                "--load" if !load => load = true,
                "--network=none" if !isolated => isolated = true,
                "--network" if !isolated && flags.next()? == "none" => isolated = true,
                _ => return None,
            }
        }
        let tag = tag?;
        if !quiet || !simple_image(tag) || !Path::new(cwd).is_absolute() {
            return None;
        }
        let input = Path::new(path);
        if path.is_empty()
            || path.starts_with(['-', '~'])
            || path.starts_with("github.com/")
            || path.starts_with("//")
            || path.starts_with(r"\\")
            || (!input.is_absolute() && (input.has_root() || path.contains(':')))
        {
            return None;
        }
        Some(Self {
            root: Path::new(cwd).join(input),
            target: Target::new(tag, no_cache, false, isolated).ok()?,
            no_cache,
        })
    }

    pub(super) fn prepare(self) -> Option<Build> {
        if env::var_os("WISP_FAST_EGRESS")? != "0" {
            return None;
        }
        let home = PathBuf::from(env::var_os("WISP_HOME")?);
        let resources = PathBuf::from(env::var_os("WISP_RESOURCES")?);
        if Path::new(&env::var_os("DOCKER_CONFIG")?) != home.join("docker") {
            return None;
        }
        original_profile(&home, &resources, &env::current_exe().ok()?)?;
        self.pack()
    }

    fn pack(self) -> Option<Build> {
        let _ancestors = local_directory(&self.root)?;
        let (base, data) = context::pack(&self.root, self.no_cache)?;
        Some(Build {
            base,
            target: self.target,
            archive: Archive {
                remaining: data.len() as u64,
                first: Some(data.into()),
                chunks: None,
            },
        })
    }
}

fn local_directory(path: &Path) -> Option<Vec<fs::File>> {
    if !path.is_absolute() {
        return None;
    }
    let mut dir = PathBuf::new();
    let mut ancestors = Vec::new();
    for component in path.components() {
        dir.push(component);
        match component {
            Component::Prefix(prefix) => {
                let Prefix::Disk(letter) = prefix.kind() else {
                    return None;
                };
                if drive_state(DriveLetter::new(char::from(letter))?) != DriveState::Local {
                    return None;
                }
                continue;
            }
            Component::RootDir => {}
            Component::Normal(part) => {
                let name = part.to_str()?;
                if name.ends_with(['.', ' '])
                    || name.contains([':', '*', '?', '"', '<', '>', '|', '#', '@'])
                    || name.chars().any(char::is_control)
                {
                    return None;
                }
            }
            _ => return None,
        }
        ancestors.push(open_directory(&dir).ok()?);
    }
    Some(ancestors)
}

fn read_input(path: &Path) -> Option<Vec<u8>> {
    Input::open(path, MAX_FILE)?.read_small()
}

fn original_profile(home: &Path, resources: &Path, exe: &Path) -> Option<()> {
    #[derive(Deserialize)]
    struct Profile {
        resources: PathBuf,
        egress: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        #[serde(rename = "cliPluginsExtraDirs")]
        plugins: Vec<PathBuf>,
    }

    let docker = home.join("docker");
    let _docker_dirs = local_directory(&docker)?;
    let profile: Profile =
        serde_json::from_slice(&read_input(&home.join("fast-profile.json"))?).ok()?;
    let config: Config = serde_json::from_slice(&read_input(&docker.join("config.json"))?).ok()?;
    let plugins = resources.join("cli-plugins");
    if profile.egress
        || profile.resources != resources
        || config.plugins.as_slice() != std::slice::from_ref(&plugins)
    {
        return None;
    }
    // A shadow plugin or a missing bundled executable belongs to docker.exe.
    if docker.join("cli-plugins").symlink_metadata().err()?.kind() != io::ErrorKind::NotFound {
        return None;
    }
    let program = crate::fast::bundled_docker(resources, exe);
    for path in [program, plugins.join("docker-buildx.exe")] {
        let _program_dirs = local_directory(path.parent()?)?;
        let metadata = path.symlink_metadata().ok()?;
        if !metadata.is_file() || redirected(&metadata) {
            return None;
        }
    }
    Some(())
}

fn simple_image(image: &str) -> bool {
    let (name, tag) = image.split_once(':').unwrap_or((image, "latest"));
    name.len() <= 200
        && name.split(['.', '-', '_']).all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        && tag.len() <= 128
        && command::name(tag)
}

fn inputs(data: &[u8]) -> Option<(&str, Vec<&str>)> {
    let mut lines = std::str::from_utf8(data)
        .ok()?
        .lines()
        .map(|line| line.trim_matches(' '))
        .filter(|line| !line.is_empty());
    let base = lines.next()?.strip_prefix("FROM ")?.trim_start_matches(' ');
    if !simple_image(base) {
        return None;
    }
    // A single, unambiguous instruction per line. BuildKit receives the
    // original bytes, including whitespace, and parses the actual commands.
    let mut sources: Vec<&str> = Vec::new();
    for line in lines {
        let (instruction, args) = line.split_once(' ')?;
        if args.trim_start_matches(' ').starts_with('-')
            || line.ends_with('\\')
            || line.contains("<<")
            || !line.bytes().all(|b| (b' '..=b'~').contains(&b))
        {
            return None;
        }
        if instruction == "COPY" {
            let source = copy_source(args)?;
            if sources.len() == MAX_SOURCES
                || sources.iter().any(|name| source.eq_ignore_ascii_case(name))
            {
                return None;
            }
            sources.push(source);
        } else if !matches!(
            instruction,
            "RUN"
                | "ENV"
                | "WORKDIR"
                | "LABEL"
                | "CMD"
                | "ENTRYPOINT"
                | "EXPOSE"
                | "USER"
                | "SHELL",
        ) {
            return None;
        }
    }
    Some((base, sources))
}

fn copy_source(args: &str) -> Option<&str> {
    let mut parts = args.split_ascii_whitespace();
    let source = parts.next()?;
    let dest = parts.next()?.strip_prefix('/')?;
    if parts.next().is_some()
        || !command::name(source)
        || source.len() > 100
        || source.ends_with('.')
        || source.split('.').next()?.eq_ignore_ascii_case("Dockerfile")
        || source.to_ascii_lowercase().ends_with(".dockerignore")
        || !dest.split('/').all(command::name)
    {
        return None;
    }
    let stem = source.split('.').next()?.to_ascii_uppercase();
    match stem.as_bytes() {
        b"CON"
        | b"PRN"
        | b"AUX"
        | b"NUL"
        | [b'C', b'O', b'M', b'0'..=b'9']
        | [b'L', b'P', b'T', b'0'..=b'9'] => None,
        _ => Some(source),
    }
}

fn native_base(image: &Value, tag: &str) -> bool {
    let arch = match env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return false,
    };
    let config = &image["Config"];
    let triggers = &config["OnBuild"];
    image["Os"] == "linux"
        && image["Architecture"] == arch
        && image["RepoTags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|name| name == tag))
        && config.is_object()
        && (triggers.is_null() || triggers.as_array().is_some_and(Vec::is_empty))
}

impl Build {
    pub(super) async fn submit(self, engine: &Engine) -> Result<Option<Output>> {
        if self.base != "scratch" {
            let tag = if self.base.contains(':') {
                self.base
            } else {
                format!("{}:latest", self.base)
            };
            // This read is only an eligibility check. If the engine cannot
            // confirm the base, leave selection to the original builder.
            let Ok(Some(image)) = engine.get(&format!("/images/{tag}/json")).await else {
                return Ok(None);
            };
            if !native_base(&image, &tag) {
                return Ok(None);
            }
        }
        // Docker build reports 1 on failure. Never retry a submitted build.
        Ok(Some(
            engine
                .build(&self.target, self.archive, super::Invocation::Docker)
                .await
                .unwrap_or_else(|error| Output {
                    code: 1,
                    stderr: format!("ERROR: {error:#}\n").into_bytes(),
                    ..Output::default()
                }),
        ))
    }
}

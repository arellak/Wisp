use std::{
    cmp::Ordering,
    fmt, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;

use super::{
    CONFIG_FILE, ContextError,
    config_file::{ConfigFile, SaveOutcome},
    fs_util::new_temp_sibling,
};

/// A plugin version as reported by `docker-cli-plugin-metadata`, e.g. `v2.23.3-desktop.2`.
#[derive(Debug, Clone)]
pub struct PluginVersion {
    raw: String,
    numbers: Vec<u64>,
    pre_release: Option<Vec<PreRelease>>,
}

/// A semver pre-release identifier. Numeric ones sort numerically and before alphanumeric ones.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PreRelease {
    Numeric(u64),
    Alphanumeric(String),
}

impl PreRelease {
    fn parse(identifier: &str) -> Self {
        match identifier.parse() {
            Ok(number) if identifier.bytes().all(|b| b.is_ascii_digit()) => Self::Numeric(number),
            _ => Self::Alphanumeric(identifier.to_owned()),
        }
    }
}

impl PluginVersion {
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
        let without_build = bare.split('+').next().unwrap_or(bare);
        let (core, pre_release) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre.split('.').map(PreRelease::parse).collect())),
            None => (without_build, None),
        };
        let numbers = core
            .split('.')
            .map(|part| part.parse().ok())
            .collect::<Option<Vec<u64>>>()?;
        Some(Self {
            raw: trimmed.to_owned(),
            numbers,
            pre_release,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for PluginVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl Ord for PluginVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let len = self.numbers.len().max(other.numbers.len());
        let number = |numbers: &[u64], i: usize| numbers.get(i).copied().unwrap_or(0);
        (0..len)
            .map(|i| number(&self.numbers, i).cmp(&number(&other.numbers, i)))
            .find(|ordering| ordering.is_ne())
            .unwrap_or_else(|| match (&self.pre_release, &other.pre_release) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialEq for PluginVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for PluginVersion {}

impl PartialOrd for PluginVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginDirKind {
    /// An entry of `cliPluginsExtraDirs`. These win over every other directory.
    Extra,
    /// `<docker config dir>/cli-plugins`.
    User,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDir {
    pub path: PathBuf,
    pub kind: PluginDirKind,
}

/// The docker CLI's plugin search order (`getPluginDirs`): the first directory holding a
/// plugin wins.
pub fn plugin_dirs(
    config_dir: &Path,
    config: &super::DockerConfig,
    system_dirs: &[PathBuf],
) -> Vec<PluginDir> {
    let extra = config.extra_plugin_dirs().iter().map(|path| PluginDir {
        path: path.clone(),
        kind: PluginDirKind::Extra,
    });
    let user = PluginDir {
        path: user_plugin_dir(config_dir),
        kind: PluginDirKind::User,
    };
    let system = system_dirs.iter().map(|path| PluginDir {
        path: path.clone(),
        kind: PluginDirKind::System,
    });
    extra.chain(std::iter::once(user)).chain(system).collect()
}

pub fn user_plugin_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("cli-plugins")
}

pub fn default_system_plugin_dirs() -> Vec<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("ProgramFiles")
            .map(|dir| vec![PathBuf::from(dir).join("Docker").join("cli-plugins")])
            .unwrap_or_default()
    } else {
        [
            "/usr/local/lib/docker/cli-plugins",
            "/usr/local/libexec/docker/cli-plugins",
            "/usr/lib/docker/cli-plugins",
            "/usr/libexec/docker/cli-plugins",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }
}

pub fn plugin_file_name(name: &str) -> String {
    format!("docker-{name}{}", std::env::consts::EXE_SUFFIX)
}

pub trait PluginProbe {
    fn version(&self, path: &Path) -> Option<PluginVersion>;
}

pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_METADATA_LEN: u64 = 64 * 1024;

/// Asks the plugin itself, as the docker CLI does when it lists plugins. This runs every
/// plugin binary found in user-writable directories, so never call it from an elevated
/// process. A plugin that does not answer within `timeout` is killed and counts as unknown.
#[derive(Debug, Clone, Copy)]
pub struct MetadataProbe {
    pub timeout: Duration,
}

impl Default for MetadataProbe {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }
}

impl PluginProbe for MetadataProbe {
    fn version(&self, path: &Path) -> Option<PluginVersion> {
        #[derive(Deserialize)]
        struct Metadata {
            #[serde(rename = "Version")]
            version: String,
        }

        let mut cmd = Command::new(path);
        cmd.arg("docker-cli-plugin-metadata");
        let stdout = run_with_timeout(cmd, self.timeout)?;
        let metadata: Metadata = serde_json::from_slice(&stdout).ok()?;
        PluginVersion::parse(&metadata.version)
    }
}

/// The stdout of a successful run, or `None` when it fails or outlives `timeout` (then the
/// process is killed).
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Option<Vec<u8>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let deadline = Instant::now() + timeout;
    let mut child = cmd.spawn().ok()?;
    let Some(stdout) = child.stdout.take() else {
        kill(&mut child);
        return None;
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let read = stdout
            .take(MAX_METADATA_LEN)
            .read_to_end(&mut out)
            .map(|_| out);
        tx.send(read).ok();
    });
    let output = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let Ok(Ok(output)) = output else {
        kill(&mut child);
        return None;
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success().then_some(output),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                kill(&mut child);
                return None;
            }
        }
    }
}

fn kill(child: &mut Child) {
    child.kill().ok();
    child.wait().ok();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundledPlugin {
    pub name: String,
    pub version: PluginVersion,
}

/// A plugin that is not Wisp's but stays in charge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptPlugin {
    pub name: String,
    pub path: PathBuf,
    pub version: Option<PluginVersion>,
    /// Wisp's copy is newer, but making it win would shadow a newer plugin of another name.
    pub blocked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPlan {
    /// Bundled plugins that exist nowhere else and cannot be served from Wisp's directory,
    /// so they are copied into `<docker config dir>/cli-plugins`. Nothing there is overwritten.
    pub install: Vec<String>,
    /// The `cliPluginsExtraDirs` to write. Foreign entries keep their order.
    pub extra_dirs: Vec<PathBuf>,
    pub kept: Vec<KeptPlugin>,
}

struct Winner {
    path: PathBuf,
    kind: PluginDirKind,
    extra_index: usize,
    version: Option<PluginVersion>,
}

/// Where Wisp's directory may go among the foreign `cliPluginsExtraDirs`: slot `i` puts it
/// just before the `i`-th foreign entry, and the slot after the last one still precedes the
/// user and system directories.
struct Slots {
    earliest: usize,
    latest: usize,
    forbidden: bool,
}

/// Decides how each bundled plugin reaches the docker CLI so that the newest copy wins,
/// without overwriting any file.
///
/// Wisp's plugin directory goes into `cliPluginsExtraDirs`, as late as possible but ahead
/// of every older copy, and never ahead of a newer or unknown one: one directory entry
/// serves all bundled plugins, so it cannot shadow some and not others. A plugin that
/// exists nowhere else is copied into the user directory only when the entry cannot be
/// placed. An older copy that cannot be outranked is kept and reported as blocked.
pub fn plan_plugins(
    dirs: &[PluginDir],
    wisp_dir: &Path,
    bundled: &[BundledPlugin],
    probe: &dyn PluginProbe,
) -> PluginPlan {
    let foreign: Vec<&PluginDir> = dirs
        .iter()
        .filter(|dir| !same_path(&dir.path, wisp_dir))
        .collect();
    let mut extra_dirs: Vec<PathBuf> = foreign
        .iter()
        .filter(|dir| dir.kind == PluginDirKind::Extra)
        .map(|dir| dir.path.clone())
        .collect();

    let mut slots = Slots {
        earliest: 0,
        latest: extra_dirs.len(),
        forbidden: false,
    };
    let mut kept = Vec::new();
    let mut missing = Vec::new();
    let mut outdated = Vec::new();

    for plugin in bundled {
        let Some(winner) = find_winner(&foreign, &plugin.name, probe) else {
            missing.push(plugin.name.clone());
            continue;
        };
        let ordering = winner
            .version
            .as_ref()
            .map(|version| version.cmp(&plugin.version));
        match (ordering, winner.kind) {
            (Some(Ordering::Less), PluginDirKind::Extra) => {
                slots.latest = slots.latest.min(winner.extra_index);
                outdated.push((plugin, winner));
            }
            (Some(Ordering::Less), _) => outdated.push((plugin, winner)),
            (Some(Ordering::Equal), _) => kept.push(kept_plugin(plugin, winner, false)),
            (Some(Ordering::Greater) | None, PluginDirKind::Extra) => {
                slots.earliest = slots.earliest.max(winner.extra_index + 1);
                kept.push(kept_plugin(plugin, winner, false));
            }
            (Some(Ordering::Greater) | None, _) => {
                slots.forbidden = true;
                kept.push(kept_plugin(plugin, winner, false));
            }
        }
    }

    let wanted = !missing.is_empty() || !outdated.is_empty();
    let placeable = !slots.forbidden && slots.earliest <= slots.latest;
    let install = if !wanted {
        Vec::new()
    } else if placeable {
        extra_dirs.insert(slots.latest, wisp_dir.to_path_buf());
        Vec::new()
    } else {
        kept.extend(
            outdated
                .into_iter()
                .map(|(plugin, winner)| kept_plugin(plugin, winner, true)),
        );
        missing
    };

    PluginPlan {
        install,
        extra_dirs,
        kept,
    }
}

fn kept_plugin(plugin: &BundledPlugin, winner: Winner, blocked: bool) -> KeptPlugin {
    KeptPlugin {
        name: plugin.name.clone(),
        path: winner.path,
        version: winner.version,
        blocked,
    }
}

fn find_winner(dirs: &[&PluginDir], name: &str, probe: &dyn PluginProbe) -> Option<Winner> {
    let file = plugin_file_name(name);
    let mut extra_index = 0;
    for dir in dirs {
        let path = dir.path.join(&file);
        if path.is_file() {
            return Some(Winner {
                version: probe.version(&path),
                path,
                kind: dir.kind,
                extra_index,
            });
        }
        if dir.kind == PluginDirKind::Extra {
            extra_index += 1;
        }
    }
    None
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        let normalize = |path: &Path| {
            path.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase()
        };
        normalize(a) == normalize(b)
    } else {
        a.components().eq(b.components())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginReport {
    pub plan: PluginPlan,
    pub installed: Vec<PathBuf>,
    pub config: SaveOutcome,
}

/// Plans with [`plan_plugins`] and applies the plan: updates `cliPluginsExtraDirs` (with a
/// backup of `config.json`) and copies plugins that exist nowhere else into the user directory.
///
/// Probing can take seconds, so `config.json` is reloaded afterwards and only
/// `cliPluginsExtraDirs` is changed; edits made in the meantime survive. When
/// `cliPluginsExtraDirs` itself changed, the plan is stale and nothing is written to it.
pub fn configure_plugins(
    config_dir: &Path,
    wisp_dir: &Path,
    bundled: &[BundledPlugin],
    system_dirs: &[PathBuf],
    probe: &dyn PluginProbe,
) -> Result<PluginReport, ContextError> {
    let planned_from = ConfigFile::load(config_dir)?.config;
    let dirs = plugin_dirs(config_dir, &planned_from, system_dirs);
    let plan = plan_plugins(&dirs, wisp_dir, bundled, probe);

    let user_dir = user_plugin_dir(config_dir);
    let mut installed = Vec::new();
    for name in &plan.install {
        let file_name = plugin_file_name(name);
        let dest = user_dir.join(&file_name);
        copy_atomic(&wisp_dir.join(&file_name), &dest)?;
        installed.push(dest);
    }

    let ((), config) = ConfigFile::update(config_dir, |config| {
        if config.extra_plugin_dirs() != planned_from.extra_plugin_dirs() {
            return Err(ContextError::ConcurrentModification {
                path: config_dir.join(CONFIG_FILE),
            });
        }
        if plan.extra_dirs.as_slice() != config.extra_plugin_dirs() {
            config.cli_plugins_extra_dirs =
                (!plan.extra_dirs.is_empty()).then(|| plan.extra_dirs.clone());
        }
        Ok(())
    })?;
    Ok(PluginReport {
        plan,
        installed,
        config,
    })
}

/// The plugins in `dir` (`docker-<name>[.exe]`) that answer the metadata handshake.
pub fn bundled_plugins(dir: &Path, probe: &dyn PluginProbe) -> Vec<BundledPlugin> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut plugins: Vec<BundledPlugin> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_name = entry.file_name().into_string().ok()?;
            let name = file_name
                .strip_prefix("docker-")?
                .strip_suffix(std::env::consts::EXE_SUFFIX)?;
            if name.is_empty() || name.contains('.') || !entry.path().is_file() {
                return None;
            }
            Some(BundledPlugin {
                name: name.to_owned(),
                version: probe.version(&entry.path())?,
            })
        })
        .collect();
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    plugins
}

fn copy_atomic(source: &Path, dest: &Path) -> Result<(), ContextError> {
    let read_error = |err| ContextError::Read {
        path: source.to_path_buf(),
        source: err,
    };
    let write_error = |err| ContextError::Write {
        path: dest.to_path_buf(),
        source: err,
    };
    let mut input = fs::File::open(source).map_err(read_error)?;
    let permissions = input.metadata().map_err(read_error)?.permissions();
    let mut tmp = new_temp_sibling(dest)?;
    io::copy(&mut input, &mut tmp)
        .and_then(|_| tmp.as_file().set_permissions(permissions))
        .and_then(|()| tmp.as_file().sync_all())
        .map_err(write_error)?;
    tmp.persist(dest).map_err(|err| write_error(err.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::context::{CONFIG_FILE, DockerConfig};

    struct FakeProbe(HashMap<PathBuf, &'static str>);

    impl PluginProbe for FakeProbe {
        fn version(&self, path: &Path) -> Option<PluginVersion> {
            self.0.get(path).and_then(|v| PluginVersion::parse(v))
        }
    }

    struct Fixture {
        _root: tempfile::TempDir,
        config_dir: PathBuf,
        wisp_dir: PathBuf,
        system_dir: PathBuf,
        extra: Vec<PathBuf>,
        versions: HashMap<PathBuf, &'static str>,
    }

    impl Fixture {
        fn new(extra_dirs: usize) -> Self {
            let root = tempfile::tempdir().unwrap();
            let config_dir = root.path().join("docker");
            let wisp_dir = root.path().join("wisp").join("cli-plugins");
            let system_dir = root.path().join("system");
            let extra = (0..extra_dirs)
                .map(|i| root.path().join(format!("extra{i}")))
                .collect();
            let mut fixture = Self {
                _root: root,
                config_dir,
                wisp_dir,
                system_dir,
                extra,
                versions: HashMap::new(),
            };
            let wisp_dir = fixture.wisp_dir.clone();
            fixture.plugin(&wisp_dir, "compose", "v5.8.1");
            fixture.plugin(&wisp_dir, "buildx", "v0.39.1");
            fixture
        }

        fn plugin(&mut self, dir: &Path, name: &str, version: &'static str) {
            fs::create_dir_all(dir).unwrap();
            let path = dir.join(plugin_file_name(name));
            fs::write(&path, format!("{name} {version}")).unwrap();
            self.versions.insert(path, version);
        }

        fn user_dir(&self) -> PathBuf {
            user_plugin_dir(&self.config_dir)
        }

        fn config(&self, extra_dirs: &[PathBuf]) -> DockerConfig {
            DockerConfig {
                cli_plugins_extra_dirs: Some(extra_dirs.to_vec()),
                ..DockerConfig::default()
            }
        }

        fn plan(&self, config: &DockerConfig) -> PluginPlan {
            let dirs = plugin_dirs(
                &self.config_dir,
                config,
                std::slice::from_ref(&self.system_dir),
            );
            plan_plugins(
                &dirs,
                &self.wisp_dir,
                &bundled(),
                &FakeProbe(self.versions.clone()),
            )
        }
    }

    fn bundled() -> Vec<BundledPlugin> {
        [("compose", "v5.8.1"), ("buildx", "v0.39.1")]
            .into_iter()
            .map(|(name, version)| BundledPlugin {
                name: name.to_owned(),
                version: PluginVersion::parse(version).unwrap(),
            })
            .collect()
    }

    fn v(text: &str) -> PluginVersion {
        PluginVersion::parse(text).unwrap()
    }

    #[test]
    fn orders_versions() {
        assert!(v("v2.23.3-desktop.2") < v("v2.23.3"));
        assert!(v("v2.23.3") < v("v5.8.1"));
        assert_eq!(v("0.39.1"), v("v0.39.1"));
        assert!(v("v0.10.0") > v("v0.9.14"));
        assert_eq!(v("1.2"), v("1.2.0"));
        assert_eq!(v("v1.0.0+build.5").as_str(), "v1.0.0+build.5");
        assert!(PluginVersion::parse("dev").is_none());
    }

    #[test]
    fn orders_pre_releases_like_semver() {
        assert!(v("v2.23.3-desktop.10") > v("v2.23.3-desktop.2"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-alpha.beta"));
        assert!(v("1.0.0-beta.2") < v("1.0.0-beta.11"));
        assert!(v("1.0.0-1") < v("1.0.0-alpha"));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
        assert!(v("1.0.0-9") < v("1.0.0-10"));
        assert_eq!(v("1.0.0-rc.1+b1"), v("1.0.0-rc.1+b2"));
    }

    #[test]
    fn a_hanging_probe_is_killed_after_the_timeout() {
        let cmd = if cfg!(windows) {
            let mut cmd = Command::new("ping");
            cmd.args(["-n", "30", "127.0.0.1"]);
            cmd
        } else {
            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            cmd
        };
        let started = Instant::now();
        assert_eq!(run_with_timeout(cmd, Duration::from_millis(300)), None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_quick_probe_returns_its_output() {
        let cmd = if cfg!(windows) {
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "echo {\"Version\":\"v1.2.3\"}"]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "echo '{\"Version\":\"v1.2.3\"}'"]);
            cmd
        };
        let out = run_with_timeout(cmd, Duration::from_secs(10)).unwrap();
        assert!(String::from_utf8_lossy(&out).contains("v1.2.3"));
    }

    #[test]
    fn serves_plugins_from_the_wisp_dir_over_docker_desktop_system_plugins() {
        let mut fx = Fixture::new(0);
        let system = fx.system_dir.clone();
        fx.plugin(&system, "compose", "v2.23.3-desktop.2");
        fx.plugin(&system, "buildx", "v0.12.0-desktop.2");
        let plan = fx.plan(&DockerConfig::default());
        assert!(plan.install.is_empty());
        assert_eq!(plan.extra_dirs, [fx.wisp_dir.clone()]);
        assert!(plan.kept.is_empty());
    }

    #[test]
    fn a_fresh_machine_gets_the_wisp_dir_and_no_copies() {
        let fx = Fixture::new(0);
        let plan = fx.plan(&DockerConfig::default());
        assert!(plan.install.is_empty());
        assert_eq!(plan.extra_dirs, std::slice::from_ref(&fx.wisp_dir));
    }

    #[test]
    fn never_overwrites_an_older_user_plugin_next_to_a_newer_one() {
        let mut fx = Fixture::new(0);
        let user = fx.user_dir();
        fx.plugin(&user, "compose", "v9.0.0");
        fx.plugin(&user, "buildx", "v0.1.0");
        let plan = fx.plan(&DockerConfig::default());
        assert!(plan.install.is_empty());
        assert!(plan.extra_dirs.is_empty());
        let kept: Vec<(&str, bool)> = plan
            .kept
            .iter()
            .map(|kept| (kept.name.as_str(), kept.blocked))
            .collect();
        assert_eq!(kept, [("compose", false), ("buildx", true)]);
    }

    #[test]
    fn inserts_the_wisp_dir_before_an_older_extra_dir() {
        let mut fx = Fixture::new(2);
        let (first, second) = (fx.extra[0].clone(), fx.extra[1].clone());
        fx.plugin(&second, "compose", "v2.23.3-desktop.2");
        let plan = fx.plan(&fx.config(&[first.clone(), second.clone()]));
        assert_eq!(plan.extra_dirs, [first, fx.wisp_dir.clone(), second]);
        assert!(plan.install.is_empty());
    }

    #[test]
    fn goes_after_an_extra_dir_with_a_newer_plugin_and_before_older_ones() {
        let mut fx = Fixture::new(2);
        let (newer, older) = (fx.extra[0].clone(), fx.extra[1].clone());
        fx.plugin(&newer, "buildx", "v1.0.0");
        fx.plugin(&older, "compose", "v2.0.0");
        let plan = fx.plan(&fx.config(&[newer.clone(), older.clone()]));
        assert_eq!(plan.extra_dirs, [newer, fx.wisp_dir.clone(), older]);
        assert_eq!(plan.kept.len(), 1);
        assert_eq!(plan.kept[0].name, "buildx");
    }

    #[test]
    fn equal_versions_elsewhere_need_no_wisp_entry() {
        let mut fx = Fixture::new(0);
        let user = fx.user_dir();
        fx.plugin(&user, "compose", "v5.8.1");
        fx.plugin(&user, "buildx", "v0.39.1");
        let plan = fx.plan(&fx.config(std::slice::from_ref(&fx.wisp_dir)));
        assert!(plan.extra_dirs.is_empty());
        assert!(plan.install.is_empty());
        assert!(plan.kept.iter().all(|kept| !kept.blocked));
    }

    #[test]
    fn never_shadows_a_newer_plugin_in_an_earlier_extra_dir() {
        let mut fx = Fixture::new(1);
        let only = fx.extra[0].clone();
        fx.plugin(&only, "compose", "v2.0.0");
        fx.plugin(&only, "buildx", "v1.0.0");
        let plan = fx.plan(&fx.config(std::slice::from_ref(&only)));
        assert_eq!(plan.extra_dirs, [only]);
        let blocked: Vec<(&str, bool)> = plan
            .kept
            .iter()
            .map(|kept| (kept.name.as_str(), kept.blocked))
            .collect();
        assert_eq!(blocked, [("buildx", false), ("compose", true)]);
    }

    #[test]
    fn unknown_versions_are_left_alone() {
        let fx = Fixture::new(0);
        let user = fx.user_dir();
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join(plugin_file_name("compose")), "not a plugin").unwrap();
        let plan = fx.plan(&DockerConfig::default());
        assert_eq!(plan.install, ["buildx"]);
        assert_eq!(plan.kept[0].version, None);
    }

    #[test]
    fn the_wisp_entry_moves_behind_foreign_entries_that_do_not_compete() {
        let fx = Fixture::new(1);
        let foreign = fx.extra[0].clone();
        let plan = fx.plan(&fx.config(&[fx.wisp_dir.clone(), foreign.clone()]));
        assert_eq!(plan.extra_dirs, [foreign, fx.wisp_dir.clone()]);
        assert!(plan.install.is_empty());
    }

    #[test]
    fn configure_updates_config_with_backup_and_copies_nothing() {
        let mut fx = Fixture::new(1);
        let extra = fx.extra[0].clone();
        fx.plugin(&extra, "compose", "v2.23.3-desktop.2");
        fs::create_dir_all(&fx.config_dir).unwrap();
        let original = format!(
            "{{\n\t\"credsStore\": \"desktop\",\n\t\"cliPluginsExtraDirs\": [\n\t\t{}\n\t]\n}}",
            serde_json::to_string(&extra).unwrap(),
        );
        fs::write(fx.config_dir.join(CONFIG_FILE), &original).unwrap();

        let report = configure_plugins(
            &fx.config_dir,
            &fx.wisp_dir,
            &bundled(),
            std::slice::from_ref(&fx.system_dir),
            &FakeProbe(fx.versions.clone()),
        )
        .unwrap();

        assert!(report.installed.is_empty());
        assert!(!fx.user_dir().exists());
        let SaveOutcome::Written {
            backup: Some(backup),
        } = report.config
        else {
            panic!("config.json was not rewritten with a backup");
        };
        assert_eq!(fs::read_to_string(backup).unwrap(), original);
        let saved = ConfigFile::load(&fx.config_dir).unwrap();
        assert_eq!(
            saved.config.extra_plugin_dirs(),
            [fx.wisp_dir.clone(), extra],
        );
        assert_eq!(saved.config.creds_store.as_deref(), Some("desktop"));
    }

    #[test]
    fn configure_copies_only_missing_plugins_when_the_entry_cannot_be_placed() {
        let fx = Fixture::new(0);
        let user = fx.user_dir();
        fs::create_dir_all(&user).unwrap();
        fs::write(user.join(plugin_file_name("compose")), "unknown").unwrap();
        let report = configure_plugins(
            &fx.config_dir,
            &fx.wisp_dir,
            &bundled(),
            std::slice::from_ref(&fx.system_dir),
            &FakeProbe(fx.versions.clone()),
        )
        .unwrap();
        let buildx = user.join(plugin_file_name("buildx"));
        assert_eq!(report.installed, std::slice::from_ref(&buildx));
        assert_eq!(fs::read_to_string(buildx).unwrap(), "buildx v0.39.1");
        assert_eq!(
            fs::read_to_string(user.join(plugin_file_name("compose"))).unwrap(),
            "unknown",
        );
        assert_eq!(report.config, SaveOutcome::Unchanged);
        assert!(!fx.config_dir.join(CONFIG_FILE).exists());
    }

    #[test]
    fn configure_twice_changes_nothing_the_second_time() {
        let fx = Fixture::new(0);
        let run = || {
            configure_plugins(
                &fx.config_dir,
                &fx.wisp_dir,
                &bundled(),
                std::slice::from_ref(&fx.system_dir),
                &FakeProbe(fx.versions.clone()),
            )
            .unwrap()
        };
        assert!(matches!(
            run().config,
            SaveOutcome::Written { backup: None },
        ));
        let second = run();
        assert_eq!(second.config, SaveOutcome::Unchanged);
        assert!(second.installed.is_empty());
        let saved = ConfigFile::load(&fx.config_dir).unwrap();
        assert_eq!(
            saved.config.extra_plugin_dirs(),
            std::slice::from_ref(&fx.wisp_dir),
        );
    }

    #[test]
    fn lists_the_plugins_of_a_directory_by_their_metadata() {
        let fx = Fixture::new(0);
        fs::write(fx.wisp_dir.join("docker-compose.exe.part"), "partial").unwrap();
        fs::write(fx.wisp_dir.join("README.txt"), "not a plugin").unwrap();
        let found = bundled_plugins(&fx.wisp_dir, &FakeProbe(fx.versions.clone()));
        let names: Vec<&str> = found.iter().map(|plugin| plugin.name.as_str()).collect();
        assert_eq!(names, ["buildx", "compose"]);
        assert_eq!(found[1].version, v("v5.8.1"));
    }

    /// Runs the real `docker-cli-plugin-metadata` handshake; needs `cargo xtask fetch-cli`.
    #[test]
    #[ignore = "needs dist/cli-plugins from cargo xtask fetch-cli"]
    fn probes_the_fetched_compose_plugin() {
        let compose = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../dist/cli-plugins")
            .join(plugin_file_name("compose"));
        let version = MetadataProbe::default().version(&compose).unwrap();
        assert!(version.as_str().starts_with('v'));
    }

    struct EditingProbe {
        inner: FakeProbe,
        config: PathBuf,
        edit: String,
    }

    impl PluginProbe for EditingProbe {
        fn version(&self, path: &Path) -> Option<PluginVersion> {
            fs::write(&self.config, &self.edit).unwrap();
            self.inner.version(path)
        }
    }

    fn older_compose_in_an_extra_dir() -> (Fixture, PathBuf, String) {
        let mut fx = Fixture::new(1);
        let extra = fx.extra[0].clone();
        fx.plugin(&extra, "compose", "v2.23.3-desktop.2");
        fs::create_dir_all(&fx.config_dir).unwrap();
        let original = format!(
            "{{\n\t\"credsStore\": \"wincred\",\n\t\"cliPluginsExtraDirs\": [\n\t\t{}\n\t]\n}}",
            serde_json::to_string(&extra).unwrap(),
        );
        fs::write(fx.config_dir.join(CONFIG_FILE), &original).unwrap();
        (fx, extra, original)
    }

    #[test]
    fn configure_keeps_a_login_that_happens_while_probing() {
        let (fx, extra, original) = older_compose_in_an_extra_dir();
        let config_path = fx.config_dir.join(CONFIG_FILE);
        let edit = original.replace(
            "{\n",
            "{\n\t\"auths\": {\n\t\t\"registry.example.com\": {}\n\t},\n",
        );
        let probe = EditingProbe {
            inner: FakeProbe(fx.versions.clone()),
            config: config_path.clone(),
            edit: edit.clone(),
        };

        let report = configure_plugins(
            &fx.config_dir,
            &fx.wisp_dir,
            &bundled(),
            std::slice::from_ref(&fx.system_dir),
            &probe,
        )
        .unwrap();

        let SaveOutcome::Written {
            backup: Some(backup),
        } = report.config
        else {
            panic!("config.json was not rewritten with a backup");
        };
        assert_eq!(fs::read_to_string(backup).unwrap(), edit);
        let saved = ConfigFile::load(&fx.config_dir).unwrap();
        assert!(
            saved.config.other["auths"]
                .get("registry.example.com")
                .is_some(),
        );
        assert_eq!(
            saved.config.extra_plugin_dirs(),
            [fx.wisp_dir.clone(), extra],
        );
    }

    #[test]
    fn configure_aborts_when_the_extra_dirs_change_while_probing() {
        let (fx, extra, original) = older_compose_in_an_extra_dir();
        let config_path = fx.config_dir.join(CONFIG_FILE);
        let edit = original.replace(&serde_json::to_string(&extra).unwrap(), "\"C:/elsewhere\"");
        let probe = EditingProbe {
            inner: FakeProbe(fx.versions.clone()),
            config: config_path.clone(),
            edit: edit.clone(),
        };
        let result = configure_plugins(
            &fx.config_dir,
            &fx.wisp_dir,
            &bundled(),
            std::slice::from_ref(&fx.system_dir),
            &probe,
        );
        assert!(matches!(
            result,
            Err(ContextError::ConcurrentModification { .. }),
        ));
        assert_eq!(fs::read_to_string(config_path).unwrap(), edit);
    }
}

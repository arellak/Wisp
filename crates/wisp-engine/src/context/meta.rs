use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{
    ContextError, DEFAULT_CONTEXT,
    fs_util::{Expected, read_optional, write_atomic_checked},
    validate_name,
};

pub const META_FILE: &str = "meta.json";

/// `contexts/meta/<id>/meta.json` in the docker CLI's format. Unknown keys round-trip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextMeta {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Metadata", default)]
    pub metadata: ContextMetadata,
    #[serde(rename = "Endpoints", default)]
    pub endpoints: Endpoints,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextMetadata {
    #[serde(
        rename = "Description",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    /// Set on contexts that Wisp created or adopted. The docker CLI keeps unknown metadata.
    #[serde(rename = "WispManaged", default, skip_serializing_if = "is_false")]
    pub wisp_managed: bool,
    /// The context that was current before `wisp context use` chose this one; uninstalling
    /// Wisp switches back to it (GH-61).
    #[serde(
        rename = "WispPreviousContext",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub previous_context: Option<String>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Endpoints {
    #[serde(rename = "docker", default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<DockerEndpoint>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DockerEndpoint {
    #[serde(rename = "Host", default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(rename = "SkipTLSVerify", default)]
    pub skip_tls_verify: bool,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl ContextMeta {
    pub fn docker_host(&self) -> Option<&str> {
        self.endpoints.docker.as_ref()?.host.as_deref()
    }
}

/// The directory name the docker CLI uses for a context: the lowercase hex SHA256 of its name.
pub fn context_id(name: &str) -> String {
    Sha256::digest(name.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn meta_root(config_dir: &Path) -> PathBuf {
    config_dir.join("contexts").join("meta")
}

pub fn meta_path(config_dir: &Path, name: &str) -> PathBuf {
    meta_root(config_dir).join(context_id(name)).join(META_FILE)
}

/// Register a verified, user-owned Windows endpoint. Never adopt a context or
/// change the current context, even when a second writer races registration.
pub const WINDOWS_CONTEXT: &str = "wisp-windows";

/// Removes the context [`register_windows_context`] created (GH-232). A context of that name
/// that points elsewhere is someone else's and stays; `false` when there was none.
pub fn unregister_windows_context(config_dir: &Path) -> Result<bool, ContextError> {
    let Some(meta) = read_context(config_dir, WINDOWS_CONTEXT)? else {
        return Ok(false);
    };
    let ours = meta.name == WINDOWS_CONTEXT
        && meta.metadata.description.as_deref() == Some("External Windows engine")
        && meta
            .docker_host()
            .is_some_and(|host| host.starts_with("npipe:////./pipe/"));
    if !ours {
        return Err(ContextError::ForeignContext {
            name: WINDOWS_CONTEXT.into(),
            host: meta.docker_host().map(str::to_owned),
        });
    }
    remove_context(config_dir, WINDOWS_CONTEXT)
}

pub fn register_windows_context(config_dir: &Path, pipe: &str) -> Result<(), ContextError> {
    use std::io::Write;
    const NAME: &str = WINDOWS_CONTEXT;
    let path = meta_path(config_dir, NAME);
    let host = format!("npipe:////./pipe/{pipe}");
    if let Some(meta) = read_context(config_dir, NAME)? {
        if meta.name == NAME && meta.docker_host() == Some(&host) {
            return Ok(());
        }
        return Err(ContextError::ForeignContext {
            name: NAME.into(),
            host: meta.docker_host().map(str::to_owned),
        });
    }
    let meta = ContextMeta {
        name: NAME.into(),
        metadata: ContextMetadata {
            description: Some("External Windows engine".into()),
            ..Default::default()
        },
        endpoints: Endpoints {
            docker: Some(DockerEndpoint {
                host: Some(host),
                ..Default::default()
            }),
            ..Default::default()
        },
        other: Map::new(),
    };
    let write = |source| ContextError::Write {
        path: path.clone(),
        source,
    };
    let bytes = serde_json::to_vec_pretty(&meta).map_err(|source| ContextError::Encode {
        path: path.clone(),
        source,
    })?;
    let folder = meta_root(config_dir).join(context_id(NAME));
    fs::create_dir_all(&folder).map_err(write)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&folder).map_err(write)?;
    tmp.write_all(&bytes).map_err(write)?;
    tmp.as_file().sync_all().map_err(write)?;
    tmp.persist_noclobber(&path)
        .map_err(|err| write(err.error))?;
    Ok(())
}

#[test]
fn windows_context_is_create_only_and_preserves_selection() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let current = dir.join("config.json");
    let bytes = br#"{"currentContext":"wisp","other":1}"#;
    fs::write(&current, bytes).unwrap();
    register_windows_context(dir, "win-one").unwrap();
    let path = meta_path(dir, "wisp-windows");
    let before = fs::read(&path).unwrap();
    let saved = read_context(dir, "wisp-windows").unwrap().unwrap();
    assert_eq!(saved.docker_host(), Some("npipe:////./pipe/win-one"));
    assert!(!saved.metadata.wisp_managed);
    register_windows_context(dir, "win-one").unwrap();
    assert!(register_windows_context(dir, "win-two").is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read(&current).unwrap(), bytes);

    assert!(unregister_windows_context(dir).unwrap());
    assert!(!path.exists());
    assert!(!unregister_windows_context(dir).unwrap());
    assert_eq!(fs::read(&current).unwrap(), bytes);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let foreign = br#"{"Name":"wisp-windows","Metadata":{},"Endpoints":{"docker":{"Host":"tcp://build:2375"}}}"#;
    fs::write(&path, foreign).unwrap();
    assert!(unregister_windows_context(dir).is_err());
    assert_eq!(fs::read(&path).unwrap(), foreign);
}

pub fn read_context(config_dir: &Path, name: &str) -> Result<Option<ContextMeta>, ContextError> {
    let path = meta_path(config_dir, name);
    read_optional(&path)?
        .map(|bytes| parse_meta(&path, &bytes))
        .transpose()
}

fn read_context_bytes(path: &Path) -> Result<Option<(Vec<u8>, ContextMeta)>, ContextError> {
    read_optional(path)?
        .map(|bytes| parse_meta(path, &bytes).map(|meta| (bytes, meta)))
        .transpose()
}

fn parse_meta(path: &Path, bytes: &[u8]) -> Result<ContextMeta, ContextError> {
    serde_json::from_slice(bytes).map_err(|source| ContextError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    Created,
    Updated {
        previous_host: Option<String>,
    },
    /// The context already pointed at `host` without Wisp's marker; the marker was added.
    Adopted,
    Unchanged,
}

/// Creates the context or points its docker endpoint at `host`. Other endpoints, metadata
/// and unknown keys are kept. A context of that name that Wisp did not create and that points
/// elsewhere belongs to the user: it is never changed, and
/// [`ContextError::ForeignContext`] is returned.
pub fn ensure_context(
    config_dir: &Path,
    name: &str,
    host: &str,
    description: &str,
) -> Result<EnsureOutcome, ContextError> {
    validate_name(name)?;
    if name == DEFAULT_CONTEXT {
        return Err(ContextError::ReservedName(name.to_owned()));
    }
    let path = meta_path(config_dir, name);
    let existing = read_context_bytes(&path)?;
    let (meta, outcome) = match &existing {
        None => (
            ContextMeta {
                name: name.to_owned(),
                metadata: ContextMetadata {
                    description: Some(description.to_owned()),
                    wisp_managed: true,
                    previous_context: None,
                    other: Map::new(),
                },
                endpoints: Endpoints {
                    docker: Some(DockerEndpoint {
                        host: Some(host.to_owned()),
                        skip_tls_verify: false,
                        other: Map::new(),
                    }),
                    other: Map::new(),
                },
                other: Map::new(),
            },
            EnsureOutcome::Created,
        ),
        Some((_, meta)) if !meta.metadata.wisp_managed && meta.docker_host() != Some(host) => {
            return Err(ContextError::ForeignContext {
                name: name.to_owned(),
                host: meta.docker_host().map(str::to_owned),
            });
        }
        Some((_, meta)) => {
            let mut meta = meta.clone();
            let adopted = !meta.metadata.wisp_managed;
            meta.metadata.wisp_managed = true;
            let endpoint = meta.endpoints.docker.get_or_insert_with(Default::default);
            if !adopted
                && meta.name == name
                && endpoint.host.as_deref() == Some(host)
                && !endpoint.skip_tls_verify
            {
                return Ok(EnsureOutcome::Unchanged);
            }
            let previous_host = endpoint.host.replace(host.to_owned());
            endpoint.skip_tls_verify = false;
            meta.name = name.to_owned();
            let outcome = if adopted {
                EnsureOutcome::Adopted
            } else {
                EnsureOutcome::Updated { previous_host }
            };
            (meta, outcome)
        }
    };
    let bytes = serde_json::to_vec(&meta).map_err(|source| ContextError::Encode {
        path: path.clone(),
        source,
    })?;
    let expected = match &existing {
        Some((bytes, _)) => Expected::Bytes(bytes),
        None => Expected::Absent,
    };
    write_atomic_checked(&path, &bytes, expected, || Ok(()))?;
    Ok(outcome)
}

/// Notes `previous` on a context that Wisp manages. Other contexts are never changed;
/// `false` when nothing was written.
pub fn remember_previous(
    config_dir: &Path,
    name: &str,
    previous: &str,
) -> Result<bool, ContextError> {
    let path = meta_path(config_dir, name);
    let Some((bytes, mut meta)) = read_context_bytes(&path)? else {
        return Ok(false);
    };
    if !meta.metadata.wisp_managed || meta.metadata.previous_context.as_deref() == Some(previous) {
        return Ok(false);
    }
    meta.metadata.previous_context = Some(previous.to_owned());
    let updated = serde_json::to_vec(&meta).map_err(|source| ContextError::Encode {
        path: path.clone(),
        source,
    })?;
    write_atomic_checked(&path, &updated, Expected::Bytes(&bytes), || Ok(()))?;
    Ok(true)
}

/// Deletes the context's `meta.json` and its directory when that is empty then; `false` when
/// there was none.
pub fn remove_context(config_dir: &Path, name: &str) -> Result<bool, ContextError> {
    let path = meta_path(config_dir, name);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => return Err(ContextError::Write { path, source }),
    }
    if let Some(dir) = path.parent() {
        fs::remove_dir(dir).ok();
    }
    Ok(true)
}

/// Every stored context, in any directory depth below `contexts/meta` like the docker CLI
/// looks for them. Unreadable entries are returned separately instead of failing the list.
pub fn stored_contexts(config_dir: &Path) -> Result<StoredContexts, ContextError> {
    let mut found = StoredContexts::default();
    collect(&meta_root(config_dir), &mut found)?;
    found.contexts.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    Ok(found)
}

#[derive(Debug, Default)]
pub struct StoredContexts {
    pub contexts: Vec<(PathBuf, ContextMeta)>,
    pub unreadable: Vec<(PathBuf, ContextError)>,
}

fn collect(dir: &Path, found: &mut StoredContexts) -> Result<(), ContextError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ContextError::Read {
                path: dir.to_path_buf(),
                source,
            });
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let meta_file = path.join(META_FILE);
        if meta_file.is_file() {
            let parsed = fs::read(&meta_file)
                .map_err(|source| ContextError::Read {
                    path: meta_file.clone(),
                    source,
                })
                .and_then(|bytes| parse_meta(&meta_file, &bytes));
            match parsed {
                Ok(meta) => found.contexts.push((meta_file, meta)),
                Err(err) => found.unreadable.push((meta_file, err)),
            }
        }
        collect(&path, found)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use wisp_core::HasErrorCode;

    use super::*;

    const DESKTOP_LINUX_META: &str = r#"{"Name":"desktop-linux","Metadata":{"Description":"Docker Desktop"},"Endpoints":{"docker":{"Host":"npipe:////./pipe/dockerDesktopLinuxEngine","SkipTLSVerify":false}}}"#;

    /// `docker context create wisp` of docker 29.10.2 created this directory name.
    #[test]
    fn context_id_matches_docker_cli() {
        assert_eq!(
            context_id("wisp"),
            "687f2181e010409a3ed1b3fffab531e9aced7207dfd2f456ced081f42e4de084",
        );
        assert_eq!(
            context_id("other"),
            "d9298a10d1b0735837dc4bd85dac641b0f3cef27a47e5d53a54f2f3f5b2fcffa",
        );
    }

    #[test]
    fn meta_round_trips_byte_for_byte() {
        let meta: ContextMeta = serde_json::from_str(DESKTOP_LINUX_META).unwrap();
        assert_eq!(
            meta.docker_host(),
            Some("npipe:////./pipe/dockerDesktopLinuxEngine"),
        );
        assert_eq!(serde_json::to_string(&meta).unwrap(), DESKTOP_LINUX_META);

        let with_extras = r#"{"Name":"x","Metadata":{"Description":"d","Custom":1},"Endpoints":{"docker":{"Host":"tcp://h:2376","SkipTLSVerify":true,"Extra":"e"},"kubernetes":{"a":1}},"Future":true}"#;
        let meta: ContextMeta = serde_json::from_str(with_extras).unwrap();
        assert_eq!(serde_json::to_string(&meta).unwrap(), with_extras);
    }

    #[test]
    fn creates_the_context_in_docker_format() {
        let dir = tempfile::tempdir().unwrap();
        let outcome =
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap();
        assert_eq!(outcome, EnsureOutcome::Created);
        let written = fs::read_to_string(
            dir.path()
                .join("contexts/meta/687f2181e010409a3ed1b3fffab531e9aced7207dfd2f456ced081f42e4de084/meta.json"),
        )
        .unwrap();
        assert_eq!(
            written,
            r#"{"Name":"wisp","Metadata":{"Description":"Wisp","WispManaged":true},"Endpoints":{"docker":{"Host":"npipe:////./pipe/wisp_engine","SkipTLSVerify":false}}}"#,
        );
        let again =
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap();
        assert_eq!(again, EnsureOutcome::Unchanged);
    }

    fn write_meta(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = meta_path(dir, name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn updates_only_the_docker_host_of_its_own_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_meta(
            dir.path(),
            "wisp",
            r#"{"Name":"wisp","Metadata":{"Description":"mine","WispManaged":true},"Endpoints":{"docker":{"Host":"npipe:////./pipe/old","SkipTLSVerify":true}},"Keep":1}"#,
        );
        let outcome =
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap();
        assert_eq!(
            outcome,
            EnsureOutcome::Updated {
                previous_host: Some("npipe:////./pipe/old".to_owned()),
            },
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"Name":"wisp","Metadata":{"Description":"mine","WispManaged":true},"Endpoints":{"docker":{"Host":"npipe:////./pipe/wisp_engine","SkipTLSVerify":false}},"Keep":1}"#,
        );
    }

    #[test]
    fn never_takes_over_a_users_own_wisp_context() {
        let dir = tempfile::tempdir().unwrap();
        let original = r#"{"Name":"wisp","Metadata":{"Description":"my remote box"},"Endpoints":{"docker":{"Host":"tcp://10.0.0.5:2376","SkipTLSVerify":false}},"Storage":{"TLSPath":"tls"}}"#;
        let path = write_meta(dir.path(), "wisp", original);
        let err =
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap_err();
        assert!(matches!(
            &err,
            ContextError::ForeignContext { name, host: Some(host) }
                if name == "wisp" && host == "tcp://10.0.0.5:2376",
        ));
        assert_eq!(err.code(), wisp_core::ErrorCode::Conflict);
        assert!(err.to_string().contains("tcp://10.0.0.5:2376"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let without_endpoint = r#"{"Name":"wisp","Metadata":{},"Endpoints":{}}"#;
        fs::write(&path, without_endpoint).unwrap();
        assert!(matches!(
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp"),
            Err(ContextError::ForeignContext { host: None, .. }),
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), without_endpoint);
    }

    #[test]
    fn adopts_an_unmarked_context_that_already_points_at_wisp() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_meta(
            dir.path(),
            "wisp",
            r#"{"Name":"wisp","Metadata":{"Description":"Wisp"},"Endpoints":{"docker":{"Host":"npipe:////./pipe/wisp_engine","SkipTLSVerify":false}}}"#,
        );
        assert_eq!(
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap(),
            EnsureOutcome::Adopted,
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            r#"{"Name":"wisp","Metadata":{"Description":"Wisp","WispManaged":true},"Endpoints":{"docker":{"Host":"npipe:////./pipe/wisp_engine","SkipTLSVerify":false}}}"#,
        );
        assert_eq!(
            ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap(),
            EnsureOutcome::Unchanged,
        );
    }

    #[test]
    fn refuses_the_reserved_and_invalid_names() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["default", "", "-x", "a/b"] {
            assert!(ensure_context(dir.path(), name, "npipe:////./pipe/x", "x").is_err());
        }
    }

    #[test]
    fn lists_nested_contexts_and_reports_broken_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = meta_root(dir.path());
        let desktop = root.join(context_id("desktop-linux"));
        fs::create_dir_all(&desktop).unwrap();
        fs::write(desktop.join(META_FILE), DESKTOP_LINUX_META).unwrap();
        fs::write(desktop.join(".tmp-meta.json123"), "").unwrap();
        let broken = root.join("nested").join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(META_FILE), "{").unwrap();
        ensure_context(dir.path(), "wisp", "npipe:////./pipe/wisp_engine", "Wisp").unwrap();

        let found = stored_contexts(dir.path()).unwrap();
        let names: Vec<&str> = found
            .contexts
            .iter()
            .map(|(_, meta)| meta.name.as_str())
            .collect();
        assert_eq!(names, ["desktop-linux", "wisp"]);
        assert_eq!(found.unreadable.len(), 1);
        assert_eq!(found.unreadable[0].0, broken.join(META_FILE));
    }

    #[test]
    fn listing_without_contexts_dir_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let found = stored_contexts(dir.path()).unwrap();
        assert!(found.contexts.is_empty() && found.unreadable.is_empty());
    }
}

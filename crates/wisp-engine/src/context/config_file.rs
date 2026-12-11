use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    ContextError,
    fs_util::{read_optional, write_atomic, write_backup},
};

pub const CONFIG_FILE: &str = "config.json";

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// The keys of the docker CLI's `config.json` that Wisp manages. Everything else, `auths`
/// included, stays in `other` and is written back untouched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DockerConfig {
    #[serde(
        rename = "currentContext",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub current_context: Option<String>,
    #[serde(
        rename = "credsStore",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub creds_store: Option<String>,
    #[serde(
        rename = "cliPluginsExtraDirs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cli_plugins_extra_dirs: Option<Vec<PathBuf>>,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

impl DockerConfig {
    pub fn current_context(&self) -> Option<&str> {
        self.current_context
            .as_deref()
            .filter(|name| !name.is_empty())
    }

    pub fn extra_plugin_dirs(&self) -> &[PathBuf] {
        self.cli_plugins_extra_dirs.as_deref().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Compact,
    Indented,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Format {
    layout: Layout,
    indent: Vec<u8>,
    bom: bool,
    trailing_newline: bool,
}

impl Default for Format {
    /// What `docker` itself writes: tab indentation, no trailing newline.
    fn default() -> Self {
        Self {
            layout: Layout::Indented,
            indent: b"\t".to_vec(),
            bom: false,
            trailing_newline: false,
        }
    }
}

impl Format {
    fn detect(bytes: &[u8]) -> Self {
        let bom = bytes.starts_with(UTF8_BOM);
        let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
        let trimmed = body.trim_ascii_end();
        let trailing_newline = trimmed.len() < body.len() && body.ends_with(b"\n");
        if !trimmed.contains(&b'\n') {
            return Self {
                layout: Layout::Compact,
                indent: Vec::new(),
                bom,
                trailing_newline,
            };
        }
        let indent = trimmed
            .split(|&b| b == b'\n')
            .skip(1)
            .map(|line| {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                let width = line
                    .iter()
                    .take_while(|&&b| b == b' ' || b == b'\t')
                    .count();
                (&line[..width], width < line.len())
            })
            .find(|(indent, has_content)| !indent.is_empty() && *has_content)
            .map(|(indent, _)| indent.to_vec())
            .unwrap_or_else(|| b"\t".to_vec());
        Self {
            layout: Layout::Indented,
            indent,
            bom,
            trailing_newline,
        }
    }

    fn render(&self, document: &Map<String, Value>) -> Result<Vec<u8>, serde_json::Error> {
        let mut out = Vec::new();
        if self.bom {
            out.extend_from_slice(UTF8_BOM);
        }
        match self.layout {
            Layout::Compact => serde_json::to_writer(&mut out, document)?,
            Layout::Indented => {
                let formatter = serde_json::ser::PrettyFormatter::with_indent(&self.indent);
                let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
                document.serialize(&mut serializer)?;
            }
        }
        if self.trailing_newline {
            out.push(b'\n');
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Unchanged,
    Written { backup: Option<PathBuf> },
}

/// A loaded `config.json`. Saving keeps the original key order and formatting, writes
/// nothing when no value changed, and backs the old file up first.
#[derive(Debug, Clone)]
pub struct ConfigFile {
    path: PathBuf,
    original: Option<Original>,
    pub config: DockerConfig,
}

#[derive(Debug, Clone)]
struct Original {
    bytes: Vec<u8>,
    document: Map<String, Value>,
    format: Format,
}

impl ConfigFile {
    pub fn load(config_dir: &Path) -> Result<Self, ContextError> {
        let path = config_dir.join(CONFIG_FILE);
        let Some(bytes) = read_optional(&path)? else {
            return Ok(Self {
                path,
                original: None,
                config: DockerConfig::default(),
            });
        };
        let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(&bytes);
        let (document, config) = if body.trim_ascii().is_empty() {
            (Map::new(), DockerConfig::default())
        } else {
            let value: Value =
                serde_json::from_slice(body).map_err(|source| ContextError::Parse {
                    path: path.clone(),
                    source,
                })?;
            let Value::Object(document) = value else {
                return Err(ContextError::NotAnObject { path });
            };
            let config =
                serde_json::from_value(Value::Object(document.clone())).map_err(|source| {
                    ContextError::Parse {
                        path: path.clone(),
                        source,
                    }
                })?;
            (document, config)
        };
        let format = Format::detect(&bytes);
        Ok(Self {
            path,
            original: Some(Original {
                bytes,
                document,
                format,
            }),
            config,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.original.is_some()
    }

    pub fn save(&mut self) -> Result<SaveOutcome, ContextError> {
        let updated = match serde_json::to_value(&self.config) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return Err(ContextError::NotAnObject {
                    path: self.path.clone(),
                });
            }
            Err(source) => {
                return Err(ContextError::Encode {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        let (document, format) = match &self.original {
            Some(original) => {
                let merged = merge_in_order(&original.document, updated);
                if merged == original.document {
                    return Ok(SaveOutcome::Unchanged);
                }
                (merged, original.format.clone())
            }
            None if updated.is_empty() => return Ok(SaveOutcome::Unchanged),
            None => (updated, Format::default()),
        };
        let bytes = format
            .render(&document)
            .map_err(|source| ContextError::Encode {
                path: self.path.clone(),
                source,
            })?;
        let backup = match &self.original {
            Some(original) => Some(write_backup(&self.path, &original.bytes)?),
            None => None,
        };
        write_atomic(&self.path, &bytes)?;
        self.original = Some(Original {
            bytes,
            document,
            format,
        });
        Ok(SaveOutcome::Written { backup })
    }
}

/// Existing keys keep their position, removed keys drop out and new keys go to the end.
fn merge_in_order(
    original: &Map<String, Value>,
    mut updated: Map<String, Value>,
) -> Map<String, Value> {
    let mut merged = Map::new();
    for key in original.keys() {
        if let Some(value) = updated.shift_remove(key) {
            merged.insert(key.clone(), value);
        }
    }
    merged.extend(updated);
    merged
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// Modeled on the owner's config.json from docs/research/docker-desktop-layout.md, as
    /// Docker Desktop 4.26 writes it. `auths` holds a fake entry so it is visibly preserved.
    const DESKTOP_FIXTURE: &str = "{\n\t\"auths\": {\n\t\t\"registry.example.com\": {}\n\t},\n\t\"credsStore\": \"desktop\",\n\t\"currentContext\": \"default\",\n\t\"plugins\": {\n\t\t\"-x-cli-hints\": {\n\t\t\t\"enabled\": \"true\"\n\t\t}\n\t}\n}";

    fn write_config(dir: &Path, text: &str) {
        fs::write(dir.join(CONFIG_FILE), text).unwrap();
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("config.json.wisp-backup-")
            })
            .collect()
    }

    #[test]
    fn reads_the_desktop_fixture() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), DESKTOP_FIXTURE);
        let file = ConfigFile::load(dir.path()).unwrap();
        assert_eq!(file.config.current_context(), Some("default"));
        assert_eq!(file.config.creds_store.as_deref(), Some("desktop"));
        assert!(file.config.extra_plugin_dirs().is_empty());
        assert!(file.config.other.contains_key("auths"));
        assert!(file.config.other.contains_key("plugins"));
    }

    #[test]
    fn unchanged_config_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), DESKTOP_FIXTURE);
        let mut file = ConfigFile::load(dir.path()).unwrap();
        assert_eq!(file.save().unwrap(), SaveOutcome::Unchanged);
        assert!(backups(dir.path()).is_empty());
    }

    #[test]
    fn changing_one_key_keeps_the_rest_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), DESKTOP_FIXTURE);
        let mut file = ConfigFile::load(dir.path()).unwrap();
        file.config.current_context = Some("wisp".to_owned());
        let SaveOutcome::Written {
            backup: Some(backup),
        } = file.save().unwrap()
        else {
            panic!("expected a write with a backup");
        };
        assert_eq!(fs::read_to_string(backup).unwrap(), DESKTOP_FIXTURE);
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            DESKTOP_FIXTURE.replace(
                "\"currentContext\": \"default\"",
                "\"currentContext\": \"wisp\""
            ),
        );
    }

    #[test]
    fn new_keys_are_appended_and_removed_keys_dropped() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "{\"credsStore\":\"desktop\",\"zz\":[1,2]}\n");
        let mut file = ConfigFile::load(dir.path()).unwrap();
        file.config.creds_store = None;
        file.config.cli_plugins_extra_dirs = Some(vec![PathBuf::from("C:/wisp/cli-plugins")]);
        file.save().unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            "{\"zz\":[1,2],\"cliPluginsExtraDirs\":[\"C:/wisp/cli-plugins\"]}\n",
        );
    }

    #[test]
    fn keeps_space_indentation_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let text = "\u{feff}{\n  \"a\": {\n    \"b\": 1\n  }\n}\n";
        write_config(dir.path(), text);
        let mut file = ConfigFile::load(dir.path()).unwrap();
        file.config.current_context = Some("wisp".to_owned());
        file.save().unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            "\u{feff}{\n  \"a\": {\n    \"b\": 1\n  },\n  \"currentContext\": \"wisp\"\n}\n",
        );
    }

    #[test]
    fn missing_file_is_created_like_docker_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = ConfigFile::load(dir.path()).unwrap();
        assert!(!file.exists());
        file.config.current_context = Some("wisp".to_owned());
        assert_eq!(file.save().unwrap(), SaveOutcome::Written { backup: None },);
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            "{\n\t\"currentContext\": \"wisp\"\n}",
        );
    }

    #[test]
    fn rejects_non_objects_and_bad_types() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "[]");
        assert!(matches!(
            ConfigFile::load(dir.path()),
            Err(ContextError::NotAnObject { .. }),
        ));
        write_config(dir.path(), "{\"currentContext\": 3}");
        assert!(matches!(
            ConfigFile::load(dir.path()),
            Err(ContextError::Parse { .. }),
        ));
    }

    #[test]
    fn empty_file_counts_as_empty_config() {
        let dir = tempfile::tempdir().unwrap();
        write_config(dir.path(), "");
        let file = ConfigFile::load(dir.path()).unwrap();
        assert_eq!(file.config, DockerConfig::default());
    }
}

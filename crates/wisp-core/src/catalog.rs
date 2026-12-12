//! A private, opt-in catalog. No execution hooks, secret fields or remote URLs.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const LIMIT: u64 = 16 * 1024;
const INVALID: &str = "Expected a Wisp v1 card or an MCP server with a pinned local image ID.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Card,
    Mcp,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub version: u8,
    pub kind: Kind,
    pub id: String,
    pub author: String,
    pub content: String,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn validate_id(id: &str) -> io::Result<()> {
    if !(1..=48).contains(&id.len())
        || id.starts_with('-')
        || !id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(invalid(
            "Start an ID with a lowercase letter or digit. Only lowercase letters, digits and hyphens are allowed.",
        ));
    }
    Ok(())
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    if !path.symlink_metadata()?.file_type().is_file() {
        return Err(invalid("Choose a regular file."));
    }
    let mut bytes = vec![];
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("Manifest exceeds 16 KiB."));
    }
    Ok(bytes)
}

fn create(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create_new(path)?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

impl Entry {
    pub fn from_file(path: &Path) -> io::Result<Self> {
        let entry: Self = serde_json::from_slice(&read(path)?).map_err(|_| invalid(INVALID))?;
        validate_id(&entry.id)?;
        let valid = match entry.kind {
            Kind::Card => {
                !entry.content.trim().is_empty()
                    && !entry
                        .content
                        .chars()
                        .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
            }
            Kind::Mcp => entry.content.strip_prefix("sha256:").is_some_and(|id| {
                id.len() == 64
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            }),
        };
        if entry.version != 1
            || !valid
            || entry.author.trim().is_empty()
            || entry.author.len() > 80
            || !entry
                .author
                .bytes()
                .all(|c| c.is_ascii_graphic() || c == b' ')
        {
            return Err(invalid(INVALID));
        }
        Ok(entry)
    }

    pub fn permissions(&self) -> String {
        match self.kind {
            Kind::Card => "Display plain text only. No code, engine or network access.".into(),
            Kind::Mcp => format!(
                "Run local image {} when requested by an MCP client. The server sees client requests. No network, host mounts or Docker socket.",
                self.content,
            ),
        }
    }
}

pub struct Catalog(PathBuf);

impl Catalog {
    pub fn new(data: &Path) -> Self {
        Self(data.join("tools-v1"))
    }

    fn path(&self, id: &str, suffix: &str) -> io::Result<PathBuf> {
        validate_id(id)?;
        Ok(self.0.join(format!("item-{id}.{suffix}")))
    }

    pub fn install(&self, source: &Path, kind: Kind) -> io::Result<Entry> {
        let entry = Entry::from_file(source)?;
        if entry.kind != kind {
            return Err(invalid("Choose the matching Tools tab for this manifest."));
        }
        let path = self.path(&entry.id, "json")?;
        fs::create_dir_all(&self.0)?;
        if self.path(&entry.id, "approved")?.try_exists()? {
            return Err(invalid("An approval already exists for this ID."));
        }
        let bytes = serde_json::to_vec(&entry)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid(INVALID));
        }
        create(&path, &bytes)?;
        Ok(entry)
    }

    pub fn get(&self, id: &str, kind: Kind) -> io::Result<Entry> {
        let entry = Entry::from_file(&self.path(id, "json")?)?;
        if entry.id != id || entry.kind != kind {
            return Err(invalid("Manifest ID or type does not match."));
        }
        Ok(entry)
    }

    pub fn approved(&self, entry: &Entry) -> bool {
        self.path(&entry.id, "approved")
            .and_then(|p| Entry::from_file(&p))
            .is_ok_and(|saved| saved == *entry)
    }

    pub fn enable(&self, reviewed: &Entry) -> io::Result<()> {
        if self.get(&reviewed.id, reviewed.kind)? != *reviewed {
            return Err(invalid("Manifest changed. Review again before enabling."));
        }
        create(
            &self.path(&reviewed.id, "approved")?,
            &serde_json::to_vec(reviewed)?,
        )
    }

    pub fn disable(&self, entry: &Entry) -> io::Result<()> {
        let path = self.path(&entry.id, "approved")?;
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn remove(&self, entry: &Entry) -> io::Result<()> {
        if self.get(&entry.id, entry.kind)? != *entry {
            return Err(invalid("Manifest changed. Review it again."));
        }
        self.disable(entry)?;
        fs::remove_file(self.path(&entry.id, "json")?)
    }

    pub fn list(&self, kind: Kind) -> io::Result<Vec<Entry>> {
        if !self.0.try_exists()? {
            return Ok(vec![]);
        }
        let mut entries = vec![];
        for item in fs::read_dir(&self.0)? {
            let name = item?.file_name();
            if let Some(id) = name
                .to_str()
                .and_then(|s| s.strip_prefix("item-"))
                .and_then(|s| s.strip_suffix(".json"))
                && let Ok(entry) = self.get(id, kind)
            {
                entries.push(entry);
            }
            if entries.len() == 100 {
                break;
            }
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(entries)
    }

    pub fn server(&self, id: &str, image: &str) -> io::Result<Entry> {
        let entry = self.get(id, Kind::Mcp)?;
        if entry.content != image || !self.approved(&entry) {
            return Err(invalid(
                "This MCP server is disabled or its image has changed.",
            ));
        }
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_inert_and_does_not_replace_an_existing_card() {
        let tmp = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(tmp.path());
        let source = tmp.path().join("card.json");
        fs::write(
            &source,
            r#"{"version":1,"id":"help","author":"Test","kind":"card","content":"Notes"}"#,
        )
        .unwrap();
        let card = catalog.install(&source, Kind::Card).unwrap();
        assert!(catalog.install(&source, Kind::Card).is_err());
        assert_eq!(catalog.list(Kind::Card).unwrap().len(), 1);
        assert!(!catalog.approved(&card));
        catalog.enable(&card).unwrap();
        assert!(catalog.approved(&card));
        assert!(catalog.server("help", "Notes").is_err());
        catalog.disable(&card).unwrap();
        assert!(!catalog.approved(&card));
        catalog.remove(&card).unwrap();
        assert!(source.is_file());
        assert!(catalog.list(Kind::Card).unwrap().is_empty());
    }

    #[test]
    fn rejects_unknown_permissions_and_unsafe_manifest_names() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("manifest.json");
        assert!(validate_id("1-demo").is_ok());
        for id in ["-demo", "../bad", "Bad", "x:y", "a/b", ""] {
            assert!(validate_id(id).is_err());
        }
        for text in [
            r#"{"version":1,"id":"test","author":"a","kind":"card","content":"hi","exec":"extra"}"#,
            r#"{"version":1,"id":"test","author":"a","kind":"mcp","content":"test:latest"}"#,
        ] {
            fs::write(&file, text).unwrap();
            assert!(Entry::from_file(&file).is_err());
        }
    }

    #[test]
    fn approvals_bind_to_exact_image_and_are_revocable() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("server.json");
        let image = format!("sha256:{}", "a".repeat(64));
        let source =
            serde_json::json!({"version":1,"id":"test","author":"a","kind":"mcp","content":image});
        fs::write(&file, source.to_string()).unwrap();
        let catalog = Catalog::new(tmp.path());
        let entry = catalog.install(&file, Kind::Mcp).unwrap();
        assert!(catalog.server("test", &image).is_err());
        catalog.enable(&entry).unwrap();
        assert!(catalog.server("test", &image).is_ok());
        assert!(catalog.server("test", "other").is_err());
        let mut changed = entry.clone();
        changed.content = format!("sha256:{}", "b".repeat(64));
        fs::write(
            catalog.path("test", "json").unwrap(),
            serde_json::to_vec(&changed).unwrap(),
        )
        .unwrap();
        assert!(catalog.server("test", &changed.content).is_err());
        assert!(catalog.enable(&entry).is_err());
        catalog.disable(&changed).unwrap();
        assert!(!catalog.approved(&entry));
    }
}

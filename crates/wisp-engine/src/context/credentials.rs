//! Docker Desktop's `desktop` credential helper leaves with Docker Desktop (GH-57). Wisp
//! ships `docker-credential-wincred.exe`, which reads the same Windows Credential Manager.

use std::path::Path;

use serde_json::Value;

use super::{ConfigFile, ContextError, DockerConfig, SaveOutcome};

pub const DESKTOP_HELPER: &str = "desktop";
pub const WINCRED_HELPER: &str = "wincred";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialSwitch {
    /// `credsStore` was `desktop`.
    pub store: bool,
    /// Registries whose `credHelpers` entry was `desktop`.
    pub helpers: Vec<String>,
    /// Registries whose logins now go through `wincred`.
    pub registries: Vec<String>,
    pub saved: SaveOutcome,
}

impl CredentialSwitch {
    pub fn changed(&self) -> bool {
        self.store || !self.helpers.is_empty()
    }
}

/// Whether `config.json` still names the `desktop` helper.
pub fn uses_desktop_helper(config: &DockerConfig) -> bool {
    config.creds_store.as_deref() == Some(DESKTOP_HELPER)
        || helpers(config).any(|(_, helper)| helper == DESKTOP_HELPER)
}

/// Replaces `desktop` with `wincred` in `credsStore` and `credHelpers`. The old file is backed
/// up first, and every other key, `auths` included, stays as it was.
pub fn switch_desktop_helper(config_dir: &Path) -> Result<CredentialSwitch, ContextError> {
    let ((store, helpers, registries), saved) = ConfigFile::update(config_dir, |config| {
        let store = config.creds_store.as_deref() == Some(DESKTOP_HELPER);
        if store {
            config.creds_store = Some(WINCRED_HELPER.to_owned());
        }
        let mut switched = Vec::new();
        if let Some(Value::Object(map)) = config.other.get_mut("credHelpers") {
            for (registry, helper) in map.iter_mut() {
                if helper.as_str() == Some(DESKTOP_HELPER) {
                    *helper = Value::from(WINCRED_HELPER);
                    switched.push(registry.clone());
                }
            }
        }
        let mut registries = switched.clone();
        if store {
            let helped: Vec<String> = helpers(config).map(|(r, _)| r.to_owned()).collect();
            registries.extend(
                auths(config)
                    .filter(|registry| !helped.iter().any(|h| h == registry))
                    .map(str::to_owned),
            );
        }
        registries.sort();
        registries.dedup();
        Ok((store, switched, registries))
    })?;
    Ok(CredentialSwitch {
        store,
        helpers,
        registries,
        saved,
    })
}

fn helpers(config: &DockerConfig) -> impl Iterator<Item = (&str, &str)> {
    config
        .other
        .get("credHelpers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(registry, helper)| Some((registry.as_str(), helper.as_str()?)))
}

fn auths(config: &DockerConfig) -> impl Iterator<Item = &str> {
    config
        .other
        .get("auths")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(registry, _)| registry.as_str())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::context::CONFIG_FILE;

    const DESKTOP: &str = "{\n\t\"auths\": {\n\t\t\"https://index.docker.io/v1/\": {},\n\t\t\"ghcr.io\": {}\n\t},\n\t\"credsStore\": \"desktop\",\n\t\"credHelpers\": {\n\t\t\"ghcr.io\": \"desktop\",\n\t\t\"123.dkr.ecr.eu-west-1.amazonaws.com\": \"ecr-login\"\n\t},\n\t\"currentContext\": \"desktop-linux\",\n\t\"plugins\": {\n\t\t\"-x-cli-hints\": {\n\t\t\t\"enabled\": \"true\"\n\t\t}\n\t}\n}";

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn desktop_becomes_wincred_after_a_backup_and_the_rest_stays() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(CONFIG_FILE), DESKTOP).unwrap();

        let switch = switch_desktop_helper(dir.path()).unwrap();

        assert!(switch.store);
        assert_eq!(switch.helpers, ["ghcr.io"]);
        assert_eq!(
            switch.registries,
            ["ghcr.io", "https://index.docker.io/v1/"],
        );
        let SaveOutcome::Written {
            backup: Some(backup),
        } = &switch.saved
        else {
            panic!("no backup: {:?}", switch.saved);
        };
        assert_eq!(fs::read_to_string(backup).unwrap(), DESKTOP);
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            DESKTOP
                .replace("\"credsStore\": \"desktop\"", "\"credsStore\": \"wincred\"")
                .replace("\"ghcr.io\": \"desktop\"", "\"ghcr.io\": \"wincred\""),
        );
        assert_eq!(files(dir.path()).len(), 2);
    }

    #[test]
    fn a_config_without_the_desktop_helper_is_not_touched() {
        let dir = tempfile::tempdir().unwrap();
        let text = DESKTOP
            .replace("\"credsStore\": \"desktop\"", "\"credsStore\": \"wincred\"")
            .replace("\"ghcr.io\": \"desktop\"", "\"ghcr.io\": \"wincred\"");
        fs::write(dir.path().join(CONFIG_FILE), &text).unwrap();
        let config = ConfigFile::load(dir.path()).unwrap().config;
        assert!(!uses_desktop_helper(&config));

        let switch = switch_desktop_helper(dir.path()).unwrap();

        assert!(!switch.changed());
        assert_eq!(switch.saved, SaveOutcome::Unchanged);
        assert_eq!(files(dir.path()), [CONFIG_FILE]);
        assert_eq!(
            fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            text,
        );
    }

    #[test]
    fn a_missing_config_stays_missing() {
        let dir = tempfile::tempdir().unwrap();
        let switch = switch_desktop_helper(dir.path()).unwrap();
        assert!(!switch.changed());
        assert!(files(dir.path()).is_empty());
    }
}

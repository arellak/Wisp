//! Undoes Wisp's changes to the docker CLI configuration when Wisp is uninstalled (GH-61).
//! Contexts and plugin directories that are not Wisp's are never changed.

use std::path::Path;

use super::{
    ContextError, DEFAULT_CONTEXT, WISP_CONTEXT,
    config_file::{ConfigFile, SaveOutcome},
    meta,
    plugins::same_path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WispContextState {
    Absent,
    /// A `wisp` context that Wisp did not create; it stays, and so does `currentContext`.
    Foreign,
    Removed,
}

/// What happened to `currentContext`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentChange {
    /// It did not name `wisp`.
    Unchanged,
    /// Back to the context that was current before `wisp context use`.
    Restored(String),
    /// Back to `default`: the earlier context is unknown or gone.
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCleanup {
    pub context: WispContextState,
    pub current: CurrentChange,
    pub saved: SaveOutcome,
}

/// Switches docker away from the `wisp` context, back to the one noted when Wisp took over
/// if it still exists, and deletes the context. `config.json` changes first, so docker never
/// points at a missing context.
pub fn remove_wisp_context(config_dir: &Path) -> Result<ContextCleanup, ContextError> {
    let stored = meta::read_context(config_dir, WISP_CONTEXT)?;
    let previous = match &stored {
        Some(found) if !found.metadata.wisp_managed => {
            return Ok(ContextCleanup {
                context: WispContextState::Foreign,
                current: CurrentChange::Unchanged,
                saved: SaveOutcome::Unchanged,
            });
        }
        Some(found) => found.metadata.previous_context.clone(),
        None => None,
    };
    let restore = previous.filter(|name| {
        name != WISP_CONTEXT
            && name != DEFAULT_CONTEXT
            && matches!(meta::read_context(config_dir, name), Ok(Some(_)))
    });
    let (current, saved) = ConfigFile::update(config_dir, |config| {
        if config.current_context() != Some(WISP_CONTEXT) {
            return Ok(CurrentChange::Unchanged);
        }
        config.current_context.clone_from(&restore);
        Ok(match &restore {
            Some(name) => CurrentChange::Restored(name.clone()),
            None => CurrentChange::Default,
        })
    })?;
    let context = if meta::remove_context(config_dir, WISP_CONTEXT)? {
        WispContextState::Removed
    } else {
        WispContextState::Absent
    };
    Ok(ContextCleanup {
        context,
        current,
        saved,
    })
}

/// Takes Wisp's plugin directory out of `cliPluginsExtraDirs`; `false` when it was not listed.
pub fn remove_plugin_dir(config_dir: &Path, wisp_dir: &Path) -> Result<bool, ContextError> {
    let (removed, _) = ConfigFile::update(config_dir, |config| {
        let Some(dirs) = config.cli_plugins_extra_dirs.as_mut() else {
            return Ok(false);
        };
        let before = dirs.len();
        dirs.retain(|dir| !same_path(dir, wisp_dir));
        let removed = dirs.len() != before;
        if dirs.is_empty() && removed {
            config.cli_plugins_extra_dirs = None;
        }
        Ok(removed)
    })?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::context::{CONFIG_FILE, EnvOverrides, ensure_wisp_context, meta_path, use_context};

    const DESKTOP_CONFIG: &str = "{\n\t\"auths\": {},\n\t\"credsStore\": \"desktop\",\n\t\"currentContext\": \"desktop-linux\"\n}";
    const DESKTOP_LINUX_META: &str = r#"{"Name":"desktop-linux","Metadata":{"Description":"Docker Desktop"},"Endpoints":{"docker":{"Host":"npipe:////./pipe/dockerDesktopLinuxEngine","SkipTLSVerify":false}}}"#;

    fn desktop_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(CONFIG_FILE), DESKTOP_CONFIG).unwrap();
        let meta = meta_path(dir.path(), "desktop-linux");
        fs::create_dir_all(meta.parent().unwrap()).unwrap();
        fs::write(meta, DESKTOP_LINUX_META).unwrap();
        dir
    }

    fn config(dir: &Path) -> String {
        fs::read_to_string(dir.join(CONFIG_FILE)).unwrap()
    }

    fn take_over(dir: &Path) {
        ensure_wisp_context(dir).unwrap();
        use_context(dir, WISP_CONTEXT, &EnvOverrides::default()).unwrap();
    }

    #[test]
    fn restores_the_context_that_was_current_before_wisp() {
        let dir = desktop_dir();
        let desktop_meta = fs::read(meta_path(dir.path(), "desktop-linux")).unwrap();
        take_over(dir.path());
        assert!(config(dir.path()).contains("\"currentContext\": \"wisp\""));

        let cleanup = remove_wisp_context(dir.path()).unwrap();
        assert_eq!(cleanup.context, WispContextState::Removed);
        assert_eq!(
            cleanup.current,
            CurrentChange::Restored("desktop-linux".to_owned()),
        );
        assert_eq!(config(dir.path()), DESKTOP_CONFIG);
        let wisp_meta = meta_path(dir.path(), WISP_CONTEXT);
        assert!(!wisp_meta.exists());
        assert!(!wisp_meta.parent().unwrap().exists());
        assert_eq!(
            fs::read(meta_path(dir.path(), "desktop-linux")).unwrap(),
            desktop_meta,
        );
    }

    #[test]
    fn falls_back_to_default_when_the_earlier_context_is_gone() {
        let dir = desktop_dir();
        take_over(dir.path());
        fs::remove_file(meta_path(dir.path(), "desktop-linux")).unwrap();
        let cleanup = remove_wisp_context(dir.path()).unwrap();
        assert_eq!(cleanup.current, CurrentChange::Default);
        assert!(!config(dir.path()).contains("currentContext"));
        assert!(config(dir.path()).contains("\"credsStore\": \"desktop\""));
    }

    #[test]
    fn leaves_another_current_context_alone() {
        let dir = desktop_dir();
        take_over(dir.path());
        use_context(dir.path(), "desktop-linux", &EnvOverrides::default()).unwrap();
        let before = config(dir.path());
        let cleanup = remove_wisp_context(dir.path()).unwrap();
        assert_eq!(cleanup.current, CurrentChange::Unchanged);
        assert_eq!(cleanup.saved, SaveOutcome::Unchanged);
        assert_eq!(cleanup.context, WispContextState::Removed);
        assert_eq!(config(dir.path()), before);
    }

    #[test]
    fn never_touches_a_foreign_wisp_context() {
        let dir = desktop_dir();
        let foreign = r#"{"Name":"wisp","Metadata":{},"Endpoints":{"docker":{"Host":"tcp://10.0.0.5:2375","SkipTLSVerify":false}}}"#;
        let path = meta_path(dir.path(), WISP_CONTEXT);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, foreign).unwrap();
        let current = DESKTOP_CONFIG.replace("desktop-linux", "wisp");
        fs::write(dir.path().join(CONFIG_FILE), &current).unwrap();

        let cleanup = remove_wisp_context(dir.path()).unwrap();
        assert_eq!(cleanup.context, WispContextState::Foreign);
        assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
        assert_eq!(config(dir.path()), current);
    }

    #[test]
    fn nothing_to_do_without_a_docker_config() {
        let dir = tempfile::tempdir().unwrap();
        let cleanup = remove_wisp_context(dir.path()).unwrap();
        assert_eq!(cleanup.context, WispContextState::Absent);
        assert_eq!(cleanup.current, CurrentChange::Unchanged);
        assert!(!dir.path().join(CONFIG_FILE).exists());
        assert!(!remove_plugin_dir(dir.path(), Path::new(r"C:\Wisp\bin\cli-plugins")).unwrap());
        assert!(!dir.path().join(CONFIG_FILE).exists());
    }

    #[test]
    fn a_dangling_current_wisp_falls_back_to_default() {
        let dir = desktop_dir();
        let current = DESKTOP_CONFIG.replace("desktop-linux", "wisp");
        fs::write(dir.path().join(CONFIG_FILE), current).unwrap();
        let cleanup = remove_wisp_context(dir.path()).unwrap();
        assert_eq!(cleanup.context, WispContextState::Absent);
        assert_eq!(cleanup.current, CurrentChange::Default);
    }

    #[test]
    fn only_wisps_plugin_dir_leaves_cli_plugins_extra_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let wisp = dir.path().join("Wisp").join("bin").join("cli-plugins");
        let other = dir.path().join("tools").join("cli-plugins");
        let text = serde_json::json!({
            "auths": {},
            "cliPluginsExtraDirs": [&wisp, &other],
        })
        .to_string();
        fs::write(dir.path().join(CONFIG_FILE), text).unwrap();
        assert!(remove_plugin_dir(dir.path(), &wisp).unwrap());
        let file = ConfigFile::load(dir.path()).unwrap();
        assert_eq!(file.config.extra_plugin_dirs(), [other]);
        assert!(!remove_plugin_dir(dir.path(), &wisp).unwrap());

        let only = serde_json::json!({ "cliPluginsExtraDirs": [&wisp] }).to_string();
        fs::write(dir.path().join(CONFIG_FILE), only).unwrap();
        assert!(remove_plugin_dir(dir.path(), &wisp).unwrap());
        assert!(!config(dir.path()).contains("cliPluginsExtraDirs"));
    }
}

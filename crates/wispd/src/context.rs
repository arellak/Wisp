//! Set up the CLI context only after the primary Docker listener has bound.
use std::path::Path;
use tracing::warn;
use wisp_engine::context::{self, ContextError};

pub fn maintain(enabled: bool, pipe: &str, isolated: bool) {
    if !enabled {
        return;
    }
    let config = context::docker_config_dir();
    if isolated {
        // Test daemons must never repoint the normal user's context, even when
        // DOCKER_CONFIG is inherited from the shell running the tests.
        let Some(home) = std::env::var_os("WISP_HOME").filter(|p| !p.is_empty()) else {
            return;
        };
        if !config
            .as_ref()
            .is_ok_and(|dir| dir.starts_with(Path::new(&home)))
        {
            return;
        }
    }
    if let Err(error) = config.and_then(|dir| context::ensure_wisp_context_for_pipe(&dir, pipe)) {
        match error {
            ContextError::ForeignContext { .. } => {
                warn!("a foreign wisp context exists, leaving it untouched")
            }
            error => warn!(%error, "could not maintain the wisp Docker context"),
        }
    }
}

//! Machine restrictions are separate from user-editable settings and IPC payloads.
use crate::{Config, config::ConfigError};
use std::sync::OnceLock;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Policy {
    pub disable_telemetry: bool,
    pub disable_default_pipe: bool,
    pub require_dedicated_vm: bool,
    pub disable_update_checks: bool,
    pub disable_wsl_bridge: bool,
    pub disable_tools: bool,
    pub disable_remote_backups: bool,
    pub deny_privileged_containers: bool,
    pub deny_host_namespaces: bool,
    pub deny_engine_socket_mounts: bool,
}

static POLICY: OnceLock<Policy> = OnceLock::new();

pub fn current() -> Policy {
    POLICY.get().copied().unwrap_or_default()
}

impl Policy {
    pub fn install(self) -> Result<(), ConfigError> {
        POLICY
            .set(self)
            .map_err(|_| ConfigError::Invalid("Machine policy already loaded".into()))
    }

    pub fn apply(self, config: &mut Config) {
        if self.disable_telemetry {
            config.general.telemetry = false;
        }
        if self.disable_default_pipe {
            config.docker.serve_default_pipe = false;
        }
        if self.disable_update_checks {
            config.updates.check = false;
        }
    }

    pub fn check(self, config: &Config) -> Result<(), ConfigError> {
        let key = if self.disable_telemetry && config.general.telemetry {
            "general.telemetry"
        } else if self.disable_default_pipe && config.docker.serve_default_pipe {
            "docker.serve_default_pipe"
        } else if self.disable_update_checks && config.updates.check {
            "updates.check"
        } else {
            return Ok(());
        };
        Err(ConfigError::Invalid(format!(
            "{key} is disabled by machine policy",
        )))
    }

    pub fn check_wsl(self) -> Result<(), ConfigError> {
        if self.require_dedicated_vm {
            return Err(ConfigError::Invalid(
                "Machine policy requires a dedicated VM. This release only supports shared WSL. Wisp cannot start the engine.".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_precedes_user_input_and_rejects_reenable() {
        let mut config = Config::default();
        config.docker.serve_default_pipe = true;
        let original = config.clone();
        Policy::default().apply(&mut config);
        assert_eq!(config, original);
        let policy = Policy {
            disable_telemetry: true,
            disable_default_pipe: true,
            disable_update_checks: true,
            ..Policy::default()
        };
        policy.apply(&mut config);
        assert!(!config.general.telemetry && !config.docker.serve_default_pipe);
        assert!(!config.updates.check);
        config.updates.check = true;
        assert!(policy.check(&config).is_err());
        config.updates.check = false;
        policy.check(&config).unwrap();
        config.general.telemetry = true;
        assert!(policy.check(&config).is_err());
        config.general.telemetry = false;
        config.docker.serve_default_pipe = true;
        assert!(policy.check(&config).is_err());
        assert!(policy.check_wsl().is_ok());
        assert!(
            Policy {
                require_dedicated_vm: true,
                ..policy
            }
            .check_wsl()
            .is_err(),
        );
    }
}

//! What the user still has to do by hand: logins, the docker context and containers.

use std::{collections::BTreeMap, fmt};

use serde::Serialize;

use crate::plan::Plan;

/// The parts of the docker CLI's `config.json` the notes need. Secrets are never read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientConfig {
    pub creds_store: Option<String>,
    pub cred_helpers: BTreeMap<String, String>,
    /// Registries with a login, from the keys of `auths`.
    pub registries: Vec<String>,
    pub current_context: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Note {
    /// Logins stay in Windows Credential Manager; nothing is copied.
    CredentialsStay {
        helper: String,
        registries: Vec<String>,
    },
    CredentialsInConfig {
        registries: Vec<String>,
    },
    SwitchContext {
        current: String,
    },
    RecreateContainers {
        names: Vec<String>,
    },
    ComposeUp {
        project: String,
        working_dir: Option<String>,
        command: String,
    },
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CredentialsStay { helper, registries } => {
                write!(
                    f,
                    "Registry logins are not copied. The `{helper}` credential helper keeps them \
                     in Windows Credential Manager (wincred), where they stay"
                )?;
                if !registries.is_empty() {
                    write!(f, " ({})", registries.join(", "))?;
                }
                if helper == "desktop" {
                    f.write_str(
                        ". Once Docker Desktop is uninstalled, set \"credsStore\": \"wincred\" \
                         in config.json; Wisp ships docker-credential-wincred, and if a \
                         registry then asks again, run `docker login` for it",
                    )?;
                }
                f.write_str(".")
            }
            Self::CredentialsInConfig { registries } => write!(
                f,
                "Registry logins for {} are stored in config.json itself and keep working.",
                registries.join(", "),
            ),
            Self::SwitchContext { current } => write!(
                f,
                "docker still uses the `{current}` context; run `wisp context use` to switch it \
                 to Wisp.",
            ),
            Self::RecreateContainers { names } => write!(
                f,
                "Containers are not migrated: recreate {} on Wisp with `docker run` (see \
                 `docker inspect` on Docker Desktop for the options). Their volumes and images \
                 are already here.",
                names.join(", "),
            ),
            Self::ComposeUp {
                project,
                working_dir,
                command,
            } => {
                write!(f, "Compose project {project}: run `{command}`")?;
                if let Some(dir) = working_dir {
                    write!(f, " in {dir}")?;
                }
                f.write_str(".")
            }
        }
    }
}

pub fn notes(plan: &Plan, client: &ClientConfig) -> Vec<Note> {
    let mut notes = Vec::new();
    let helpers: Vec<&str> = client
        .creds_store
        .iter()
        .map(String::as_str)
        .chain(client.cred_helpers.values().map(String::as_str))
        .filter(|helper| !helper.is_empty())
        .collect();
    if let Some(helper) = helpers.first() {
        notes.push(Note::CredentialsStay {
            helper: (*helper).to_owned(),
            registries: client.registries.clone(),
        });
    } else if !client.registries.is_empty() {
        notes.push(Note::CredentialsInConfig {
            registries: client.registries.clone(),
        });
    }
    let current = client.current_context.as_deref().unwrap_or("default");
    if current != "wisp" {
        notes.push(Note::SwitchContext {
            current: current.to_owned(),
        });
    }
    if !plan.containers.is_empty() {
        notes.push(Note::RecreateContainers {
            names: plan.containers.iter().map(|c| c.name.clone()).collect(),
        });
    }
    notes.extend(plan.compose_projects.iter().map(|project| Note::ComposeUp {
        project: project.name.clone(),
        working_dir: project.working_dir.clone(),
        command: project.up_command(),
    }));
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::EngineInfo;

    fn empty_plan() -> Plan {
        let info = EngineInfo {
            id: "x".to_owned(),
            name: String::new(),
            operating_system: String::new(),
            os_type: "linux".to_owned(),
            server_version: String::new(),
            containerd_store: false,
        };
        Plan {
            source: info.clone(),
            target: info,
            images: Vec::new(),
            volumes: Vec::new(),
            containers: Vec::new(),
            compose_projects: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn the_desktop_helper_keeps_logins_and_the_context_is_pointed_out() {
        let client = ClientConfig {
            creds_store: Some("desktop".to_owned()),
            registries: vec!["https://index.docker.io/v1/".to_owned()],
            current_context: Some("desktop-linux".to_owned()),
            ..ClientConfig::default()
        };
        let notes = notes(&empty_plan(), &client);
        assert_eq!(notes.len(), 2);
        let text = notes[0].to_string();
        assert!(
            text.contains("wincred") && text.contains("index.docker.io"),
            "{text}"
        );
        assert!(notes[1].to_string().contains("wisp context use"));
    }

    #[test]
    fn no_helper_and_the_wisp_context_need_no_switch_note() {
        let client = ClientConfig {
            registries: vec!["ghcr.io".to_owned()],
            current_context: Some("wisp".to_owned()),
            ..ClientConfig::default()
        };
        assert_eq!(
            notes(&empty_plan(), &client),
            [Note::CredentialsInConfig {
                registries: vec!["ghcr.io".to_owned()],
            }],
        );
        assert!(
            notes(
                &empty_plan(),
                &ClientConfig {
                    current_context: Some("wisp".to_owned()),
                    ..ClientConfig::default()
                }
            )
            .is_empty()
        );
    }
}

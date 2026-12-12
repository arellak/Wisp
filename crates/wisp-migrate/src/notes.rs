//! What the user still has to do by hand: logins, the docker context, containers and, at the
//! end, Docker Desktop itself.

use std::{collections::BTreeMap, fmt, path::PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::{
    containers::ContainerSkip,
    plan::{ContainerAction, Plan, VolumeSkip},
};

/// The parts of the docker CLI's `config.json` the notes need. Secrets are never read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientConfig {
    pub creds_store: Option<String>,
    /// `credHelpers`: registry to helper name.
    pub cred_helpers: BTreeMap<String, String>,
    /// Registries with a login, from the keys of `auths`.
    pub registries: Vec<String>,
    pub current_context: Option<String>,
}

impl ClientConfig {
    /// From `config.json`'s `credsStore` and current context, and `credHelpers` and `auths`
    /// among its other keys.
    pub fn from_parts(
        creds_store: Option<String>,
        current_context: Option<String>,
        other: &Map<String, Value>,
    ) -> Self {
        let keys = |key: &str| {
            other
                .get(key)
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
        };
        Self {
            creds_store,
            cred_helpers: keys("credHelpers")
                .map(|(registry, helper)| {
                    (
                        registry.clone(),
                        helper.as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect(),
            registries: keys("auths")
                .map(|(registry, _)| registry.clone())
                .collect(),
            current_context,
        }
    }
}

/// Where a credential helper keeps the logins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum CredentialHelper {
    /// Docker Desktop's own helper; it stores into Windows Credential Manager and leaves with
    /// Docker Desktop.
    Desktop,
    Wincred,
    /// A helper with its own source, such as `ecr-login` or `gcloud`.
    Other(String),
}

impl CredentialHelper {
    fn new(name: &str) -> Self {
        match name {
            "desktop" => Self::Desktop,
            "wincred" => Self::Wincred,
            other => Self::Other(other.to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Note {
    /// Logins are not copied; where they live decides what the user has to do.
    Credentials {
        helper: CredentialHelper,
        /// The helper is `credsStore`, not a `credHelpers` entry.
        store: bool,
        registries: Vec<String>,
    },
    CredentialsInConfig {
        registries: Vec<String>,
    },
    /// `desktop` was replaced with `wincred` in config.json.
    CredentialsSwitched {
        registries: Vec<String>,
        backup: Option<PathBuf>,
    },
    SwitchContext {
        current: String,
    },
    /// Standalone containers that are not recreated, leaving out those that only wait for a
    /// volume the plan explains how to copy.
    RecreateContainers {
        names: Vec<String>,
    },
    /// Standalone containers recreated, stopped.
    StartContainers {
        names: Vec<String>,
    },
    ComposeUp {
        project: String,
        working_dir: Option<String>,
        command: String,
    },
    UninstallDockerDesktop,
}

impl fmt::Display for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Credentials {
                helper,
                store,
                registries,
            } => {
                f.write_str("Registry logins")?;
                if !registries.is_empty() {
                    write!(f, " for {}", registries.join(", "))?;
                }
                match helper {
                    CredentialHelper::Desktop => write!(
                        f,
                        " are not copied. Docker Desktop's `desktop` credential helper keeps \
                         them in Windows Credential Manager, where Wisp's `wincred` helper most \
                         likely finds them as well. docker-credential-desktop goes away with \
                         Docker Desktop: after uninstalling it, change \"desktop\" to \
                         \"wincred\" in config.json ({}), and run `docker login` for any \
                         registry that asks again.",
                        if *store { "credsStore" } else { "credHelpers" },
                    ),
                    CredentialHelper::Wincred => f.write_str(
                        " stay in Windows Credential Manager (`wincred`) and keep working with \
                         Wisp.",
                    ),
                    CredentialHelper::Other(name) => write!(
                        f,
                        " come from the `{name}` credential helper, not from Docker Desktop, and \
                         keep working as long as docker-credential-{name}.exe stays on PATH. If \
                         it lies in Docker Desktop's resources\\bin folder, install it \
                         separately before uninstalling Docker Desktop.",
                    ),
                }
            }
            Self::CredentialsInConfig { registries } => write!(
                f,
                "Registry logins for {} are stored in config.json itself and keep working.",
                registries.join(", "),
            ),
            Self::CredentialsSwitched { registries, backup } => {
                f.write_str(
                    "config.json now uses Wisp's `wincred` credential helper instead of Docker \
                     Desktop's `desktop` helper. Both keep logins in Windows Credential \
                     Manager, so they most likely keep working",
                )?;
                if !registries.is_empty() {
                    write!(
                        f,
                        "; if docker asks for a login, run `docker login` again for {}",
                        registries.join(", "),
                    )?;
                }
                f.write_str(".")?;
                if let Some(backup) = backup {
                    write!(f, " The old file is saved as {}.", backup.display())?;
                }
                Ok(())
            }
            Self::SwitchContext { current } => write!(
                f,
                "docker still uses the `{current}` context; run `wisp context use` to switch it \
                 to Wisp.",
            ),
            Self::RecreateContainers { names } => write!(
                f,
                "Containers {} are not recreated on Wisp; run them again with `docker run` \
                 (see `docker inspect` on Docker Desktop for the options). Their volumes and \
                 images are on Wisp once migrated.",
                names.join(", "),
            ),
            Self::StartContainers { names } => write!(
                f,
                "Containers {} are created on Wisp but not started. Start them with `docker \
                 start` once Docker Desktop has quit, so their ports are free. Files changed \
                 inside a container, outside its volumes, stay on Docker Desktop.",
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
            Self::UninstallDockerDesktop => f.write_str(
                "Docker Desktop was only read and still holds all its data. Keep it until your \
                 containers run on Wisp, then quit it. Each start of Docker Desktop resets \
                 credsStore and currentContext in config.json, so if you keep it installed, \
                 turn off \"Start Docker Desktop when you sign in\". To remove it, uninstall \
                 Docker Desktop in Settings > Apps > Installed apps; that deletes its WSL \
                 distros docker-desktop and docker-desktop-data with every image, container \
                 and volume in them, including those you did not migrate.",
            ),
        }
    }
}

pub fn notes(plan: &Plan, client: &ClientConfig) -> Vec<Note> {
    let mut notes = credential_notes(client);
    let current = client.current_context.as_deref().unwrap_or("default");
    if current != "wisp" {
        notes.push(Note::SwitchContext {
            current: current.to_owned(),
        });
    }
    let (recreated, kept): (Vec<_>, Vec<_>) = plan
        .containers
        .iter()
        .partition(|c| matches!(c.action, ContainerAction::Recreate { .. }));
    let by_hand: Vec<String> = kept
        .iter()
        .filter(|c| {
            !matches!(
                c.action,
                ContainerAction::Skip {
                    reason: ContainerSkip::VolumeNotCopied {
                        reason: VolumeSkip::NotSelected | VolumeSkip::InUse { .. },
                        ..
                    },
                },
            )
        })
        .map(|c| c.container.name.clone())
        .collect();
    if !by_hand.is_empty() {
        notes.push(Note::RecreateContainers { names: by_hand });
    }
    if !recreated.is_empty() {
        notes.push(Note::StartContainers {
            names: recreated
                .iter()
                .filter_map(|c| match &c.action {
                    ContainerAction::Recreate { name, .. } => Some(name.clone()),
                    ContainerAction::Skip { .. } => None,
                })
                .collect(),
        });
    }
    notes.extend(plan.compose_projects.iter().map(|project| Note::ComposeUp {
        project: project.name.clone(),
        working_dir: project.working_dir.clone(),
        command: project.up_command(),
    }));
    if plan.source.is_docker_desktop() {
        notes.push(Note::UninstallDockerDesktop);
    }
    notes
}

/// After `desktop` became `wincred` in config.json, its notes give way to one that says so.
pub fn credentials_switched(
    notes: &mut Vec<Note>,
    registries: Vec<String>,
    backup: Option<PathBuf>,
) {
    let first = notes.iter().position(is_desktop_credentials);
    notes.retain(|note| !is_desktop_credentials(note));
    let switched = Note::CredentialsSwitched { registries, backup };
    match first {
        Some(index) => notes.insert(index, switched),
        None => notes.insert(0, switched),
    }
}

fn is_desktop_credentials(note: &Note) -> bool {
    matches!(
        note,
        Note::Credentials {
            helper: CredentialHelper::Desktop,
            ..
        },
    )
}

/// One note for `credsStore` and one per helper named in `credHelpers`, each with the
/// registries it serves.
fn credential_notes(client: &ClientConfig) -> Vec<Note> {
    let mut notes = Vec::new();
    let mut by_helper: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (registry, helper) in &client.cred_helpers {
        if !helper.is_empty() {
            by_helper
                .entry(helper.as_str())
                .or_default()
                .push(registry.clone());
        }
    }
    let unhelped: Vec<String> = client
        .registries
        .iter()
        .filter(|registry| !by_helper.values().flatten().any(|r| r == *registry))
        .cloned()
        .collect();
    match client
        .creds_store
        .as_deref()
        .filter(|store| !store.is_empty())
    {
        Some(store) => notes.push(Note::Credentials {
            helper: CredentialHelper::new(store),
            store: true,
            registries: unhelped,
        }),
        None if !unhelped.is_empty() => notes.push(Note::CredentialsInConfig {
            registries: unhelped,
        }),
        None => {}
    }
    notes.extend(
        by_helper
            .into_iter()
            .map(|(helper, registries)| Note::Credentials {
                helper: CredentialHelper::new(helper),
                store: false,
                registries,
            }),
    );
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::EngineInfo;

    fn plan(operating_system: &str) -> Plan {
        let info = EngineInfo {
            id: "x".to_owned(),
            name: String::new(),
            operating_system: operating_system.to_owned(),
            os_type: "linux".to_owned(),
            server_version: String::new(),
            api_version: "1.43".to_owned(),
            arch: "amd64".to_owned(),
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
            overwrite: false,
        }
    }

    #[test]
    fn the_desktop_helper_keeps_logins_and_docker_desktop_gets_uninstall_guidance() {
        let client = ClientConfig {
            creds_store: Some("desktop".to_owned()),
            registries: vec!["https://index.docker.io/v1/".to_owned()],
            current_context: Some("desktop-linux".to_owned()),
            ..ClientConfig::default()
        };
        let notes = notes(&plan("Docker Desktop"), &client);
        assert_eq!(notes.len(), 3, "{notes:#?}");
        let text = notes[0].to_string();
        assert!(
            text.contains("wincred")
                && text.contains("index.docker.io")
                && text.contains("credsStore"),
            "{text}",
        );
        assert!(notes[1].to_string().contains("wisp context use"));
        assert_eq!(notes[2], Note::UninstallDockerDesktop);
        let uninstall = notes[2].to_string();
        assert!(
            uninstall.contains("Installed apps") && uninstall.contains("did not migrate"),
            "{uninstall}",
        );
    }

    #[test]
    fn cred_helpers_are_not_said_to_live_in_wincred() {
        let client = ClientConfig {
            creds_store: Some("wincred".to_owned()),
            cred_helpers: BTreeMap::from([
                (
                    "123.dkr.ecr.eu-west-1.amazonaws.com".to_owned(),
                    "ecr-login".to_owned(),
                ),
                ("gcr.io".to_owned(), "gcloud".to_owned()),
                ("ghcr.io".to_owned(), "desktop".to_owned()),
            ]),
            registries: vec!["ghcr.io".to_owned(), "quay.io".to_owned()],
            current_context: Some("wisp".to_owned()),
        };
        let notes = notes(&plan("Ubuntu"), &client);
        let texts: Vec<String> = notes.iter().map(ToString::to_string).collect();
        assert_eq!(notes.len(), 4, "{texts:#?}");
        assert!(
            texts[0].contains("quay.io") && texts[0].contains("stay in Windows Credential Manager"),
        );
        assert!(!texts[0].contains("ghcr.io"), "{}", texts[0]);
        let desktop = texts.iter().find(|t| t.contains("ghcr.io")).unwrap();
        assert!(desktop.contains("credHelpers"), "{desktop}");
        for (registry, helper) in [("amazonaws.com", "ecr-login"), ("gcr.io", "gcloud")] {
            let text = texts.iter().find(|t| t.contains(registry)).unwrap();
            assert!(
                text.contains(&format!("docker-credential-{helper}.exe"))
                    && !text.contains("wincred"),
                "{text}",
            );
        }
    }

    #[test]
    fn no_helper_and_the_wisp_context_need_no_switch_note() {
        let client = ClientConfig {
            registries: vec!["ghcr.io".to_owned()],
            current_context: Some("wisp".to_owned()),
            ..ClientConfig::default()
        };
        assert_eq!(
            notes(&plan("Ubuntu"), &client),
            [Note::CredentialsInConfig {
                registries: vec!["ghcr.io".to_owned()],
            }],
        );
        assert!(
            notes(
                &plan("Ubuntu"),
                &ClientConfig {
                    current_context: Some("wisp".to_owned()),
                    ..ClientConfig::default()
                }
            )
            .is_empty(),
        );
    }

    #[test]
    fn a_switched_desktop_helper_replaces_its_notes() {
        let client = ClientConfig {
            creds_store: Some("desktop".to_owned()),
            cred_helpers: BTreeMap::from([("ghcr.io".to_owned(), "desktop".to_owned())]),
            registries: vec!["https://index.docker.io/v1/".to_owned()],
            current_context: Some("wisp".to_owned()),
        };
        let mut notes = notes(&plan("Ubuntu"), &client);
        assert_eq!(notes.len(), 2, "{notes:#?}");
        credentials_switched(
            &mut notes,
            vec!["ghcr.io".to_owned()],
            Some(PathBuf::from("config.json.wisp-backup-1")),
        );
        assert_eq!(notes.len(), 1, "{notes:#?}");
        let text = notes[0].to_string();
        assert!(
            text.contains("wincred")
                && text.contains("docker login")
                && text.contains("ghcr.io")
                && text.contains("config.json.wisp-backup-1"),
            "{text}",
        );
    }

    #[test]
    fn client_config_comes_from_config_json_keys() {
        let other = serde_json::json!({
            "auths": {"ghcr.io": {}, "registry.example": {}},
            "credHelpers": {"123.dkr.ecr.eu-west-1.amazonaws.com": "ecr-login"},
            "plugins": {},
        });
        let config = ClientConfig::from_parts(
            Some("desktop".to_owned()),
            Some("default".to_owned()),
            other.as_object().unwrap(),
        );
        assert_eq!(config.registries, ["ghcr.io", "registry.example"]);
        assert_eq!(
            config.cred_helpers["123.dkr.ecr.eu-west-1.amazonaws.com"],
            "ecr-login",
        );
        assert_eq!(config.creds_store.as_deref(), Some("desktop"));
        assert_eq!(config.current_context.as_deref(), Some("default"));
    }
}

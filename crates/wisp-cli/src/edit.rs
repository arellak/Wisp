use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::Command,
};

use anyhow::{Context, bail};
use wisp_core::{Config, config::write_atomic};

use crate::session::Session;

fn snapshot(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn editor(command: &str) -> anyhow::Result<Command> {
    let command = command.trim();
    if command.is_empty() {
        return Ok(Command::new("notepad.exe"));
    }
    if Path::new(command).is_file() {
        return Ok(Command::new(command));
    }
    let (program, flags) = if let Some(quoted) = command.strip_prefix('"') {
        quoted.split_once('"').context("unclosed quote in EDITOR")?
    } else {
        command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""))
    };
    let mut editor = Command::new(program);
    editor.args(flags.split_whitespace());
    Ok(editor)
}

fn reporting(text: &str) -> Option<bool> {
    text.parse::<toml::Table>()
        .ok()?
        .get("general")?
        .get("telemetry")?
        .as_bool()
}

fn prepare(
    path: &Path,
    edit: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<Option<(Config, String, bool)>> {
    let before = snapshot(path)?;
    let initial = match &before {
        Some(text) => text.clone(),
        None => Config::default().to_toml()?,
    };
    let scratch = path.with_file_name(format!(".config-edit-{}.toml", std::process::id()));
    let mut file = fs::File::create_new(&scratch)?;
    let result = (|| {
        file.write_all(initial.as_bytes())?;
        drop(file);
        edit(&scratch)?;
        let text = fs::read_to_string(&scratch)?;
        if text == initial {
            return Ok(None);
        }
        let loaded = Config::parse(&text, path)?;
        wisp_core::policy::current().check(&loaded.config)?;
        if !loaded.unknown_keys.is_empty() {
            bail!("unknown settings: {}", loaded.unknown_keys.join(", "));
        }
        let previous = reporting(&initial);
        let choice = reporting(&text);
        if previous == Some(false) && choice.is_none() {
            bail!("keep general.telemetry = false or explicitly set it to true");
        }
        if snapshot(path)? != before {
            bail!("config.toml changed during editing. Reopen it to avoid losing another change");
        }
        Ok(Some((
            loaded.config,
            text,
            choice.is_some() && choice != previous,
        )))
    })();
    match fs::remove_file(&scratch) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    result
}

pub async fn run(session: &Session) -> anyhow::Result<()> {
    let path = session.paths.config_file();
    fs::create_dir_all(&session.paths.config_dir)?;
    let mut command = editor(&std::env::var("EDITOR").unwrap_or_default())?;
    let Some((config, text, telemetry_changed)) = prepare(&path, |scratch| {
        let status = command
            .arg(scratch)
            .status()
            .context("cannot launch EDITOR")?;
        if !status.success() {
            bail!("editor failed ({status})");
        }
        Ok(())
    })?
    else {
        return Ok(());
    };
    if let Some(client) = session.connect().await? {
        if telemetry_changed {
            client.set_config_with_telemetry(config).await?;
        } else {
            client.set_config(config).await?;
        }
    } else {
        write_atomic(&path, text.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_handles_wait_flags_and_quoted_executables() {
        let command = editor(r#""C:\My Tools\edit.exe" --wait"#).unwrap();
        assert_eq!(command.get_program(), r"C:\My Tools\edit.exe");
        assert_eq!(command.get_args().next().unwrap(), "--wait");
        assert_eq!(editor("").unwrap().get_program(), "notepad.exe");
    }

    #[test]
    fn editing_cannot_silently_discard_an_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[general]\ntelemetry = false\n").unwrap();
        assert!(prepare(&path, |file| Ok(fs::write(file, "# reset")?)).is_err());
        let changed = prepare(&path, |file| {
            Ok(fs::write(file, "general.telemetry = true")?)
        })
        .unwrap()
        .unwrap();
        assert!(changed.2);
        assert!(changed.0.general.telemetry);
    }

    #[test]
    fn validate_before_replacing_and_never_lose_a_concurrent_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "# original").unwrap();
        for bad in ["[", "unknown = 3", "[engine]\nstart_timeout = \"1s\""] {
            assert!(prepare(&path, |file| Ok(fs::write(file, bad)?)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "# original");
        }
        let valid = "[engine]\nlazy_start = false\n";
        let result = prepare(&path, |file| Ok(fs::write(file, valid)?))
            .unwrap()
            .unwrap();
        assert!(!result.0.engine.lazy_start);
        assert!(
            prepare(&path, |file| {
                fs::write(&path, "# another change")?;
                Ok(fs::write(file, valid)?)
            })
            .is_err(),
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "# another change");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

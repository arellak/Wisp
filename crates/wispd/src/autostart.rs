//! The login entry (#59). At start wispd repairs an entry whose program moved; afterwards it
//! follows changes of `general.start_at_login` saved through wispd (GUI, CLI). It never creates
//! the entry on its own: only a change to `true` or `wisp autostart on` does.

use tokio::{sync::watch, task::JoinHandle};
use tracing::{info, warn};
use wisp_core::Config;
use wisp_platform::autostart::{Autostart, Repair, RunKey, RunValueName, UserRunKey};

fn allowed(args: &crate::Args, custom_home: bool, name: &RunValueName) -> bool {
    name.is_test() || crate::normal_instance(args, custom_home)
}

/// Isolated daemons may only manage an explicit `WispTest-*` registration.
pub fn for_current_exe(args: &crate::Args) -> Option<Autostart<UserRunKey>> {
    let name = match RunValueName::from_env() {
        Ok(name) => name,
        Err(e) => {
            warn!(error = %e, "not managing the login entry");
            return None;
        }
    };
    if !allowed(args, std::env::var_os("WISP_HOME").is_some(), &name) {
        return None;
    }
    match std::env::current_exe() {
        Ok(exe) => Some(Autostart::new(UserRunKey, name, exe)),
        Err(e) => {
            warn!(error = %e, "cannot locate wispd; not managing the login entry");
            None
        }
    }
}

pub fn repair<K: RunKey>(autostart: &Autostart<K>, wanted: bool) {
    match autostart.repair(wanted) {
        Ok(Repair::Unchanged) => {}
        Ok(Repair::Updated { previous }) => {
            info!(
                previous,
                command = autostart.command(),
                "updated the login entry",
            );
        }
        Ok(Repair::Removed { previous }) => {
            info!(
                previous,
                "removed the login entry, general.start_at_login is off",
            );
        }
        Err(e) => warn!(error = %e, "cannot check the login entry"),
    }
}

fn apply<K: RunKey>(autostart: &Autostart<K>, wanted: bool) {
    if wanted {
        match autostart.enable() {
            Ok(status) if status.disabled_by_user() => warn!(
                "registered wispd to start at login, but it is turned off under Settings > Apps > Startup",
            ),
            Ok(_) => info!(command = autostart.command(), "wispd starts at login"),
            Err(e) => warn!(error = %e, "cannot register wispd to start at login"),
        }
    } else {
        match autostart.disable() {
            Ok(true) => info!("wispd no longer starts at login"),
            Ok(false) => {}
            Err(e) => warn!(error = %e, "cannot remove the login entry"),
        }
    }
}

pub fn follow<K: RunKey + 'static>(
    autostart: Autostart<K>,
    mut config: watch::Receiver<Config>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut wanted = config.borrow_and_update().general.start_at_login;
        repair(&autostart, wanted);
        while config.changed().await.is_ok() {
            let now = config.borrow_and_update().general.start_at_login;
            if now != wanted {
                wanted = now;
                apply(&autostart, wanted);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use wisp_platform::autostart::MemoryRunKey;

    use super::*;

    fn exe() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("wispd.exe");
        std::fs::write(&exe, b"").unwrap();
        (dir, exe)
    }

    fn config(start_at_login: bool) -> Config {
        let mut config = Config::default();
        config.general.start_at_login = start_at_login;
        config
    }

    #[test]
    fn isolated_daemons_cannot_repair_the_regular_login_entry() {
        let (_dir, exe) = exe();
        let key = MemoryRunKey::default();
        let name = RunValueName::default();
        let test = RunValueName::new("WispTest-isolation").unwrap();
        let entry = Autostart::new(key.clone(), name.clone(), exe);
        entry.enable().unwrap();
        let plain = crate::Args::default();
        assert!(allowed(&plain, false, &name));
        let verify = |args: crate::Args, home| {
            if allowed(&args, home, &name) {
                repair(&entry, false);
            }
            assert_eq!(key.command_of("Wisp"), Some(entry.command()));
            assert!(allowed(&args, home, &test));
        };
        use clap::Parser;
        verify(crate::Args::parse_from(["wispd", "--background"]), true);
        for option in ["--endpoint", "--docker-pipe", "--distro", "--distro-bundle"] {
            verify(
                crate::Args::parse_from(["wispd", option, "wisp-test-login"]),
                false,
            );
        }
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn changes_of_start_at_login_register_and_remove_the_entry() {
        let (_dir, exe) = exe();
        let key = MemoryRunKey::default();
        let autostart = Autostart::new(key.clone(), RunValueName::default(), exe);
        let command = autostart.command();
        let config_tx = watch::Sender::new(config(true));
        let task = follow(autostart, config_tx.subscribe());
        settle().await;
        assert_eq!(
            key.command_of("Wisp"),
            None,
            "a start never creates the entry",
        );

        config_tx.send_modify(|c| c.general.notifications = false);
        settle().await;
        assert_eq!(
            key.command_of("Wisp"),
            None,
            "other settings do not register it",
        );

        config_tx.send_modify(|c| c.general.start_at_login = false);
        settle().await;
        config_tx.send_modify(|c| c.general.start_at_login = true);
        settle().await;
        assert_eq!(key.command_of("Wisp"), Some(command));

        config_tx.send_modify(|c| c.general.start_at_login = false);
        settle().await;
        assert_eq!(key.command_of("Wisp"), None);
        task.abort();
    }

    #[tokio::test]
    async fn a_moved_install_is_repaired_at_start() {
        let (_dir, exe) = exe();
        let key = MemoryRunKey::with_command("Wisp", r#""C:\moved away\wispd.exe" --background"#);
        let autostart = Autostart::new(key.clone(), RunValueName::default(), exe);
        let command = autostart.command();
        let config_tx = watch::Sender::new(config(true));
        let task = follow(autostart, config_tx.subscribe());
        settle().await;
        assert_eq!(key.command_of("Wisp"), Some(command));
        task.abort();
    }

    #[tokio::test]
    async fn an_entry_of_this_wispd_is_removed_at_start_when_turned_off() {
        let (_dir, exe) = exe();
        let key = MemoryRunKey::default();
        let autostart = Autostart::new(key.clone(), RunValueName::default(), exe);
        autostart.enable().unwrap();
        let config_tx = watch::Sender::new(config(false));
        let task = follow(autostart, config_tx.subscribe());
        settle().await;
        assert_eq!(key.command_of("Wisp"), None);
        task.abort();
    }
}

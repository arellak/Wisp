#![allow(clippy::unwrap_used)]

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WAIT: Duration = Duration::from_secs(20);

fn log_text(home: &Path) -> String {
    let dir = home.join("data").join("logs");
    std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("wispd."))
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .collect()
}

/// GH-101 TC-2: a release wispd has no console, so an invalid config.toml must show up in the
/// log file, at a login start as well as at a normal one. Only the log is checked, which the
/// debug build writes the same way.
#[test]
fn tc2_an_invalid_config_ends_up_in_the_log_file() {
    for extra in [&["--background"][..], &[]] {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "[general\nstart_at_login = true\n",
        )
        .unwrap();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let endpoint = format!("wisp-test-wispd-fatal-{}-{nanos}", std::process::id());
        let mut child = Command::new(env!("CARGO_BIN_EXE_wispd"))
            .arg("--endpoint")
            .arg(&endpoint)
            .args(extra)
            .env("WISP_HOME", home.path())
            .env("WISP_DISTRO", "wisp-test-wispd-fatal")
            .env("WISP_AUTOSTART_NAME", "WispTest-fatal")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WAIT;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("wispd did not exit with an invalid config");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(!status.success(), "{extra:?}");
        let log = log_text(home.path());
        assert!(
            log.contains("wispd stopped on an error"),
            "{extra:?}: {log}",
        );
        assert!(log.contains("is not valid TOML"), "{extra:?}: {log}");
        if extra.contains(&"--background") {
            assert!(
                log.contains("cannot load the settings for the login start"),
                "{log}",
            );
        }
    }
}

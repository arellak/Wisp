#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::time::{SystemTime, UNIX_EPOCH};

use wisp_platform::autostart::{
    Approval, Autostart, Repair, RunKey, RunValueName, Target, UserRunKey,
};

/// Removes the test value even when an assertion fails.
struct Cleanup(RunValueName);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = UserRunKey.remove(&self.0);
    }
}

/// Writes only a unique `WispTest-*` value under HKCU Run, for a placeholder file in a temp
/// directory that is gone again when the test ends, and removes it in every case.
#[test]
#[ignore = "writes a WispTest-* value under HKCU\\...\\Run; run with --ignored"]
fn registers_repairs_and_removes_a_test_value() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = RunValueName::new(&format!("WispTest-{}-{nanos}", std::process::id())).unwrap();
    let _cleanup = Cleanup(name.clone());
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Wisp test");
    std::fs::create_dir(&folder).unwrap();
    let exe = folder.join("wispd.exe");
    std::fs::write(&exe, b"").unwrap();
    let start = Autostart::new(UserRunKey, name.clone(), exe.clone());

    assert_eq!(start.status().unwrap().registered, None);

    let status = start.enable().unwrap();
    let registered = status.registered.clone().unwrap();
    assert_eq!(registered.target, Target::This);
    assert_eq!(registered.approval, Approval::Unset);
    assert!(status.starts_this());
    assert_eq!(
        UserRunKey.command(&name).unwrap(),
        Some(format!("\"{}\" --background", exe.display())),
    );

    std::fs::remove_file(&exe).unwrap();
    assert_eq!(
        start.status().unwrap().registered.unwrap().target,
        Target::Missing,
    );
    assert!(matches!(
        start.repair(false).unwrap(),
        Repair::Removed { .. },
    ));
    assert_eq!(UserRunKey.command(&name).unwrap(), None);
    assert!(!start.disable().unwrap());
}

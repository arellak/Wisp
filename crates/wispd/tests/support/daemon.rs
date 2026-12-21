//! Shared by the relay and idle tests. Give each daemon its own process tree
//! and new test registration so a failed assertion can release both.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};

use wisp_platform::wsl::KillOnCloseJob;

pub(super) fn use_private_network(offline: bool, lifecycle: bool) -> bool {
    selected_isolation(
        std::env::var("WISP_TEST_ISOLATED_NETWORK").as_deref() == Ok("1"),
        offline,
        lifecycle,
    )
}

fn selected_isolation(requested: bool, offline: bool, lifecycle: bool) -> bool {
    let isolated = offline || lifecycle;
    assert!(
        !requested || isolated,
        "isolated checks need WISP_TEST_OFFLINE_ROOTFS and WISP_TEST_OFFLINE_SHA256",
    );
    isolated
}

#[test]
#[should_panic(expected = "WISP_TEST_OFFLINE_ROOTFS")]
fn an_explicit_isolation_request_cannot_fall_back_to_the_shared_network() {
    selected_isolation(true, false, false);
}

#[test]
fn offline_and_lifecycle_cases_always_isolate() {
    for requested in [false, true] {
        assert!(selected_isolation(requested, true, false));
        assert!(selected_isolation(requested, false, true));
    }
    assert!(!selected_isolation(false, false, false));
}

async fn wait_for_exit(
    mut poll: impl FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
) -> std::io::Result<std::process::ExitStatus> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(status) = poll()? {
                return Ok(status);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "wispd did not exit"))?
}

#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_a_delayed_exit_and_bounds_a_hang() {
    let mut states = [None, None, Some(std::process::ExitStatus::default())].into_iter();
    assert!(
        wait_for_exit(|| Ok(states.next().unwrap()))
            .await
            .unwrap()
            .success(),
    );
    let error = wait_for_exit(|| Ok(None)).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

pub(super) struct TestDaemon {
    child: Child,
    job: Option<KillOnCloseJob>,
    pub(super) distro: String,
}

impl TestDaemon {
    pub(super) async fn start(mut daemon: Command, distro: String) -> Self {
        assert!(distro.starts_with("wisp-test-"));
        let name = wisp_platform::wsl::DistroName::new(&distro).unwrap();
        assert!(!wisp_platform::wsl::cli::is_registered(&name).await.unwrap());
        daemon.env("WISP_DISTRO", &distro);
        let (child, job) = KillOnCloseJob::spawn(daemon).unwrap();
        Self {
            child,
            job: Some(job),
            distro,
        }
    }

    pub(super) async fn shutdown(mut self, client: &wisp_ipc::Client) {
        // The reply acknowledges the request. The daemon still has to stop the
        // engine before it exits. Keep the kill-on-close guard until then.
        client.shutdown().await.unwrap();
        let status = wait_for_exit(|| self.child.try_wait()).await.unwrap();
        assert!(status.success(), "wispd exited with {status}");
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        drop(self.job.take());
        let _ = self.child.wait();
        let result = cleanup_distro(
            || {
                let listed = Command::new("wsl.exe")
                    .args(["--list", "--quiet"])
                    .env("WSL_UTF8", "1")
                    .output()?;
                if !listed.status.success() {
                    return Err(std::io::Error::other(format!(
                        "WSL listing failed ({})",
                        listed.status,
                    )));
                }
                let names = wisp_platform::wsl::decode_output(&listed.stdout);
                Ok(wisp_platform::wsl::parse_distro_list(&names).contains(&self.distro))
            },
            || {
                let status = Command::new("wsl.exe")
                    .args(["--unregister", &self.distro])
                    .stdout(Stdio::null())
                    .status()?;
                if !status.success() {
                    return Err(std::io::Error::other(format!(
                        "WSL unregister failed ({status})",
                    )));
                }
                Ok(())
            },
        );
        report_cleanup(&self.distro, result, std::thread::panicking());
    }
}

fn report_cleanup(distro: &str, result: std::io::Result<()>, unwinding: bool) {
    if let Err(error) = result {
        assert!(unwinding, "failed to clean up {distro} ({error})");
        eprintln!("warning: check for leftover distro {distro} ({error})");
    }
}

#[test]
#[should_panic(expected = "wisp-test-example")]
fn a_leftover_registration_fails_an_otherwise_successful_test() {
    report_cleanup(
        "wisp-test-example",
        Err(std::io::Error::other("still registered")),
        false,
    );
}

#[test]
fn cleanup_does_not_panic_twice() {
    report_cleanup(
        "wisp-test-example",
        Err(std::io::Error::other("still registered")),
        true,
    );
}

fn cleanup_distro(
    mut registered: impl FnMut() -> std::io::Result<bool>,
    unregister: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    if registered()? {
        unregister()?;
        if registered()? {
            return Err(std::io::Error::other("still registered after cleanup"));
        }
    }
    Ok(())
}

#[test]
fn cleanup_checks_registration_and_reports_failures() {
    let fail = || std::io::Error::other("simulated WSL error");
    cleanup_distro(|| Ok(false), || panic!("already gone")).unwrap();
    assert!(cleanup_distro(|| Err(fail()), || panic!("listing failed")).is_err());
    assert!(cleanup_distro(|| Ok(true), || Err(fail())).is_err());
    assert!(cleanup_distro(|| Ok(true), || Ok(())).is_err());
    let mut states = [true, false].into_iter();
    cleanup_distro(|| Ok(states.next().unwrap()), || Ok(())).unwrap();
    assert_eq!(states.len(), 0);
}

pub(super) fn cli_dist(cpu: &str, override_dir: Option<PathBuf>) -> PathBuf {
    override_dir.unwrap_or_else(|| {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist");
        match cpu {
            "aarch64" => base.join("arm64"),
            "x86_64" => base,
            _ => panic!("unsupported host architecture {cpu}"),
        }
    })
}

#[test]
fn standalone_cli_matches_the_native_bundle_and_respects_overrides() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist");
    assert_eq!(cli_dist("aarch64", None), base.join("arm64"));
    assert_eq!(cli_dist("x86_64", None), base);
    let custom = PathBuf::from("staging/arm64");
    assert_eq!(cli_dist("aarch64", Some(custom.clone())), custom);
}

pub(super) fn wait_with_input(
    command: Command,
    input: Option<&[u8]>,
    limit: Duration,
) -> std::io::Result<Output> {
    let (mut child, job) = KillOnCloseJob::spawn(command)?;
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        // A client can fill stdout before it has consumed all of stdin.
        let writer = input.map(|bytes| {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            scope.spawn(move || stdin.write_all(bytes))
        });
        scope.spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        let result = finished.recv_timeout(limit);
        // Close before joining the reader. A plugin can outlive docker.exe and
        // hold its output pipes open, even when the direct child has exited.
        drop(job);
        match result {
            Ok(output) => {
                if let Some(writer) = writer {
                    writer.join().unwrap()?;
                }
                output
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("a docker command did not finish within {limit:?}"),
            )),
            Err(_) => Err(std::io::Error::other("docker output reader stopped")),
        }
    })
}

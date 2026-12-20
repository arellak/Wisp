use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::{
    engine::{AgentSettings, Backend, CarrierConnector},
    wsl::{DistroName, WslBackend},
};

fn fast_config() -> WslBackendConfig {
    WslBackendConfig {
        distro: DistroName::new("wisp-test-fast-0123456789abcdef0123456789abcdef").unwrap(),
        install_dir: "test".into(),
        bundle: "test".into(),
        agent_program: "/usr/bin/unshare".into(),
        agent_args: vec!["-n".into(), "/tmp/a b; $(x)".into(), "serve".into()],
    }
}

#[test]
fn standard_start_reuses_the_release_probe_without_fast_arguments() {
    let mut config = fast_config();
    config.distro = DistroName::default();
    config.agent_program = crate::wsl::AGENT_PROGRAM.to_owned();
    config.agent_args = vec!["serve".into()];
    assert!(config.can_park());
    let args = gate_args(&config);
    assert_eq!(&args[3..], &[crate::wsl::AGENT_PROGRAM, "serve"]);
    config.agent_program = "/custom/agent".into();
    assert!(!config.can_park());
}

#[test]
fn launch_arguments_are_not_shell_source_and_restarts_keep_the_namespace() {
    let mut config = fast_config();
    let expected = ["-n", "/tmp/a b; $(x)", "serve", "--fast-network"];
    for setting in [None, Some("0"), Some("yes"), Some(" 1")] {
        assert_eq!(
            config.launch_args_with(|| setting.map(str::to_owned)),
            expected,
        );
    }
    let active = config.launch_args_with(|| Some("1".to_owned()));
    assert_eq!(active[..4], expected);
    assert_eq!(active[4], "--fast-egress");
    let args = gate_args(&config);
    assert_eq!(args[0], "-c");
    assert!(!args[1].contains("/tmp/a b"));
    assert_eq!(args[3], config.agent_program);
    assert_eq!(&args[4..], config.launch_args().as_slice());
    config.distro = DistroName::default();
    assert_eq!(
        config.launch_args_with(|| panic!("read egress on an ordinary distro")),
        config.agent_args,
    );
}

#[tokio::test]
async fn only_the_dedicated_profile_requires_a_verifiable_local_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = fast_config();
    config.bundle = dir.path().join("missing.tar.gz");
    let connector = CarrierConnector::new(AgentSettings::default());
    let fast = WslBackend::new(config.clone(), connector.clone());
    assert!(matches!(
        fast.bundled_release().await,
        Err(HostError::BundleMissing { .. }),
    ));
    config.distro = DistroName::default();
    let ordinary = WslBackend::new(config, connector);
    assert!(ordinary.bundled_release().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn release_is_checked_without_sending_agent_data() {
    let (host, mut peer) = tokio::io::duplex(2048);
    let (from_agent, to_agent) = tokio::io::split(host);
    let mut io = AgentIo {
        to_agent: Box::new(to_agent),
        from_agent: Box::new(from_agent),
    };
    let release = "WISP_DISTRO_VERSION=0.1.0\nBUILD_COMMIT=a&b\n";
    let frame = format!("WISP-RELEASE {}\n{release}\nWISP-WAIT\n", release.len());
    peer.write_all(frame.as_bytes()).await.unwrap();
    assert_eq!(
        read_release(&mut io).await.unwrap(),
        Release::parse(release),
    );
    let mut answer = [0; 2];
    assert!(
        tokio::time::timeout(Duration::from_millis(5), peer.read_exact(&mut answer))
            .await
            .is_err(),
    );
    resume(&mut io).await.unwrap();
    peer.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"1\n");
    peer.write_all(b"HELLO").await.unwrap();
    let mut hello = [0; 5];
    io.from_agent.read_exact(&mut hello).await.unwrap();
    assert_eq!(&hello, b"HELLO");
}

#[tokio::test]
async fn partial_or_oversized_carrier_preambles_fail_closed() {
    for frame in [
        "WISP-RELEASE 999999999\n",
        "WISP-RELEASE 1\nx",
        "WISP-RELEASE 0\n\nOTHER\n",
        "WISP-RELEASE garbage\n",
        "WISP-RELEASE 1\n\0\nWISP-WAIT\n",
        "WISP-RELEASE 0\n\nWISP-WAIT\npremature hello",
        "unexpected host output\nWISP-RELEASE 0\n\nWISP-WAIT\n",
    ] {
        let mut io = AgentIo {
            to_agent: Box::new(tokio::io::sink()),
            from_agent: Box::new(frame.as_bytes()),
        };
        assert!(read_release(&mut io).await.is_err(), "{frame:?}");
    }
}

#[tokio::test]
async fn missing_release_means_an_upgrade_is_needed() {
    let mut io = AgentIo {
        to_agent: Box::new(tokio::io::sink()),
        from_agent: Box::new(&b"WISP-RELEASE 0\n\nWISP-WAIT\n"[..]),
    };
    assert_eq!(read_release(&mut io).await.unwrap(), None);
}

#[tokio::test(start_paused = true)]
async fn a_silent_carrier_cannot_stall_preflight() {
    let (_peer, host) = tokio::io::duplex(16);
    let mut io = AgentIo {
        to_agent: Box::new(tokio::io::sink()),
        from_agent: Box::new(host),
    };
    assert!(matches!(
        bounded(PROBE_TIMEOUT, read_release(&mut io)).await,
        Err(WslError::Timeout {
            action: WslAction::Spawn,
            ..
        }),
    ));
}

use super::*;

#[test]
fn the_original_network_cannot_be_the_tap_target() {
    let identity = (4, 0xefff_ffff);
    assert!(check_namespaces(identity, identity).is_err());
    assert!(check_namespaces(identity, (5, identity.1)).is_err());
    check_namespaces(identity, (4, identity.1 + 1)).unwrap();
}

#[test]
fn the_helper_configures_only_its_inherited_private_namespace() {
    let args = arguments(23, 24);
    let has = |needle: &str| args.iter().any(|arg| arg == needle);
    assert!(has("--netns-type=path"));
    assert!(has("--configure"));
    assert!(has("--disable-host-loopback"));
    assert!(has("--enable-sandbox"));
    assert!(has("--enable-seccomp"));
    assert!(has("--ready-fd=24"));
    assert!(has("--exit-fd=0"));
    assert_eq!(&args[args.len() - 2..], ["/proc/self/fd/23", "wisp0"]);
    assert!(!args.iter().any(|arg| arg.contains("api-socket")));
}

#[tokio::test]
async fn readiness_requires_the_single_success_byte() {
    ready(&mut &b"1"[..]).await.unwrap();
    assert!(ready(&mut &b"0"[..]).await.is_err());
    assert!(ready(&mut &b""[..]).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn readiness_cannot_hold_engine_start_indefinitely() {
    let (mut reader, _writer) = tokio::io::duplex(1);
    let error = ready(&mut reader).await.unwrap_err();
    assert!(error.to_string().contains("timed out"));
}

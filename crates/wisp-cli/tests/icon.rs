//! GH-276: the executables carry the Wisp logo as their Windows icon.

#[cfg(all(windows, target_env = "msvc"))]
#[test]
fn wisp_exe_carries_the_logo_icon() {
    let exe = std::fs::read(env!("CARGO_BIN_EXE_wisp")).unwrap();
    let largest = wisp_icon::png(wisp_icon::LOGO, 256).unwrap();
    assert!(
        exe.windows(largest.len()).any(|window| window == largest),
        "wisp.exe has no icon rendered from website/wisp.svg",
    );
}

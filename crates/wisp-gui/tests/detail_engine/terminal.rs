use super::{
    BollardApi, ComponentHandle, Docker, Duration, Instant, Model, Recorded,
    RemoveContainerOptionsBuilder, TARBALL_ENV, common, engine, headless, offline, render,
    start_container, ui,
};
use std::time::SystemTime;
use wisp_gui::{services::docker::tty, state::terminal};
use wisp_platform::wsl::{DistroName, cli};

fn line(app: &ui::AppWindow, text: &str) {
    let state = app.global::<ui::TerminalState>();
    state.invoke_key(text.into(), false, false);
    let enter = char::from(slint::platform::Key::Return);
    state.invoke_key(enter.to_string().into(), false, false);
}

async fn wait_for(app: &ui::AppWindow, expected: &str, absent: &str) {
    let state = app.global::<ui::TerminalState>();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        state.invoke_tick();
        assert!(state.get_active(), "{}", state.get_status());
        let screen: String = state
            .get_runs()
            .iter()
            .map(|run| run.text.to_string())
            .collect();
        if screen.contains(expected) && (absent.is_empty() || !screen.contains(absent)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "waiting for {expected:?} without {absent:?} on {screen:?}",
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
#[ignore = "requires WSL 2, WISP_TEST_DISTRO_TARBALL, WISP_TEST_WISPD and a terminal image"]
async fn full_screen_exec_and_resize() {
    let rootfs = offline::rootfs();
    let temp = tempfile::tempdir().unwrap();
    let tarball = std::env::var_os(TARBALL_ENV).unwrap();
    let (image, tarball) = if rootfs.is_some() {
        let copy = temp.path().join("isolated.tar.gz");
        offline::isolate(std::path::Path::new(&tarball), &copy);
        ("wisp-test-tools".to_owned(), copy.into_os_string())
    } else {
        let image = std::env::var("WISP_TEST_TTY_IMAGE").unwrap();
        let (name, digest) = image.split_once("@sha256:").unwrap();
        assert!(
            !name.is_empty() && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        );
        (image, tarball)
    };
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pipe = format!("wisp-test-tty-{}-{nonce:x}", std::process::id());
    assert!(
        !cli::is_registered(&DistroName::new(&pipe).unwrap())
            .await
            .unwrap(),
    );
    let (_guard, client) = engine(&pipe, &pipe, &tarball).await;
    let docker = Docker::connect_with_named_pipe(
        &format!(r"\\.\pipe\{pipe}"),
        120,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap();
    let id = start_container(&docker, "tty", &image, "mkdir -p /tmp; sleep 300", rootfs).await;

    let window = headless(1180, 720);
    let recorded = Recorded::default();
    let (app, _context) = common::window(&recorded);
    app.set_page(ui::Page::Containers);
    app.set_container_tab(6);
    app.set_container_detail(ui::ContainerDetail {
        status: ui::DetailStatus::Ready,
        id: id.clone().into(),
        open: true,
        can_exec: true,
        ..Default::default()
    });
    let requests = terminal::bind(&app);
    let task = tokio::spawn(tty::run(
        Some(BollardApi::for_pipe(&pipe).unwrap()),
        requests,
    ));
    let state = app.global::<ui::TerminalState>();
    app.show().unwrap();
    render(&window);
    state.invoke_connect("sh".into(), 24, 80);
    // Split markers so even an echoing shell cannot satisfy the screen checks.
    line(
        &app,
        r#"stty -echo && export LC_ALL=C.UTF-8; while [ "$(stty size)" != "24 80" ]; do sleep 0.1; done; printf 'WISP-%s\n' READY"#,
    );
    wait_for(&app, "WISP-READY", "").await;
    let dimensions = || {
        state.get_runs().iter().fold((0, 0), |(rows, cols), run| {
            (rows.max(run.row + 1), cols.max(run.col + run.width))
        })
    };
    let before = dimensions();
    window.set_size(slint::PhysicalSize::new(1480, 940));
    render(&window);
    slint::platform::update_timers_and_animations();
    let (rows, cols) = dimensions();
    assert!(
        rows > before.0 && cols > before.1,
        "grid {before:?} -> {rows}x{cols}",
    );
    line(
        &app,
        &format!(
            r#"while [ "$(stty size)" != "{rows} {cols}" ]; do sleep 0.1; done; printf 'SIZE-%s\n' OK"#,
        ),
    );
    wait_for(&app, "SIZE-OK", "").await;
    let shell = render(&window);
    let check_frame = |name| {
        let frame = render(&window);
        common::check(&frame, name, common::snapshot_dir().as_deref());
        let changed = frame
            .pixels
            .iter()
            .zip(&shell.pixels)
            .filter(|(a, b)| a != b)
            .count();
        assert!(changed > 100, "{name} did not redraw the terminal");
    };

    line(
        &app,
        r"printf 'EDITOR-%s\n' 界 > /tmp/edit; vim -Nu NONE -n -i NONE /tmp/edit && printf 'VIM-%s\n' DONE",
    );
    wait_for(&app, "EDITOR-界", "SIZE-OK").await;
    check_frame("vim");
    line(&app, ":q!");
    wait_for(&app, "VIM-DONE", "EDITOR-界").await;
    line(
        &app,
        r"printf 'PAGER-%s\n' café > /tmp/page; less -+F /tmp/page && printf 'LESS-%s\n' DONE",
    );
    wait_for(&app, "PAGER-café", "VIM-DONE").await;
    check_frame("less");
    state.invoke_key("q".into(), false, false);
    wait_for(&app, "LESS-DONE", "PAGER-café").await;
    line(&app, r"htop && printf 'HTOP-%s\n' DONE");
    wait_for(&app, "Tasks:", "LESS-DONE").await;
    check_frame("htop");
    state.invoke_key("q".into(), false, false);
    wait_for(&app, "HTOP-DONE", "Tasks:").await;
    wait_for(&app, "SIZE-OK", "").await;
    state.invoke_disconnect();
    assert!(!state.get_active());
    app.hide().unwrap();
    task.abort();
    let _ = task.await;
    docker
        .remove_container(
            &id,
            Some(RemoveContainerOptionsBuilder::default().force(true).build()),
        )
        .await
        .unwrap();
    client.stop_engine().await.unwrap();
}

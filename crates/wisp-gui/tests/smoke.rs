#![allow(clippy::unwrap_used)]

use std::{collections::HashSet, path::Path, rc::Rc};

use slint::{
    ComponentHandle, Model, PhysicalSize, PlatformError, Rgb8Pixel,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use wisp_core::{Config, EngineState};
use wisp_gui::{
    app::build_window,
    services::Update,
    state::{
        Connection, StoreContext,
        resources::{
            Change, ComposeLabels, Container, ContainerState, FeedStatus, Image, Network,
            PortMapping, Protocol, Snapshot, Volume,
        },
        store,
    },
    ui::{AppWindow, EnginePhase, Page, ResourceKind, Theme, ThemePreference},
};

const WIDTH: u32 = 1180;
const HEIGHT: u32 = 720;
const GALLERY_HEIGHT: u32 = 2400;
const SNAPSHOT_DIR_ENV: &str = "WISP_GUI_SNAPSHOT_DIR";

const RESOURCE_PAGES: [Page; 5] = [
    Page::Containers,
    Page::Compose,
    Page::Images,
    Page::Volumes,
    Page::Networks,
];

const PAGES: [Page; 9] = [
    Page::Dashboard,
    Page::Containers,
    Page::Compose,
    Page::Images,
    Page::Volumes,
    Page::Networks,
    Page::Settings,
    Page::Troubleshoot,
    Page::Gallery,
];

struct Headless {
    window: Rc<MinimalSoftwareWindow>,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
}

struct Frame {
    width: u32,
    height: u32,
    pixels: Vec<Rgb8Pixel>,
}

impl Frame {
    fn at(&self, x: u32, y: u32) -> Rgb8Pixel {
        self.pixels[(y * self.width + x) as usize]
    }

    fn distinct_colors(&self) -> usize {
        self.pixels
            .iter()
            .map(|p| (p.r, p.g, p.b))
            .collect::<HashSet<_>>()
            .len()
    }

    fn luminance(pixel: Rgb8Pixel) -> u32 {
        u32::from(pixel.r) + u32::from(pixel.g) + u32::from(pixel.b)
    }

    fn write_bmp(&self, path: &Path) {
        let row = (self.width * 3).next_multiple_of(4);
        let size = 54 + row * self.height;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&[0; 24]);
        for y in (0..self.height).rev() {
            for x in 0..self.width {
                let p = self.at(x, y);
                out.extend_from_slice(&[p.b, p.g, p.r]);
            }
            out.resize(out.len() + (row - self.width * 3) as usize, 0);
        }
        std::fs::write(path, out).unwrap();
    }
}

fn render(window: &MinimalSoftwareWindow) -> Frame {
    slint::platform::update_timers_and_animations();
    window.request_redraw();
    let size = window.size();
    let mut pixels = vec![Rgb8Pixel::default(); (size.width * size.height) as usize];
    let drawn = window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, size.width as usize);
    });
    assert!(drawn, "the window did not render");
    Frame {
        width: size.width,
        height: size.height,
        pixels,
    }
}

fn check(frame: &Frame, what: &str, snapshots: Option<&Path>) {
    assert!(
        frame.distinct_colors() > 20,
        "{what} looks blank: {} colors",
        frame.distinct_colors(),
    );
    if let Some(dir) = snapshots {
        std::fs::create_dir_all(dir).unwrap();
        frame.write_bmp(&dir.join(format!("{what}.bmp")));
    }
}

fn context() -> StoreContext {
    StoreContext {
        endpoint: r"\\.\pipe\wisp-test-gui-smoke".to_owned(),
        config_file: "config.toml".into(),
        logs_dir: "logs".into(),
    }
}

fn sample_snapshot() -> Snapshot {
    let containers = (0..40)
        .map(|i| Container {
            id: format!("{i:064x}"),
            name: format!("shop-web-{i}"),
            image: "nginx:1.27".to_owned(),
            state: if i % 3 == 0 {
                ContainerState::Exited
            } else {
                ContainerState::Running
            },
            status: "Up 5 minutes".to_owned(),
            created: 0,
            ports: vec![PortMapping {
                public: Some(8000 + i),
                private: 80,
                protocol: Protocol::Tcp,
            }],
            compose: Some(ComposeLabels {
                project: format!("shop{}", i % 4),
                service: Some("web".to_owned()),
                config_files: Some(r"C:\shop\compose.yaml".to_owned()),
            }),
        })
        .collect();
    Snapshot {
        containers,
        images: vec![Image {
            id: format!("sha256:{:064x}", 7),
            tags: vec!["nginx:1.27".to_owned(), "nginx:latest".to_owned()],
            created: 0,
            size: 192_000_000,
        }],
        volumes: vec![Volume {
            name: "shop_data".to_owned(),
            driver: "local".to_owned(),
            project: Some("shop".to_owned()),
        }],
        networks: vec![Network {
            id: "n1".to_owned(),
            name: "bridge".to_owned(),
            driver: "bridge".to_owned(),
            scope: "local".to_owned(),
            project: None,
        }],
    }
}

fn start(app: &AppWindow, context: &StoreContext, engine: EngineState) {
    store::apply(
        app,
        context,
        Update::Connection(Connection::Online {
            daemon_version: "0.1.0".to_owned(),
            engine,
        }),
    );
}

#[test]
fn renders_every_page_in_light_and_dark() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless {
        window: window.clone(),
    }))
    .unwrap();

    let context = context();
    let app = build_window(&Config::default(), &context).unwrap();
    window.set_size(PhysicalSize::new(WIDTH, HEIGHT));
    app.show().unwrap();
    assert!(app.get_show_gallery(), "tests run as debug builds");
    assert_eq!(app.get_engine().phase, EnginePhase::Connecting);

    start(&app, &context, EngineState::Stopped);
    assert_eq!(app.get_engine().phase, EnginePhase::Stopped);
    assert!(app.get_engine().can_start);

    let snapshots = std::env::var_os(SNAPSHOT_DIR_ENV).map(std::path::PathBuf::from);
    let mut backgrounds = Vec::new();
    for (preference, name) in [
        (ThemePreference::Light, "light"),
        (ThemePreference::Dark, "dark"),
    ] {
        app.invoke_apply_theme(preference);
        assert_eq!(
            app.global::<Theme>().get_dark(),
            preference == ThemePreference::Dark,
        );
        for page in PAGES {
            app.set_page(page);
            let what = format!("{page:?}-{name}").to_lowercase();
            check(&render(&window), &what, snapshots.as_deref());
        }

        app.set_page(Page::Settings);
        app.set_settings_tab(1);
        check(
            &render(&window),
            &format!("about-{name}"),
            snapshots.as_deref(),
        );
        app.set_settings_tab(0);

        app.set_page(Page::Gallery);
        window.set_size(PhysicalSize::new(WIDTH, GALLERY_HEIGHT));
        check(
            &render(&window),
            &format!("gallery-full-{name}"),
            snapshots.as_deref(),
        );
        window.set_size(PhysicalSize::new(WIDTH, HEIGHT));

        app.set_page(Page::Dashboard);
        backgrounds.push(Frame::luminance(
            render(&window).at(WIDTH - 20, HEIGHT - 20),
        ));
    }
    assert!(
        backgrounds[0] > backgrounds[1],
        "the light theme must be brighter than the dark theme: {backgrounds:?}",
    );

    start(&app, &context, EngineState::Running);
    assert!(app.get_engine().can_stop);
    for page in RESOURCE_PAGES {
        app.set_page(page);
        check(
            &render(&window),
            &format!("{page:?}-loading").to_lowercase(),
            snapshots.as_deref(),
        );
    }

    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(sample_snapshot()))]),
    );
    assert_eq!(app.get_containers().row_count(), 40);
    assert_eq!(app.get_images().row_count(), 2);
    assert_eq!(app.get_compose_projects().row_count(), 4);
    for page in RESOURCE_PAGES {
        app.set_page(page);
        check(
            &render(&window),
            &format!("{page:?}-rows").to_lowercase(),
            snapshots.as_deref(),
        );
    }

    app.set_page(Page::Containers);
    app.invoke_resource_clicked(ResourceKind::Containers, 1, false, false);
    assert!(app.get_containers().row_data(1).unwrap().selected);
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::ContainerRemoved(format!("{:064x}", 0))]),
    );
    assert_eq!(app.get_containers().row_count(), 39);
    render(&window);

    app.hide().unwrap();
}

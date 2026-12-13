#![allow(dead_code, clippy::unwrap_used)]

use std::{cell::RefCell, collections::HashSet, path::Path, rc::Rc};

use slint::{
    PhysicalSize, PlatformError, Rgb8Pixel,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use wisp_core::{Config, EngineState};
use wisp_gui::{
    app::build_window,
    services::{Update, docker::Request},
    state::{Connection, StoreContext, bindings::Requests, store},
    ui::AppWindow,
};

pub const SNAPSHOT_DIR_ENV: &str = "WISP_GUI_SNAPSHOT_DIR";

pub struct Headless {
    pub window: Rc<MinimalSoftwareWindow>,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    /// Tests click faster than a person; no two clicks make a double click.
    fn click_interval(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<Rgb8Pixel>,
}

impl Frame {
    pub fn at(&self, x: u32, y: u32) -> Rgb8Pixel {
        self.pixels[(y * self.width + x) as usize]
    }

    pub fn distinct_colors(&self) -> usize {
        self.pixels
            .iter()
            .map(|p| (p.r, p.g, p.b))
            .collect::<HashSet<_>>()
            .len()
    }

    pub fn luminance(pixel: Rgb8Pixel) -> u32 {
        u32::from(pixel.r) + u32::from(pixel.g) + u32::from(pixel.b)
    }

    pub fn write_bmp(&self, path: &Path) {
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

pub fn render(window: &MinimalSoftwareWindow) -> Frame {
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

pub fn check(frame: &Frame, what: &str, snapshots: Option<&Path>) {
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

pub fn context() -> StoreContext {
    StoreContext {
        docker_pipe: "wisp-test-gui-smoke".to_owned(),
        endpoint: r"\\.\pipe\wisp-test-gui-smoke".to_owned(),
        config_file: "config.toml".into(),
        logs_dir: "logs".into(),
        downloads_dir: std::env::temp_dir().join("wisp-gui-test-downloads"),
        diag_dir: std::env::temp_dir().join("wisp-gui-test-diag"),
        install_dir: None,
    }
}

impl Frame {
    /// Mean luminance of a rectangle, to tell an overlay or a dialog from the page below.
    pub fn mean_luminance(&self, x: u32, y: u32, width: u32, height: u32) -> u32 {
        let mut sum = 0u64;
        for row in y..y + height {
            for col in x..x + width {
                sum += u64::from(Self::luminance(self.at(col, row)));
            }
        }
        u32::try_from(sum / u64::from(width * height)).unwrap()
    }
}

/// Installs the headless platform once per test binary.
pub fn headless(width: u32, height: u32) -> Rc<MinimalSoftwareWindow> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless {
        window: window.clone(),
    }))
    .unwrap();
    window.set_size(PhysicalSize::new(width, height));
    window
}

#[derive(Clone, Default)]
pub struct Recorded(pub Rc<RefCell<Vec<Request>>>);

impl Recorded {
    pub fn requests(&self) -> Requests {
        let sent = self.0.clone();
        Rc::new(move |request| sent.borrow_mut().push(request))
    }

    pub fn take(&self) -> Vec<Request> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

pub fn window(recorded: &Recorded) -> (AppWindow, StoreContext) {
    let context = context();
    let app = build_window(&Config::default(), &context, &recorded.requests()).unwrap();
    (app, context)
}

pub fn start(app: &AppWindow, context: &StoreContext, engine: EngineState) {
    store::apply(
        app,
        context,
        Update::Connection(Connection::Online {
            daemon_version: "0.1.0".to_owned(),
            engine,
        }),
    );
}

pub fn snapshot_dir() -> Option<std::path::PathBuf> {
    std::env::var_os(SNAPSHOT_DIR_ENV).map(std::path::PathBuf::from)
}

use std::path::Path;

use wisp_core::{Config, config::ConfigError, config::WindowGeometry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometryPolicy {
    pub min_width: u32,
    pub min_height: u32,
    pub max_offscreen: i32,
}

impl Default for GeometryPolicy {
    fn default() -> Self {
        Self {
            min_width: 900,
            min_height: 560,
            max_offscreen: 16_000,
        }
    }
}

pub fn restore_geometry(
    saved: Option<WindowGeometry>,
    policy: GeometryPolicy,
) -> Option<WindowGeometry> {
    let geometry = saved?;
    let plausible = geometry.width >= policy.min_width
        && geometry.height >= policy.min_height
        && geometry.width <= policy.max_offscreen.unsigned_abs()
        && geometry.height <= policy.max_offscreen.unsigned_abs()
        && geometry.x.abs() <= policy.max_offscreen
        && geometry.y.abs() <= policy.max_offscreen;
    plausible.then_some(geometry)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
    pub minimized: bool,
}

pub fn capture_geometry(snapshot: WindowSnapshot) -> Option<WindowGeometry> {
    if snapshot.maximized || snapshot.minimized || snapshot.width == 0 || snapshot.height == 0 {
        return None;
    }
    Some(WindowGeometry {
        x: snapshot.x,
        y: snapshot.y,
        width: snapshot.width,
        height: snapshot.height,
    })
}

pub fn apply_geometry(config: &mut Config, geometry: WindowGeometry) -> bool {
    if config.ui.window == Some(geometry) {
        return false;
    }
    config.ui.window = Some(geometry);
    true
}

pub fn save_geometry_to_file(path: &Path, geometry: WindowGeometry) -> Result<(), ConfigError> {
    let mut config = Config::load(path)?.config;
    if apply_geometry(&mut config, geometry) {
        config.save(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(x: i32, y: i32, width: u32, height: u32) -> WindowGeometry {
        WindowGeometry {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn restores_plausible_geometry() {
        let saved = geometry(100, 80, 1200, 800);
        assert_eq!(
            restore_geometry(Some(saved), GeometryPolicy::default()),
            Some(saved),
        );
        assert_eq!(restore_geometry(None, GeometryPolicy::default()), None);
    }

    #[test]
    fn rejects_tiny_or_far_away_windows() {
        let policy = GeometryPolicy::default();
        assert_eq!(
            restore_geometry(Some(geometry(0, 0, 200, 800)), policy),
            None,
        );
        assert_eq!(
            restore_geometry(Some(geometry(-32_000, -32_000, 1200, 800)), policy),
            None,
        );
    }

    #[test]
    fn maximized_or_minimized_windows_are_not_captured() {
        let normal = WindowSnapshot {
            x: 10,
            y: 20,
            width: 1000,
            height: 700,
            maximized: false,
            minimized: false,
        };
        assert_eq!(capture_geometry(normal), Some(geometry(10, 20, 1000, 700)));
        assert_eq!(
            capture_geometry(WindowSnapshot {
                maximized: true,
                ..normal
            }),
            None,
        );
        assert_eq!(
            capture_geometry(WindowSnapshot {
                minimized: true,
                ..normal
            }),
            None,
        );
    }

    #[test]
    fn apply_reports_changes_only() {
        let mut config = Config::default();
        let g = geometry(1, 2, 1000, 700);
        assert!(apply_geometry(&mut config, g));
        assert!(!apply_geometry(&mut config, g));
        assert_eq!(config.ui.window, Some(g));
    }

    #[test]
    fn saves_geometry_and_keeps_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.general.notifications = false;
        config.save(&path).unwrap();

        let g = geometry(5, 6, 1100, 750);
        save_geometry_to_file(&path, g).unwrap();
        let saved = Config::load(&path).unwrap().config;
        assert_eq!(saved.ui.window, Some(g));
        assert!(!saved.general.notifications);
    }
}

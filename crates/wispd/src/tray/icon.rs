//! Tray icons drawn in code at the size the notification area asks for, so they stay sharp at
//! every scale without shipping image files.

use wisp_platform::tray::IconImage;

use super::view::IconKind;

type Rgb = [f32; 3];

const GREEN: Rgb = [0.18, 0.63, 0.26];
const AMBER: Rgb = [0.86, 0.60, 0.13];
const GRAY: Rgb = [0.55, 0.58, 0.62];
const RED: Rgb = [0.85, 0.21, 0.20];
const WHITE: Rgb = [1.0, 1.0, 1.0];

const SAMPLES: u32 = 4;
const RADIUS: f32 = 0.44;
const STROKE: f32 = 0.13;
const DOT: f32 = 0.17;

#[derive(Debug, Clone, Copy)]
enum Shape {
    Disc(f32),
    Ring,
    /// From the upper right to the lower left, across the ring.
    Slash,
    /// A vertical bar and a dot below it.
    Exclamation,
}

impl Shape {
    /// `x` and `y` run from -0.5 to 0.5 around the center.
    fn covers(self, x: f32, y: f32) -> bool {
        let distance = x.hypot(y);
        match self {
            Self::Disc(radius) => distance <= radius,
            Self::Ring => (RADIUS - STROKE..=RADIUS).contains(&distance),
            Self::Slash => {
                let along = (x - y) / std::f32::consts::SQRT_2;
                let across = (x + y) / std::f32::consts::SQRT_2;
                across.abs() <= STROKE / 2.0 && along.abs() <= RADIUS
            }
            Self::Exclamation => {
                let bar = x.abs() <= 0.06 && (-0.26..=0.08).contains(&y);
                let dot = x.hypot(y - 0.2) <= 0.07;
                bar || dot
            }
        }
    }
}

fn layers(kind: IconKind) -> &'static [(Shape, Rgb)] {
    match kind {
        IconKind::Running => &[(Shape::Disc(RADIUS), GREEN)],
        IconKind::Starting => &[(Shape::Ring, AMBER), (Shape::Disc(DOT), AMBER)],
        IconKind::Stopping => &[(Shape::Ring, AMBER)],
        IconKind::Stopped => &[(Shape::Ring, GRAY)],
        IconKind::NotInstalled => &[(Shape::Ring, GRAY), (Shape::Slash, GRAY)],
        IconKind::Failed => &[(Shape::Disc(RADIUS), RED), (Shape::Exclamation, WHITE)],
    }
}

pub fn render(kind: IconKind, size: u32) -> IconImage {
    let layers = layers(kind);
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let step = 1.0 / (size * SAMPLES) as f32;
    for py in 0..size {
        for px in 0..size {
            let mut color = [0.0f32; 3];
            let mut covered = 0u32;
            for sy in 0..SAMPLES {
                for sx in 0..SAMPLES {
                    let x = (px * SAMPLES + sx) as f32 * step + step / 2.0 - 0.5;
                    let y = (py * SAMPLES + sy) as f32 * step + step / 2.0 - 0.5;
                    if let Some((_, rgb)) =
                        layers.iter().rev().find(|(shape, _)| shape.covers(x, y))
                    {
                        covered += 1;
                        for (sum, channel) in color.iter_mut().zip(rgb) {
                            *sum += channel;
                        }
                    }
                }
            }
            if covered == 0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let to_byte = |value: f32| (value * 255.0).round().clamp(0.0, 255.0) as u8;
            for channel in color {
                rgba.push(to_byte(channel / covered as f32));
            }
            rgba.push(to_byte(covered as f32 / (SAMPLES * SAMPLES) as f32));
        }
    }
    IconImage { size, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KINDS: [IconKind; 6] = [
        IconKind::NotInstalled,
        IconKind::Stopped,
        IconKind::Starting,
        IconKind::Running,
        IconKind::Stopping,
        IconKind::Failed,
    ];

    fn pixel(image: &IconImage, x: u32, y: u32) -> [u8; 4] {
        let at = ((y * image.size + x) * 4) as usize;
        image.rgba[at..at + 4].try_into().unwrap()
    }

    #[test]
    fn icons_have_the_requested_size_and_transparent_corners() {
        for kind in KINDS {
            for size in [16, 20, 24, 32] {
                let image = render(kind, size);
                assert_eq!(image.rgba.len(), (size * size * 4) as usize);
                assert_eq!(pixel(&image, 0, 0)[3], 0, "{kind:?} at {size}px");
            }
        }
    }

    #[test]
    fn every_state_looks_different() {
        let images: Vec<IconImage> = KINDS.iter().map(|kind| render(*kind, 16)).collect();
        for (i, image) in images.iter().enumerate() {
            for (j, other) in images.iter().enumerate().skip(i + 1) {
                assert_ne!(image, other, "{:?} and {:?}", KINDS[i], KINDS[j]);
            }
        }
    }

    #[test]
    fn running_is_a_solid_green_disc_and_stopped_a_hollow_ring() {
        let running = render(IconKind::Running, 32);
        let center = pixel(&running, 16, 16);
        assert_eq!(center[3], 255);
        assert!(center[1] > center[0] && center[1] > center[2], "{center:?}");

        let stopped = render(IconKind::Stopped, 32);
        assert_eq!(pixel(&stopped, 16, 16)[3], 0);
        assert_eq!(pixel(&stopped, 16, 3)[3], 255);
    }

    #[test]
    fn failed_shows_a_white_mark_on_red() {
        let failed = render(IconKind::Failed, 32);
        assert_eq!(pixel(&failed, 16, 12), [255, 255, 255, 255]);
        let edge = pixel(&failed, 6, 16);
        assert!(edge[0] > edge[1] && edge[0] > edge[2], "{edge:?}");
    }
}

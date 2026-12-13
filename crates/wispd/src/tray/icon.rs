//! The build script rasterizes the six SVGs. Only pixel data ships in wispd.
use super::view::IconKind;
use wisp_platform::tray::IconImage;

const SIDE: u32 = 64;
type Raster = [u8; (SIDE * SIDE * 4) as usize];

fn raster(kind: IconKind) -> &'static Raster {
    match kind {
        IconKind::Running => include_bytes!(concat!(env!("OUT_DIR"), "/running.rgba")),
        IconKind::Starting => include_bytes!(concat!(env!("OUT_DIR"), "/starting.rgba")),
        IconKind::Stopping => include_bytes!(concat!(env!("OUT_DIR"), "/stopping.rgba")),
        IconKind::Stopped => include_bytes!(concat!(env!("OUT_DIR"), "/stopped.rgba")),
        IconKind::NotInstalled => include_bytes!(concat!(env!("OUT_DIR"), "/not-installed.rgba")),
        IconKind::Failed => include_bytes!(concat!(env!("OUT_DIR"), "/failed.rgba")),
    }
}

pub fn render(kind: IconKind, size: u32) -> IconImage {
    let source = raster(kind);
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let range = |pixel: u32| {
        let start = pixel * SIDE / size;
        start..((pixel + 1) * SIDE / size).max(start + 1)
    };
    for y in 0..size {
        for x in 0..size {
            // Average premultiplied samples first, then return straight RGBA to the shell.
            let mut sum = [0u32; 4];
            let mut samples = 0;
            for sy in range(y) {
                for sx in range(x) {
                    let offset = ((sy * SIDE + sx) * 4) as usize;
                    for (channel, byte) in sum.iter_mut().zip(&source[offset..offset + 4]) {
                        *channel += u32::from(*byte);
                    }
                    samples += 1;
                }
            }
            let alpha = sum[3];
            for channel in &sum[..3] {
                rgba.push(((channel * 255 + alpha / 2) / alpha.max(1)) as u8);
            }
            rgba.push(((alpha + samples / 2) / samples) as u8);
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
            for size in [16, 20, 24, 27, 32, 48, 64, 80] {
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
    fn running_is_a_green_disc_with_the_logo_stroke_and_stopped_a_hollow_ring() {
        let running = render(IconKind::Running, 32);
        let disc = pixel(&running, 16, 26);
        assert_eq!(disc[3], 255);
        assert!(disc[1] > disc[0] && disc[1] > disc[2], "{disc:?}");
        assert_eq!(pixel(&running, 16, 15), [255, 255, 255, 255]);

        let stopped = render(IconKind::Stopped, 32);
        assert_eq!(pixel(&stopped, 10, 10)[3], 0);
        assert_eq!(pixel(&stopped, 16, 15)[3], 255);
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

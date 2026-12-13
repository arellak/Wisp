//! The Wisp logo for Windows (GH-276). `website/wisp.svg` is the only source: build scripts
//! render it into the executables' icon resource and the installer into its `.ico`.

use std::{env, fmt, fs, path::PathBuf};

use resvg::{tiny_skia::Pixmap, usvg};

pub const LOGO: &[u8] = include_bytes!("../../../website/wisp.svg");
pub const LOGO_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../website/wisp.svg");
/// The sizes Explorer, the taskbar, the Start menu and Settings pick from at 100 to 250 % scale.
pub const ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const LANG_EN_US: u16 = 0x0409;

#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn error(context: &str, e: impl fmt::Display) -> Error {
    Error(format!("{context}: {e}"))
}

/// Renders a square SVG at `size` pixels, premultiplied RGBA.
pub fn render(svg: &[u8], size: u32) -> Result<Pixmap, Error> {
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default())
        .map_err(|e| error("cannot parse the SVG", e))?;
    let mut pixels =
        Pixmap::new(size, size).ok_or_else(|| Error(format!("invalid icon size {size}")))?;
    let scale = resvg::tiny_skia::Transform::from_scale(
        size as f32 / tree.size().width(),
        size as f32 / tree.size().height(),
    );
    resvg::render(&tree, scale, &mut pixels.as_mut());
    Ok(pixels)
}

/// One icon image as PNG, as the ICO and the resource store it.
pub fn png(svg: &[u8], size: u32) -> Result<Vec<u8>, Error> {
    render(svg, size)?
        .encode_png()
        .map_err(|e| error("cannot encode the icon", e))
}

fn images(svg: &[u8]) -> Result<Vec<(u32, Vec<u8>)>, Error> {
    ICON_SIZES
        .iter()
        .map(|&size| Ok((size, png(svg, size)?)))
        .collect()
}

/// The common part of an ICO and a group icon entry: 0 stands for 256 pixels.
fn entry_head(out: &mut Vec<u8>, size: u32, bytes: usize) -> Result<(), Error> {
    let side = u8::try_from(size % 256).map_err(|e| error("icon size", e))?;
    out.extend([side, side, 0, 0]);
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    let bytes = u32::try_from(bytes).map_err(|e| error("icon image size", e))?;
    out.extend(bytes.to_le_bytes());
    Ok(())
}

fn dir_head(out: &mut Vec<u8>, count: usize) -> Result<(), Error> {
    out.extend(0u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    let count = u16::try_from(count).map_err(|e| error("icon count", e))?;
    out.extend(count.to_le_bytes());
    Ok(())
}

/// A `.ico` file with one PNG image per size in [`ICON_SIZES`].
pub fn ico(svg: &[u8]) -> Result<Vec<u8>, Error> {
    let images = images(svg)?;
    let mut out = Vec::new();
    dir_head(&mut out, images.len())?;
    let mut offset = 6 + 16 * images.len();
    for (size, data) in &images {
        entry_head(&mut out, *size, data.len())?;
        let at = u32::try_from(offset).map_err(|e| error("icon offset", e))?;
        out.extend(at.to_le_bytes());
        offset += data.len();
    }
    for (_, data) in &images {
        out.extend(data);
    }
    Ok(out)
}

fn resource_entry(
    out: &mut Vec<u8>,
    kind: u16,
    id: u16,
    flags: u16,
    data: &[u8],
) -> Result<(), Error> {
    let size = u32::try_from(data.len()).map_err(|e| error("resource size", e))?;
    out.extend(size.to_le_bytes());
    out.extend(32u32.to_le_bytes());
    out.extend([0xFF, 0xFF]);
    out.extend(kind.to_le_bytes());
    out.extend([0xFF, 0xFF]);
    out.extend(id.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend(LANG_EN_US.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
    Ok(())
}

/// A compiled resource file (`.res`) with the icon as group 1, which Windows shows for the
/// executable. The MSVC linker takes it as an input file.
pub fn resource(svg: &[u8]) -> Result<Vec<u8>, Error> {
    let images = images(svg)?;
    let mut out = Vec::new();
    out.extend(0u32.to_le_bytes());
    out.extend(32u32.to_le_bytes());
    out.extend([0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
    out.extend([0; 16]);
    let mut group = Vec::new();
    dir_head(&mut group, images.len())?;
    for (index, (size, data)) in images.iter().enumerate() {
        let id = u16::try_from(index + 1).map_err(|e| error("icon id", e))?;
        resource_entry(&mut out, RT_ICON, id, 0x1010, data)?;
        entry_head(&mut group, *size, data.len())?;
        group.extend(id.to_le_bytes());
    }
    resource_entry(&mut out, RT_GROUP_ICON, 1, 0x1030, &group)?;
    Ok(out)
}

/// For a build script: links the logo into the package's executables when building for
/// Windows with the MSVC toolchain, and does nothing for other targets.
pub fn embed_windows_icon() -> Result<(), Error> {
    println!("cargo:rerun-if-changed={LOGO_PATH}");
    let target = |name: &str| env::var(name).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
        return Ok(());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or_else(|| Error("missing OUT_DIR".into()))?);
    let path = out.join("wisp-icon.res");
    fs::write(&path, resource(LOGO)?).map_err(|e| error("cannot write the icon resource", e))?;
    println!("cargo:rustc-link-arg-bins={}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(data: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([data[at], data[at + 1]])
    }

    fn u32_at(data: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn the_logo_is_the_website_svg() {
        assert_eq!(fs::read(LOGO_PATH).unwrap(), LOGO);
        let shell = include_str!("../../wisp-gui/ui/shell.slint");
        assert!(shell.contains(r#"@image-url("../../../website/wisp.svg")"#));
    }

    #[test]
    fn the_logo_renders_opaque_in_the_middle_and_clear_in_the_corner() {
        let pixels = render(LOGO, 64).unwrap();
        assert_eq!(pixels.pixel(0, 0).unwrap().alpha(), 0);
        let middle = pixels.pixel(32, 50).unwrap();
        assert_eq!(middle.alpha(), 255);
        assert!(middle.blue() > middle.red());
    }

    #[test]
    fn the_ico_holds_every_size_as_png() {
        let ico = ico(LOGO).unwrap();
        assert_eq!(u16_at(&ico, 2), 1);
        assert_eq!(usize::from(u16_at(&ico, 4)), ICON_SIZES.len());
        for (index, size) in ICON_SIZES.iter().enumerate() {
            let entry = 6 + 16 * index;
            assert_eq!(u32::from(ico[entry]), size % 256);
            assert_eq!(u16_at(&ico, entry + 6), 32);
            let len = u32_at(&ico, entry + 8) as usize;
            let at = u32_at(&ico, entry + 12) as usize;
            let image = &ico[at..at + len];
            assert_eq!(&image[..8], b"\x89PNG\r\n\x1a\n");
            assert_eq!(u32::from_be_bytes(image[16..20].try_into().unwrap()), *size);
        }
    }

    #[test]
    fn the_resource_has_one_icon_per_size_and_a_group_pointing_at_them() {
        let res = resource(LOGO).unwrap();
        assert_eq!(&res[..8], &[0, 0, 0, 0, 32, 0, 0, 0]);
        let mut at = 32;
        let mut icons = Vec::new();
        let mut group = None;
        while at < res.len() {
            let size = u32_at(&res, at) as usize;
            assert_eq!(u32_at(&res, at + 4), 32);
            let (kind, id) = (u16_at(&res, at + 10), u16_at(&res, at + 14));
            assert_eq!(u16_at(&res, at + 22), LANG_EN_US);
            let data = &res[at + 32..at + 32 + size];
            match kind {
                RT_ICON => icons.push((id, data.len())),
                RT_GROUP_ICON => group = Some((id, data.to_vec())),
                other => panic!("unexpected resource type {other}"),
            }
            at = (at + 32 + size).next_multiple_of(4);
        }
        assert_eq!(at, res.len());
        let (id, group) = group.unwrap();
        assert_eq!(id, 1);
        assert_eq!(usize::from(u16_at(&group, 4)), ICON_SIZES.len());
        assert_eq!(icons.len(), ICON_SIZES.len());
        for (index, (icon, len)) in icons.iter().enumerate() {
            let entry = 6 + 14 * index;
            assert_eq!(u32::from(group[entry]), ICON_SIZES[index] % 256);
            assert_eq!(u32_at(&group, entry + 8) as usize, *len);
            assert_eq!(u16_at(&group, entry + 12), *icon);
        }
    }
}

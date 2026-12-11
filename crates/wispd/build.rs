use resvg::{tiny_skia, usvg};
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    for name in [
        "running",
        "starting",
        "stopping",
        "stopped",
        "not-installed",
        "failed",
    ] {
        let path = format!("icons/{name}.svg");
        println!("cargo:rerun-if-changed={path}");
        let tree = usvg::Tree::from_data(&fs::read(path)?, &usvg::Options::default())?;
        let mut pixels = tiny_skia::Pixmap::new(64, 64).ok_or("invalid tray icon dimensions")?;
        let scale = tiny_skia::Transform::from_scale(
            64.0 / tree.size().width(),
            64.0 / tree.size().height(),
        );
        resvg::render(&tree, scale, &mut pixels.as_mut());
        fs::write(out.join(format!("{name}.rgba")), pixels.data())?;
    }
    Ok(())
}

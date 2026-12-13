use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    wisp_icon::embed_windows_icon()?;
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
        let pixels = wisp_icon::render(&fs::read(path)?, 64)?;
        fs::write(out.join(format!("{name}.rgba")), pixels.data())?;
    }
    Ok(())
}

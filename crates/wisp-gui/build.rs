fn main() -> Result<(), Box<dyn std::error::Error>> {
    wisp_icon::embed_windows_icon()?;
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/main.slint", config)?;
    Ok(())
}

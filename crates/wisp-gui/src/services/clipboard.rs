/// Slint has no public clipboard API (#43); arboard is what its winit backend uses on Windows.
#[derive(Debug, thiserror::Error)]
#[error("cannot use the clipboard: {0}")]
pub struct ClipboardError(#[from] arboard::Error);

pub fn copy(text: String) -> Result<(), ClipboardError> {
    arboard::Clipboard::new()?.set_text(text)?;
    Ok(())
}

pub fn paste() -> Result<String, ClipboardError> {
    Ok(arboard::Clipboard::new()?.get_text()?)
}

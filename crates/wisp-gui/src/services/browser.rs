use std::process::{Command, Stdio};

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("refusing to open {0:?}: only http://localhost links are opened")]
    NotLocal(String),
    #[error("cannot start the browser: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Only local `http://localhost:<port>` links reach the shell, so a container label can never
/// make the GUI launch something else.
pub fn is_local_link(url: &str) -> bool {
    url.strip_prefix("http://localhost:")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|port| port.parse::<u16>().is_ok_and(|port| port > 0))
}

pub fn open(url: &str) -> Result<(), BrowserError> {
    if !is_local_link(url) {
        return Err(BrowserError::NotLocal(url.to_owned()));
    }
    spawn(url)
}

/// The repository named in NOTICE's attribution, a fixed address.
pub fn open_project() -> Result<(), BrowserError> {
    spawn(env!("CARGO_PKG_REPOSITORY"))
}

fn spawn(url: &str) -> Result<(), BrowserError> {
    let mut command = launcher(url);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(windows)]
fn launcher(url: &str) -> Command {
    let mut command = Command::new("rundll32.exe");
    command.args(["url.dll,FileProtocolHandler", url]);
    command
}

#[cfg(not(windows))]
fn launcher(url: &str) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(url);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_localhost_ports_are_links() {
        assert!(is_local_link("http://localhost:8080"));
        assert!(is_local_link("http://localhost:3000/"));
        assert!(!is_local_link("http://localhost:0"));
        assert!(!is_local_link("http://localhost:99999"));
        assert!(!is_local_link("https://example.com"));
        assert!(!is_local_link("file:///C:/Windows"));
        assert!(matches!(open("calc.exe"), Err(BrowserError::NotLocal(_))));
    }
}

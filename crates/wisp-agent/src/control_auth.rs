//! Authentication of the `--control vsock:<port>` channel (GH-23). The host proves it knows a
//! secret that reached the VM out of band, so another host process that wins the race to the
//! port cannot take over the engine.

use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::timeout,
};
use wisp_agent_proto::{PREAMBLE_LEN, Preamble, PreambleError, PreambleKind, TOKEN_LEN, Token};

pub const CONTROL_AUTH_TIMEOUT: Duration = Duration::from_secs(2);
const PROC_CMDLINE: &str = "/proc/cmdline";

/// Where `wisp-agent serve` finds the control secret: 64 hex digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretSource {
    /// `file:<path>`, for example a file in the initrd.
    File(PathBuf),
    /// `cmdline:<name>`: the `<name>=<secret>` parameter of the kernel command line.
    Cmdline(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected `file:<path>` or `cmdline:<name>`, got {0:?}")]
pub struct ParseSecretSourceError(String);

impl FromStr for SecretSource {
    type Err = ParseSecretSourceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once(':') {
            Some(("file", path)) if !path.is_empty() => Ok(Self::File(PathBuf::from(path))),
            Some(("cmdline", name))
                if !name.is_empty() && !name.contains(|c: char| c.is_whitespace() || c == '=') =>
            {
                Ok(Self::Cmdline(name.to_owned()))
            }
            _ => Err(ParseSecretSourceError(s.to_owned())),
        }
    }
}

impl fmt::Display for SecretSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(path) => write!(f, "file:{}", path.display()),
            Self::Cmdline(name) => write!(f, "cmdline:{name}"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("cannot read the control secret from {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the kernel command line has no {0}= parameter")]
    MissingParam(String),
    #[error("the control secret from {0} is not {len} hex digits", len = TOKEN_LEN * 2)]
    Malformed(SecretSource),
}

impl SecretSource {
    pub fn load(&self) -> Result<Token, SecretError> {
        self.load_from(Path::new(PROC_CMDLINE))
    }

    fn load_from(&self, proc_cmdline: &Path) -> Result<Token, SecretError> {
        let value = match self {
            Self::File(path) => read(path)?.trim().to_owned(),
            Self::Cmdline(name) => cmdline_param(&read(proc_cmdline)?, name)
                .ok_or_else(|| SecretError::MissingParam(name.clone()))?
                .to_owned(),
        };
        value
            .parse()
            .map_err(|_| SecretError::Malformed(self.clone()))
    }
}

fn read(path: &Path) -> Result<String, SecretError> {
    fs::read_to_string(path).map_err(|source| SecretError::Read {
        path: path.to_owned(),
        source,
    })
}

/// The kernel lets the last occurrence of a parameter win; so does this.
fn cmdline_param<'a>(cmdline: &'a str, name: &str) -> Option<&'a str> {
    cmdline
        .split_ascii_whitespace()
        .filter_map(|arg| arg.split_once('='))
        .filter(|(key, _)| *key == name)
        .map(|(_, value)| value)
        .next_back()
}

#[derive(Debug, thiserror::Error)]
pub enum ControlAuthError {
    #[error("no control preamble within {0:?}")]
    Timeout(Duration),
    #[error("cannot read the control preamble: {0}")]
    Io(#[source] io::Error),
    #[error(transparent)]
    Preamble(#[from] PreambleError),
    #[error("expected a control preamble, got {0:?}")]
    WrongKind(PreambleKind),
    #[error("wrong control secret")]
    WrongSecret,
}

/// Reads the 37-byte control preamble within `limit` and checks the secret in constant time.
pub async fn authenticate<S>(
    stream: &mut S,
    secret: &Token,
    limit: Duration,
) -> Result<(), ControlAuthError>
where
    S: AsyncRead + Unpin,
{
    let mut bytes = [0; PREAMBLE_LEN];
    timeout(limit, stream.read_exact(&mut bytes))
        .await
        .map_err(|_| ControlAuthError::Timeout(limit))?
        .map_err(ControlAuthError::Io)?;
    let preamble = Preamble::decode(&bytes)?;
    if preamble.kind != PreambleKind::Control {
        return Err(ControlAuthError::WrongKind(preamble.kind));
    }
    if !secret.ct_eq(&preamble.token) {
        return Err(ControlAuthError::WrongSecret);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    const SECRET: Token = Token::from_bytes([0x5a; TOKEN_LEN]);

    #[tokio::test]
    async fn accepts_the_right_secret() {
        let bytes = Preamble::new(PreambleKind::Control, &SECRET).encode();
        let mut stream = &bytes[..];
        authenticate(&mut stream, &SECRET, CONTROL_AUTH_TIMEOUT)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rejects_a_wrong_secret() {
        let other = Token::from_bytes([0x5b; TOKEN_LEN]);
        let bytes = Preamble::new(PreambleKind::Control, &other).encode();
        let result = authenticate(&mut &bytes[..], &SECRET, CONTROL_AUTH_TIMEOUT).await;
        assert!(matches!(result, Err(ControlAuthError::WrongSecret)));
    }

    #[tokio::test]
    async fn rejects_a_data_preamble_with_the_secret() {
        let bytes = Preamble::new(PreambleKind::Data, &SECRET).encode();
        let result = authenticate(&mut &bytes[..], &SECRET, CONTROL_AUTH_TIMEOUT).await;
        assert!(matches!(
            result,
            Err(ControlAuthError::WrongKind(PreambleKind::Data)),
        ));
    }

    #[tokio::test]
    async fn rejects_a_connection_without_a_preamble() {
        let result = authenticate(&mut &b"WISPMUX\x01"[..], &SECRET, CONTROL_AUTH_TIMEOUT).await;
        assert!(matches!(result, Err(ControlAuthError::Io(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn times_out_a_silent_peer() {
        let (mut host, mut guest) = tokio::io::duplex(64);
        host.write_all(b"WSPD").await.unwrap();
        let result = authenticate(&mut guest, &SECRET, CONTROL_AUTH_TIMEOUT).await;
        assert!(matches!(result, Err(ControlAuthError::Timeout(_))));
    }

    #[test]
    fn parses_secret_sources() {
        assert_eq!(
            "file:/run/wisp/control-secret".parse(),
            Ok(SecretSource::File(PathBuf::from(
                "/run/wisp/control-secret"
            ))),
        );
        assert_eq!(
            "cmdline:wisp.control_secret".parse(),
            Ok(SecretSource::Cmdline("wisp.control_secret".to_owned())),
        );
        for bad in ["", "file:", "cmdline:", "cmdline:a=b", "env:X", "/path"] {
            assert!(bad.parse::<SecretSource>().is_err(), "{bad:?}");
        }
        assert_eq!(
            SecretSource::Cmdline("wisp.s".to_owned()).to_string(),
            "cmdline:wisp.s",
        );
    }

    #[test]
    fn loads_the_secret_from_a_file_and_the_cmdline() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret");
        fs::write(&file, format!("{}\n", SECRET.to_hex())).unwrap();
        assert_eq!(SecretSource::File(file.clone()).load().unwrap(), SECRET);

        let cmdline = dir.path().join("cmdline");
        fs::write(
            &cmdline,
            format!(
                "console=hvc0 wisp.control_secret=00 wisp.control_secret={} quiet\n",
                SECRET.to_hex(),
            ),
        )
        .unwrap();
        let source = SecretSource::Cmdline("wisp.control_secret".to_owned());
        assert_eq!(source.load_from(&cmdline).unwrap(), SECRET);
        assert!(matches!(
            SecretSource::Cmdline("other".to_owned()).load_from(&cmdline),
            Err(SecretError::MissingParam(_)),
        ));

        fs::write(&file, "not hex").unwrap();
        assert!(matches!(
            SecretSource::File(file).load(),
            Err(SecretError::Malformed(_)),
        ));
    }
}

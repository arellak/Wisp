//! The release signing key. The public half is committed as `release/update-key.pub` and
//! compiled into every build; the secret half stays with the release owner, outside the
//! repository.

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};

use crate::{
    UpdateError, hex,
    signature::{self, ManifestSignature},
};

/// `release/update-key.pub` as it was when this build was compiled.
pub const EMBEDDED: &str = include_str!("../../../release/update-key.pub");

const PUBLIC_PREFIX: &str = "ed25519:";
const SECRET_PREFIX: &str = "ed25519-secret:";
const PLACEHOLDER: &str = "placeholder";

/// What a public key file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicKeyFile {
    /// The committed stand-in: no build with it can verify an update.
    Placeholder,
    Key(UpdateKey),
}

impl PublicKeyFile {
    pub fn parse(text: &str) -> Result<Self, UpdateError> {
        let line = content_line(text)?;
        if line == PLACEHOLDER {
            return Ok(Self::Placeholder);
        }
        UpdateKey::parse_line(line).map(Self::Key)
    }

    pub fn embedded() -> Result<Self, UpdateError> {
        Self::parse(EMBEDDED)
    }

    pub fn key(self) -> Result<UpdateKey, UpdateError> {
        match self {
            Self::Placeholder => Err(UpdateError::NoKey),
            Self::Key(key) => Ok(key),
        }
    }
}

/// The public key that release manifests must be signed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateKey(VerifyingKey);

impl UpdateKey {
    /// The key compiled into this build; [`UpdateError::NoKey`] for the placeholder.
    pub fn embedded() -> Result<Self, UpdateError> {
        PublicKeyFile::embedded()?.key()
    }

    fn parse_line(line: &str) -> Result<Self, UpdateError> {
        let bytes = line
            .strip_prefix(PUBLIC_PREFIX)
            .and_then(hex::decode::<32>)
            .ok_or_else(|| {
                UpdateError::InvalidKey(format!(
                    "expected `{PUBLIC_PREFIX}` and 64 lowercase hex digits",
                ))
            })?;
        VerifyingKey::from_bytes(&bytes)
            .map(Self)
            .map_err(|e| UpdateError::InvalidKey(e.to_string()))
    }

    pub fn to_file(&self) -> String {
        format!(
            "# Wisp release signing key, public half (ed25519). Manifests signed with its secret\n\
             # half are trusted by every build compiled with this file. See docs/install.md.\n\
             {PUBLIC_PREFIX}{}\n",
            hex::encode(self.0.as_bytes()),
        )
    }

    /// Checks `signature` over the exact manifest bytes.
    pub fn verify(
        &self,
        manifest: &[u8],
        signature: &ManifestSignature,
    ) -> Result<(), UpdateError> {
        self.0
            .verify_strict(&signature::signed_message(manifest), signature.inner())
            .map_err(|_| UpdateError::BadSignature)
    }
}

/// The secret half. Its file lives outside the repository.
pub struct SecretKey(SigningKey);

impl SecretKey {
    pub fn generate() -> Result<Self, UpdateError> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed)
            .map_err(|e| UpdateError::InvalidKey(format!("no random numbers: {e}")))?;
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    pub fn parse(text: &str) -> Result<Self, UpdateError> {
        let seed = content_line(text)?
            .strip_prefix(SECRET_PREFIX)
            .and_then(hex::decode::<32>)
            .ok_or_else(|| {
                UpdateError::InvalidKey(format!(
                    "expected `{SECRET_PREFIX}` and 64 lowercase hex digits",
                ))
            })?;
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    pub fn to_file(&self) -> String {
        format!(
            "# Wisp release signing key, SECRET half (ed25519). Anyone with this file can publish\n\
             # updates that every Wisp install accepts. Never commit it. See docs/install.md.\n\
             {SECRET_PREFIX}{}\n",
            hex::encode(&self.0.to_bytes()),
        )
    }

    pub fn public(&self) -> UpdateKey {
        UpdateKey(self.0.verifying_key())
    }

    pub fn sign(&self, manifest: &[u8]) -> ManifestSignature {
        ManifestSignature::new(self.0.sign(&signature::signed_message(manifest)))
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SecretKey").field(&self.public()).finish()
    }
}

fn content_line(text: &str) -> Result<&str, UpdateError> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    match (lines.next(), lines.next()) {
        (Some(line), None) => Ok(line),
        (None, _) => Err(UpdateError::InvalidKey("the file has no key".to_owned())),
        (Some(_), Some(_)) => Err(UpdateError::InvalidKey(
            "the file has more than one key line".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_committed_key_is_a_placeholder_or_a_valid_key() {
        let embedded = PublicKeyFile::embedded().unwrap();
        if embedded == PublicKeyFile::Placeholder {
            assert!(matches!(UpdateKey::embedded(), Err(UpdateError::NoKey)));
        }
    }

    #[test]
    fn key_files_round_trip() {
        let secret = SecretKey::generate().unwrap();
        let public = secret.public();
        assert_eq!(
            PublicKeyFile::parse(&public.to_file()).unwrap(),
            PublicKeyFile::Key(public),
        );
        let again = SecretKey::parse(&secret.to_file()).unwrap();
        assert_eq!(again.public(), public);
        assert!(!format!("{secret:?}").contains(&hex::encode(&secret.0.to_bytes())));
    }

    #[test]
    fn two_generated_keys_differ() {
        assert_ne!(
            SecretKey::generate().unwrap().public(),
            SecretKey::generate().unwrap().public(),
        );
    }

    #[test]
    fn malformed_key_files_are_rejected() {
        for text in [
            "",
            "# only a comment\n",
            "ed25519:abcd\n",
            "ed25519:00\ned25519:11\n",
            &format!("rsa:{}\n", "00".repeat(32)),
        ] {
            assert!(PublicKeyFile::parse(text).is_err(), "{text:?}");
        }
        let public = SecretKey::generate().unwrap().public().to_file();
        assert!(SecretKey::parse(&public).is_err());
        assert_eq!(
            PublicKeyFile::parse("# x\nplaceholder\n").unwrap(),
            PublicKeyFile::Placeholder,
        );
    }
}

//! `latest.json.sig`: an ed25519 signature over a fixed context string followed by the exact
//! bytes of `latest.json`. The context keeps a signature from meaning anything elsewhere.

use ed25519_dalek::Signature;

use crate::{UpdateError, hex};

const CONTEXT: &[u8] = b"wisp-update-manifest-v1\n";
const PREFIX: &str = "ed25519:";
/// More than a signature file ever needs; a larger download is refused.
pub const MAX_SIGNATURE_BYTES: u64 = 1024;

pub(crate) fn signed_message(manifest: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(CONTEXT.len() + manifest.len());
    message.extend_from_slice(CONTEXT);
    message.extend_from_slice(manifest);
    message
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSignature(Signature);

impl ManifestSignature {
    pub(crate) fn new(signature: Signature) -> Self {
        Self(signature)
    }

    pub(crate) fn inner(&self) -> &Signature {
        &self.0
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, UpdateError> {
        let bytes = std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .and_then(|text| text.strip_prefix(PREFIX))
            .and_then(hex::decode::<64>)
            .ok_or(UpdateError::BadSignature)?;
        Ok(Self(Signature::from_bytes(&bytes)))
    }

    pub fn to_file(&self) -> String {
        format!("{PREFIX}{}\n", hex::encode(&self.0.to_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecretKey;

    const MANIFEST: &[u8] = br#"{"schema":1,"version":"0.2.0"}"#;

    #[test]
    fn a_signed_manifest_verifies() {
        let key = SecretKey::generate().unwrap();
        let file = key.sign(MANIFEST).to_file();
        let signature = ManifestSignature::parse(file.as_bytes()).unwrap();
        key.public().verify(MANIFEST, &signature).unwrap();
    }

    #[test]
    fn a_changed_byte_breaks_the_signature() {
        let key = SecretKey::generate().unwrap();
        let signature = key.sign(MANIFEST);
        let mut tampered = MANIFEST.to_vec();
        tampered[22] = b'3';
        assert!(matches!(
            key.public().verify(&tampered, &signature),
            Err(UpdateError::BadSignature),
        ));
        let mut padded = MANIFEST.to_vec();
        padded.push(b'\n');
        assert!(key.public().verify(&padded, &signature).is_err());
    }

    #[test]
    fn another_key_is_not_trusted() {
        let signature = SecretKey::generate().unwrap().sign(MANIFEST);
        let other = SecretKey::generate().unwrap().public();
        assert!(matches!(
            other.verify(MANIFEST, &signature),
            Err(UpdateError::BadSignature),
        ));
    }

    #[test]
    fn a_signature_without_the_context_does_not_verify() {
        use ed25519_dalek::{Signer, SigningKey};
        let signing = SigningKey::from_bytes(&[7; 32]);
        let bare = ManifestSignature(signing.sign(MANIFEST));
        let key = SecretKey::parse(&format!("ed25519-secret:{}", "07".repeat(32))).unwrap();
        assert!(key.public().verify(MANIFEST, &bare).is_err());
        assert!(key.public().verify(MANIFEST, &key.sign(MANIFEST)).is_ok());
    }

    #[test]
    fn malformed_signature_files_are_rejected() {
        for text in [
            &b""[..],
            b"ed25519:",
            b"ed25519:abcd",
            b"\xff\xfe",
            "rsa:00".as_bytes(),
        ] {
            assert!(ManifestSignature::parse(text).is_err());
        }
    }
}

//! HMAC-SHA256 (RFC 2104) over `sha2`, for the probe proof.

use sha2::{Digest, Sha256};

const BLOCK_LEN: usize = 64;
pub(crate) const MAC_LEN: usize = 32;

pub(crate) fn hmac_sha256(key: &[u8], message: &[&[u8]]) -> [u8; MAC_LEN] {
    let mut block = [0u8; BLOCK_LEN];
    if key.len() > BLOCK_LEN {
        block[..MAC_LEN].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    for part in message {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::to_hex;

    #[test]
    fn rfc_4231_vectors() {
        let cases: [(&[u8], &[u8], &str); 3] = [
            (
                &[0x0b; 20],
                b"Hi There",
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe",
                b"what do ya want for nothing?",
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ];
        for (key, message, expected) in cases {
            assert_eq!(to_hex(&hmac_sha256(key, &[message])), expected);
        }
        let (head, tail) = b"Hi There".split_at(3);
        assert_eq!(
            hmac_sha256(&[0x0b; 20], &[head, tail]),
            hmac_sha256(&[0x0b; 20], &[b"Hi There"]),
        );
    }
}

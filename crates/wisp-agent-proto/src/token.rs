use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const TOKEN_LEN: usize = 32;

/// Per-start secret chosen by wispd. On the wire it is 64 lowercase hex digits; `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct Token([u8; TOKEN_LEN]);

impl Token {
    pub const fn from_bytes(bytes: [u8; TOKEN_LEN]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; TOKEN_LEN] {
        &self.0
    }

    /// Compares in constant time, so a peer cannot learn the token byte by byte.
    pub fn ct_eq(&self, other: &[u8; TOKEN_LEN]) -> bool {
        self.0
            .iter()
            .zip(other)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }

    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(TOKEN_LEN * 2);
        for byte in self.0 {
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        out
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a token is {} hex digits", TOKEN_LEN * 2)]
pub struct ParseTokenError;

impl FromStr for Token {
    type Err = ParseTokenError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s.as_bytes();
        if digits.len() != TOKEN_LEN * 2 {
            return Err(ParseTokenError);
        }
        let mut bytes = [0; TOKEN_LEN];
        for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
            *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
        }
        Ok(Self(bytes))
    }
}

fn nibble(digit: u8) -> Result<u8, ParseTokenError> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        b'A'..=b'F' => Ok(digit - b'A' + 10),
        _ => Err(ParseTokenError),
    }
}

impl Serialize for Token {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Token {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Token {
        let mut bytes = [0; TOKEN_LEN];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37);
        }
        Token::from_bytes(bytes)
    }

    #[test]
    fn hex_round_trip() {
        let token = sample();
        let json = serde_json::to_string(&token).unwrap();
        assert_eq!(json.len(), TOKEN_LEN * 2 + 2);
        assert_eq!(serde_json::from_str::<Token>(&json).unwrap(), token);
        assert_eq!(
            token.to_hex().to_uppercase().parse::<Token>().unwrap(),
            token,
        );
    }

    #[test]
    fn rejects_bad_hex() {
        assert!("abc".parse::<Token>().is_err());
        assert!("g".repeat(TOKEN_LEN * 2).parse::<Token>().is_err());
    }

    #[test]
    fn constant_time_compare() {
        let token = sample();
        assert!(token.ct_eq(token.as_bytes()));
        let mut other = *token.as_bytes();
        other[TOKEN_LEN - 1] ^= 1;
        assert!(!token.ct_eq(&other));
    }

    #[test]
    fn debug_hides_the_secret() {
        assert_eq!(format!("{:?}", sample()), "Token(..)");
    }
}

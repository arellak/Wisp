use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(pub u64);

const KIB: u64 = 1024;
const MIB: u64 = KIB * 1024;
const GIB: u64 = MIB * 1024;
const TIB: u64 = GIB * 1024;

impl ByteSize {
    pub const fn mib(n: u64) -> Self {
        Self(n * MIB)
    }

    pub const fn gib(n: u64) -> Self {
        Self(n * GIB)
    }

    pub fn bytes(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid size {0:?}: use a number with an optional unit such as 512MiB, 4GiB or 2G")]
pub struct ParseSizeError(String);

impl FromStr for ByteSize {
    type Err = ParseSizeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let err = || ParseSizeError(s.to_owned());
        let trimmed = s.trim();
        let split = trimmed
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(trimmed.len());
        let (num, unit) = trimmed.split_at(split);
        let multiplier = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 1,
            "k" | "kb" | "kib" => KIB,
            "m" | "mb" | "mib" => MIB,
            "g" | "gb" | "gib" => GIB,
            "t" | "tb" | "tib" => TIB,
            _ => return Err(err()),
        };
        let (int_part, frac_part) = num.split_once('.').unwrap_or((num, ""));
        if int_part.is_empty() && frac_part.is_empty() || frac_part.contains('.') {
            return Err(err());
        }
        let int: u64 = if int_part.is_empty() {
            0
        } else {
            int_part.parse().map_err(|_| err())?
        };
        let mut total = int.checked_mul(multiplier).ok_or_else(err)?;
        if !frac_part.is_empty() {
            if frac_part.len() > 9 {
                return Err(err());
            }
            let frac: u64 = frac_part.parse().map_err(|_| err())?;
            let scale = 10u64.pow(frac_part.len() as u32);
            let extra = u128::from(frac) * u128::from(multiplier) / u128::from(scale);
            total = total
                .checked_add(u64::try_from(extra).map_err(|_| err())?)
                .ok_or_else(err)?;
        }
        Ok(Self(total))
    }
}

impl ByteSize {
    /// One decimal in the largest unit, like `docker stats` and `wisp stats`: `25.5MiB`.
    pub fn approx(self) -> String {
        const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
        if self.0 < KIB {
            return format!("{}B", self.0);
        }
        let mut value = self.0 as f64 / KIB as f64;
        let mut unit = 0;
        while value >= 1024.0 && unit + 1 < UNITS.len() {
            value /= 1024.0;
            unit += 1;
        }
        let text = format!("{value:.1}");
        format!("{}{}", text.trim_end_matches(".0"), UNITS[unit])
    }

    pub fn exact(self) -> String {
        let b = self.0;
        for (unit, size) in [("TiB", TIB), ("GiB", GIB), ("MiB", MIB), ("KiB", KIB)] {
            if b >= size && b.is_multiple_of(size) {
                return format!("{}{unit}", b / size);
            }
        }
        format!("{b}B")
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.0;
        for (unit, size) in [("TiB", TIB), ("GiB", GIB), ("MiB", MIB), ("KiB", KIB)] {
            if b >= size && b.is_multiple_of(size) {
                return write!(f, "{}{unit}", b / size);
            }
        }
        for (unit, size) in [("TiB", TIB), ("GiB", GIB), ("MiB", MIB), ("KiB", KIB)] {
            if b >= size {
                return write!(f, "{:.1}{unit}", b as f64 / size as f64);
            }
        }
        write!(f, "{b}B")
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.exact())
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Num(u64),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Num(n) => Ok(Self(n)),
            Raw::Text(t) => t.parse().map_err(serde::de::Error::custom),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units() {
        assert_eq!("4GiB".parse::<ByteSize>().unwrap(), ByteSize::gib(4));
        assert_eq!("512 MiB".parse::<ByteSize>().unwrap(), ByteSize::mib(512));
        assert_eq!("2g".parse::<ByteSize>().unwrap(), ByteSize::gib(2));
        assert_eq!("1.5GiB".parse::<ByteSize>().unwrap(), ByteSize(3 * GIB / 2));
        assert_eq!("100".parse::<ByteSize>().unwrap(), ByteSize(100));
        assert!("abc".parse::<ByteSize>().is_err());
        assert!("4XB".parse::<ByteSize>().is_err());
        assert!(".".parse::<ByteSize>().is_err());
        assert!("1.2.3G".parse::<ByteSize>().is_err());
        assert_eq!("0.5K".parse::<ByteSize>().unwrap(), ByteSize(512));
    }

    #[test]
    fn rejects_overflow() {
        assert!("99999999TiB".parse::<ByteSize>().is_err());
        assert!("18446744073709551616".parse::<ByteSize>().is_err());
        assert_eq!(
            "18446744073709551615".parse::<ByteSize>().unwrap(),
            ByteSize(u64::MAX),
        );
    }

    #[test]
    fn serialization_is_exact() {
        for b in [
            ByteSize(4_348_654_387),
            ByteSize(1_000_001),
            ByteSize::gib(4),
            ByteSize(0),
        ] {
            let text = serde_json::to_string(&b).unwrap();
            let back: ByteSize = serde_json::from_str(&text).unwrap();
            assert_eq!(back, b, "{text}");
        }
        assert_eq!(
            serde_json::to_string(&ByteSize::gib(4)).unwrap(),
            "\"4GiB\"",
        );
    }

    #[test]
    fn displays_round_units() {
        assert_eq!(ByteSize::gib(4).to_string(), "4GiB");
        assert_eq!(ByteSize::mib(1536).to_string(), "1536MiB");
        assert_eq!(ByteSize(GIB + GIB / 2 + 1).to_string(), "1.5GiB");
        assert_eq!(ByteSize(12).to_string(), "12B");
    }
}

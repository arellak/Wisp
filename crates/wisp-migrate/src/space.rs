use serde::Serialize;

/// How much the migration writes against what the drive that holds Wisp's disk has free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Space {
    pub needed_bytes: u64,
    pub free_bytes: Option<u64>,
}

impl Space {
    /// Wisp's disk grows on the same drive, and ext4 needs headroom: 1.2 times the data.
    pub fn is_enough(&self) -> bool {
        self.free_bytes
            .is_none_or(|free| free >= self.needed_bytes.saturating_add(self.needed_bytes / 5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_needs_a_fifth_of_headroom() {
        let space = |free| Space {
            needed_bytes: 100,
            free_bytes: free,
        };
        assert!(space(Some(120)).is_enough());
        assert!(!space(Some(119)).is_enough());
        assert!(space(None).is_enough());
    }
}

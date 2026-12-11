use serde::Serialize;

use crate::checks::{Check, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Counts {
    pub ok: usize,
    pub skipped: usize,
    pub warn: usize,
    pub error: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub status: Status,
    pub counts: Counts,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn new(checks: Vec<Check>) -> Self {
        let mut counts = Counts::default();
        for check in &checks {
            match check.status {
                Status::Ok => counts.ok += 1,
                Status::Skipped => counts.skipped += 1,
                Status::Warn => counts.warn += 1,
                Status::Error => counts.error += 1,
            }
        }
        let status = checks
            .iter()
            .map(|c| c.status)
            .filter(|s| *s != Status::Skipped)
            .max()
            .unwrap_or(Status::Ok);
        Self {
            status,
            counts,
            checks,
        }
    }

    /// 0 when everything is fine, 1 with errors, 2 with warnings only.
    pub fn exit_code(&self) -> u8 {
        match self.status {
            Status::Error => 1,
            Status::Warn => 2,
            Status::Ok | Status::Skipped => 0,
        }
    }
}

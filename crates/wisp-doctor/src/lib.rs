//! The checks behind `wisp doctor` and the GUI's Troubleshoot page, and the diagnostics bundle
//! behind `wisp diag` (GH-30, GH-54).

pub mod bundle;
pub mod checks;
mod containers;
pub mod context;
pub mod docker_api;
pub mod facts;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
pub mod gather;
pub mod hints;
mod ports;
pub mod redact;
pub mod report;
#[cfg(test)]
mod tests;

pub use checks::{Check, CheckId, Status, evaluate};
pub use facts::Facts;
pub use gather::{Target, gather};
pub use hints::hint_for_code;
pub use report::{Counts, Report};

/// Gathers the facts and evaluates every check.
pub async fn run(target: &Target) -> Report {
    Report::new(evaluate(&gather(target).await))
}

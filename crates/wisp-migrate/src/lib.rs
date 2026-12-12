//! Migration from Docker Desktop to Wisp (GH-57): images, volumes, settings and, on request,
//! stopped copies of standalone containers move through the Docker API of both engines (Path A
//! in `docs/research/docker-desktop-layout.md`).
//! Docker Desktop's engine is only read: the only writes it gets are the creation and removal
//! of never-started helper containers from images it already has (GH-95).

pub mod containers;
pub mod desktop;
pub mod endpoint;
pub mod engine;
pub mod error;
pub mod images;
pub mod inventory;
pub mod manifest;
pub mod notes;
pub mod plan;
pub mod run;
pub mod settings;
pub mod space;
pub mod stall;
pub mod state;
pub mod volumes;

pub use endpoint::Host;
pub use engine::Engine;
pub use error::MigrateError;
pub use plan::{Plan, Selection};
pub use run::{Migration, Progress, Report};
pub use space::Space;
pub use state::{MigrationState, StateFile};

/// The label on every helper container and image the migration creates, valued with the run id.
pub const MIGRATION_LABEL: &str = "dev.wisp.migration";

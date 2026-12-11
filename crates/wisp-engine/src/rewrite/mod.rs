mod error;
mod paths;
mod route;

use serde_json::Value;

pub use error::{DockerErrorBody, MountType, REWRITE_ERROR_STATUS, RewriteError};
pub use paths::{
    PathRewriter, rewrite_container_create, rewrite_mount, rewrite_service_spec,
    rewrite_volume_create, translate_bind,
};
pub use route::{ApiRoute, is_event_stream, is_heavy, is_ping};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Unchanged,
    Changed,
}

impl Outcome {
    fn from_changed(changed: bool) -> Self {
        if changed {
            Self::Changed
        } else {
            Self::Unchanged
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyRewrite {
    Unchanged,
    Replaced(Vec<u8>),
}

pub trait RequestRewriter: Send + Sync {
    fn handles(&self, route: ApiRoute) -> bool;

    fn rewrite(&self, route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError>;
}

pub fn rewrite_body(
    rewriter: &dyn RequestRewriter,
    route: ApiRoute,
    body: &[u8],
) -> Result<BodyRewrite, RewriteError> {
    if !rewriter.handles(route) {
        return Ok(BodyRewrite::Unchanged);
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return Ok(BodyRewrite::Unchanged);
    };
    Ok(match rewriter.rewrite(route, &mut value)? {
        Outcome::Unchanged => BodyRewrite::Unchanged,
        Outcome::Changed => BodyRewrite::Replaced(value.to_string().into_bytes()),
    })
}

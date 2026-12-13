mod error;
mod gpu;
mod host_names;
mod isolation;
mod paths;
mod route;
mod wsl_client;

use std::sync::Arc;

use serde_json::Value;

pub use error::{DockerErrorBody, MountType, REWRITE_ERROR_STATUS, RewriteError};
pub use gpu::{GPU_DEVICE, GpuRewriter, rewrite_gpu_requests};
pub use host_names::{
    HOST_GATEWAY, HOST_NAMES, HostNamesRewriter, add_host_names, add_service_host_names,
};
pub use isolation::{IsolationRewriter, IsolationRules};
pub use paths::{
    PathRewriter, rewrite_container_create, rewrite_mount, rewrite_service_spec,
    rewrite_volume_create, translate_bind,
};
pub use route::{ApiRoute, ContainerStart, is_event_stream, is_heavy, is_ping, request_summary};
pub use wsl_client::WslClientRewriter;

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

/// Runs each rewriter that handles the route, in order.
pub struct RewriterChain(Vec<Arc<dyn RequestRewriter>>);

impl RewriterChain {
    pub fn new(rewriters: Vec<Arc<dyn RequestRewriter>>) -> Self {
        Self(rewriters)
    }
}

impl RequestRewriter for RewriterChain {
    fn handles(&self, route: ApiRoute) -> bool {
        self.0.iter().any(|rewriter| rewriter.handles(route))
    }

    fn rewrite(&self, route: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        let mut changed = false;
        for rewriter in self.0.iter().filter(|rewriter| rewriter.handles(route)) {
            changed |= rewriter.rewrite(route, body)? == Outcome::Changed;
        }
        Ok(Outcome::from_changed(changed))
    }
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

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wisp_platform::wsl::WslHostPaths;

    use super::*;

    #[test]
    fn a_chain_translates_paths_and_adds_host_names() {
        let chain = RewriterChain::new(vec![
            Arc::new(PathRewriter::new(WslHostPaths::default())),
            Arc::new(HostNamesRewriter::new(|| true)),
        ]);
        let body = json!({"HostConfig": {"Binds": [r"C:\src:/app"]}}).to_string();
        let BodyRewrite::Replaced(out) =
            rewrite_body(&chain, ApiRoute::ContainerCreate, body.as_bytes()).unwrap()
        else {
            panic!("not rewritten");
        };
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out["HostConfig"]["Binds"], json!(["/mnt/c/src:/app"]));
        assert_eq!(out["HostConfig"]["ExtraHosts"].as_array().unwrap().len(), 2);
        assert!(chain.handles(ApiRoute::VolumeCreate));
        assert_eq!(
            rewrite_body(&chain, ApiRoute::VolumeCreate, br#"{"Name":"v"}"#).unwrap(),
            BodyRewrite::Unchanged,
        );
    }

    #[test]
    fn a_failing_rewriter_fails_the_chain() {
        let chain = RewriterChain::new(vec![
            Arc::new(HostNamesRewriter::new(|| true)),
            Arc::new(PathRewriter::new(WslHostPaths::default())),
        ]);
        let body = json!({"HostConfig": {"Binds": ["./src:/app"]}}).to_string();
        assert!(rewrite_body(&chain, ApiRoute::ContainerCreate, body.as_bytes()).is_err());
    }
}

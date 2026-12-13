use serde_json::{Map, Value, json};

use super::paths::{field, field_name_matches};
use super::{ApiRoute, Outcome, RequestRewriter, RewriteError};

/// The CDI device the agent describes when WSL provides an NVIDIA GPU (GH-231).
pub const GPU_DEVICE: &str = "nvidia.com/gpu=all";

/// Turns `--gpus` requests on container create into the agent's CDI device. dockerd has no
/// driver for them without NVIDIA's hook binary. WSL gives the VM every GPU as one `/dev/dxg`,
/// so any count or device selection gets all GPUs, as with Docker Desktop.
pub struct GpuRewriter;

/// The last matching key wins in Go's decoder, which also ignores case.
fn last_mut<'a>(object: &'a mut Map<String, Value>, name: &str) -> Option<&'a mut Value> {
    object
        .iter_mut()
        .filter(|(key, _)| field_name_matches(key, name))
        .map(|(_, value)| value)
        .next_back()
}

fn text<'a>(request: &'a Map<String, Value>, name: &str) -> &'a str {
    field(request, name).and_then(Value::as_str).unwrap_or("")
}

fn is_gpu_request(request: &Value) -> bool {
    let Some(request) = request.as_object() else {
        return false;
    };
    let driver = text(request, "Driver");
    if !matches!(driver, "" | "nvidia") {
        return false;
    }
    let asks_gpu = field(request, "Capabilities")
        .and_then(Value::as_array)
        .is_some_and(|sets| {
            sets.iter()
                .filter_map(Value::as_array)
                .any(|set| set.iter().any(|cap| cap.as_str() == Some("gpu")))
        });
    asks_gpu || driver == "nvidia"
}

fn is_gpu_device(request: &Value) -> bool {
    request.as_object().is_some_and(|request| {
        text(request, "Driver") == "cdi"
            && field(request, "DeviceIDs")
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(GPU_DEVICE)))
    })
}

pub fn rewrite_gpu_requests(body: &mut Value) -> Outcome {
    let Some(requests) = body
        .as_object_mut()
        .and_then(|body| last_mut(body, "HostConfig"))
        .and_then(Value::as_object_mut)
        .and_then(|host| last_mut(host, "DeviceRequests"))
        .and_then(Value::as_array_mut)
    else {
        return Outcome::Unchanged;
    };
    let before = requests.len();
    requests.retain(|request| !is_gpu_request(request));
    if requests.len() == before {
        return Outcome::Unchanged;
    }
    if !requests.iter().any(is_gpu_device) {
        requests.push(json!({
            "Driver": "cdi",
            "Count": 0,
            "DeviceIDs": [GPU_DEVICE],
            "Capabilities": null,
            "Options": {},
        }));
    }
    Outcome::Changed
}

impl RequestRewriter for GpuRewriter {
    fn handles(&self, route: ApiRoute) -> bool {
        route == ApiRoute::ContainerCreate
    }

    fn rewrite(&self, _: ApiRoute, body: &mut Value) -> Result<Outcome, RewriteError> {
        Ok(rewrite_gpu_requests(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests(body: &Value) -> &Vec<Value> {
        body["HostConfig"]["DeviceRequests"].as_array().unwrap()
    }

    fn cdi() -> Value {
        json!({"Driver": "cdi", "Count": 0, "DeviceIDs": [GPU_DEVICE], "Capabilities": null, "Options": {}})
    }

    #[test]
    fn gpus_all_becomes_the_cdi_device() {
        let mut body = json!({"Image": "cuda", "HostConfig": {"DeviceRequests": [
            {"Driver": "", "Count": -1, "DeviceIDs": null, "Capabilities": [["gpu"]], "Options": {}}
        ]}});
        assert_eq!(rewrite_gpu_requests(&mut body), Outcome::Changed);
        assert_eq!(requests(&body), &vec![cdi()]);
    }

    #[test]
    fn counts_ids_and_compose_reservations_all_get_every_gpu_once() {
        let mut body = json!({"HostConfig": {"DeviceRequests": [
            {"Driver": "nvidia", "Count": 1, "Capabilities": [["gpu", "utility"]]},
            {"Driver": "", "DeviceIDs": ["0", "GPU-1234"], "Capabilities": [["compute"], ["gpu"]]},
            {"Driver": "nvidia", "Count": 2}
        ]}});
        assert_eq!(rewrite_gpu_requests(&mut body), Outcome::Changed);
        assert_eq!(requests(&body), &vec![cdi()]);
    }

    #[test]
    fn other_device_requests_stay_and_an_existing_cdi_request_is_not_duplicated() {
        let mut body = json!({"HostConfig": {"DeviceRequests": [
            {"Driver": "cdi", "DeviceIDs": ["vendor.com/fpga=0"]},
            {"Driver": "amd", "Capabilities": [["gpu"]]}
        ]}});
        assert_eq!(rewrite_gpu_requests(&mut body), Outcome::Unchanged);
        assert_eq!(requests(&body).len(), 2);

        let mut body = json!({"HostConfig": {"DeviceRequests": [
            {"Driver": "cdi", "DeviceIDs": [GPU_DEVICE]},
            {"Capabilities": [["gpu"]]}
        ]}});
        assert_eq!(rewrite_gpu_requests(&mut body), Outcome::Changed);
        assert_eq!(
            requests(&body),
            &vec![json!({"Driver": "cdi", "DeviceIDs": [GPU_DEVICE]})],
        );
    }

    #[test]
    fn bodies_without_gpu_requests_are_left_alone() {
        for mut body in [
            json!({"Image": "alpine"}),
            json!({"HostConfig": null}),
            json!({"HostConfig": {"DeviceRequests": null}}),
            json!({"HostConfig": {"DeviceRequests": []}}),
            json!({"HostConfig": {"DeviceRequests": [{"Capabilities": [["compute"]]}]}}),
            json!([1, 2]),
        ] {
            let before = body.clone();
            assert_eq!(rewrite_gpu_requests(&mut body), Outcome::Unchanged);
            assert_eq!(body, before);
        }
    }

    #[test]
    fn keys_match_without_case_like_dockerd() {
        let mut body = json!({"hostconfig": {"deviceRequests": [
            {"driver": "", "capabilities": [["gpu"]]}
        ]}});
        assert_eq!(rewrite_gpu_requests(&mut body), Outcome::Changed);
        assert_eq!(body["hostconfig"]["deviceRequests"], json!([cdi()]));
    }

    #[test]
    fn only_container_create_is_handled() {
        assert!(GpuRewriter.handles(ApiRoute::ContainerCreate));
        assert!(!GpuRewriter.handles(ApiRoute::ServiceCreate));
        assert!(!GpuRewriter.handles(ApiRoute::VolumeCreate));
    }
}

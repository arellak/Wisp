use slint::{ComponentHandle, Model};

use crate::{
    services::docker::{NetworkRequest, Request, Target, objects::NetworkDetail},
    state::{
        actions::{count, names, stats},
        bindings::{self, Requests, view},
        forms,
        object_detail::{self, Section, pairs, yes_no},
        resources::{Network, ResourceView, format::short_id},
    },
    ui::{self, AppWindow, NetworkState, ResourceKind},
};

pub fn selection(selected: &[Network]) -> ui::NetworkSelection {
    ui::NetworkSelection {
        count: count(selected.len()),
        names: names(selected.iter().map(|n| n.name.as_str())).into(),
        removable: count(selected.iter().filter(|n| !n.is_predefined()).count()),
    }
}

/// Docker refuses to remove `bridge`, `host` and `none`, so they are left out.
pub fn targets(selected: &[Network]) -> Vec<Target> {
    selected
        .iter()
        .filter(|network| !network.is_predefined())
        .map(|network| Target {
            id: network.id.clone(),
            name: network.name.clone(),
        })
        .collect()
}

pub fn sync(app: &AppWindow, view: &ResourceView<'_>) {
    let state = app.global::<NetworkState>();
    let networks = view.networks;
    state.set_selection(selection(&networks.selected_items()));
    state.set_sort(bindings::sort_state(networks.sort()));
    state.set_stats(stats(
        "network",
        networks.len(),
        networks.row_count(),
        networks.count_where(|n| !n.is_predefined()),
        "custom",
    ));
}

pub fn detail_sections(detail: &NetworkDetail) -> Vec<Section> {
    let mut overview = pairs(&[
        ("ID", short_id(&detail.id).to_owned()),
        ("Driver", detail.driver.clone()),
        ("Scope", detail.scope.clone()),
        ("Created", object_detail::when(&detail.created)),
    ]);
    for pool in &detail.pools {
        overview.extend(pairs(&[
            ("Subnet", pool.subnet.clone()),
            ("Gateway", pool.gateway.clone()),
        ]));
    }
    overview.extend([
        ("Internal".to_owned(), yes_no(detail.internal)),
        ("Attachable".to_owned(), yes_no(detail.attachable)),
        ("IPv6".to_owned(), yes_no(detail.ipv6)),
    ]);
    let containers = detail
        .endpoints
        .iter()
        .map(|endpoint| {
            let addresses: Vec<&str> = [endpoint.ipv4.as_str(), endpoint.ipv6.as_str()]
                .into_iter()
                .filter(|address| !address.is_empty())
                .collect();
            (endpoint.container.clone(), addresses.join(", "))
        })
        .collect();
    vec![
        Section::new("Overview", overview, ""),
        Section::counted("Containers", containers, "No containers are connected."),
        Section::counted("Labels", detail.labels.clone(), "No labels."),
    ]
}

pub fn apply_detail(app: &AppWindow, id: &str, result: Result<NetworkDetail, String>) {
    let state = app.global::<NetworkState>();
    let current = state.get_detail();
    if current.key != id {
        return;
    }
    state.set_detail(match result {
        Ok(detail) => object_detail::ready(current, detail_sections(&detail)),
        Err(message) => object_detail::failed(current, &message),
    });
}

pub fn engine_required(app: &AppWindow) {
    let state = app.global::<NetworkState>();
    let detail = state.get_detail();
    if detail.loading {
        state.set_detail(object_detail::failed(detail, "The engine is not running."));
    }
}

fn selected(app: &slint::Weak<AppWindow>) -> Vec<Network> {
    app.upgrade()
        .and_then(|app| view(&app, |view| view.networks.selected_items()))
        .unwrap_or_default()
}

fn spec(form: &ui::NetworkForm) -> Result<crate::services::docker::NetworkSpec, forms::FormError> {
    forms::network_spec(
        &form.name,
        &form.subnet,
        &form.gateway,
        form.internal,
        &form.labels,
    )
}

pub fn bind(app: &AppWindow, requests: &Requests) {
    let state = app.global::<NetworkState>();
    let weak = app.as_weak();
    state.on_sort_requested(move |column| {
        bindings::sort_list(&weak, ResourceKind::Networks, column);
    });
    state.on_check(|form| match spec(&form) {
        Ok(_) => "".into(),
        Err(error) => error.to_string().into(),
    });
    let send = requests.clone();
    state.on_create(move |form| {
        if let Ok(spec) = spec(&form) {
            send(Request::Network(NetworkRequest::Create(spec)));
        }
    });
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_remove(move || {
        let targets = targets(&selected(&weak));
        if !targets.is_empty() {
            send(Request::Network(NetworkRequest::Remove(targets)));
        }
    });
    let send = requests.clone();
    state.on_prune(move || send(Request::Network(NetworkRequest::Prune)));
    let (weak, send) = (app.as_weak(), requests.clone());
    state.on_inspect(move || {
        let Some(app) = weak.upgrade() else {
            return;
        };
        let Some(network) = view(&app, |view| {
            view.networks
                .cursor_item()
                .or_else(|| view.networks.selected_items().into_iter().next())
        })
        .flatten() else {
            return;
        };
        app.global::<NetworkState>()
            .set_detail(object_detail::loading(
                &network.id,
                &network.name,
                &format!("{} network", network.driver),
            ));
        send(Request::Network(NetworkRequest::Inspect(network.id)));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::docker::objects::{IpamPool, NetworkEndpoint};

    fn network(name: &str) -> Network {
        Network {
            id: format!("id-{name}"),
            name: name.to_owned(),
            driver: "bridge".to_owned(),
            ..Network::default()
        }
    }

    #[test]
    fn predefined_networks_are_never_targets() {
        let selected = [network("bridge"), network("backend"), network("none")];
        let picked = selection(&selected);
        assert_eq!((picked.count, picked.removable), (3, 1));
        let names: Vec<String> = targets(&selected).into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["backend"]);
    }

    #[test]
    fn details_show_pools_and_container_addresses() {
        let detail = NetworkDetail {
            id: "0123456789abcdef0123".to_owned(),
            name: "backend".to_owned(),
            driver: "bridge".to_owned(),
            scope: "local".to_owned(),
            created: String::new(),
            internal: true,
            attachable: false,
            ipv6: false,
            pools: vec![IpamPool {
                subnet: "172.30.0.0/16".to_owned(),
                gateway: "172.30.0.1".to_owned(),
            }],
            labels: Vec::new(),
            endpoints: vec![NetworkEndpoint {
                container: "web".to_owned(),
                ipv4: "172.30.0.2/16".to_owned(),
                ipv6: "fd00::2/64".to_owned(),
            }],
        };
        let sections = detail_sections(&detail);
        let overview = &sections[0].items;
        assert!(overview.contains(&("ID".to_owned(), "0123456789ab".to_owned())));
        assert!(overview.contains(&("Gateway".to_owned(), "172.30.0.1".to_owned())));
        assert!(overview.contains(&("Internal".to_owned(), "Yes".to_owned())));
        assert!(!overview.iter().any(|(key, _)| key == "Created"));
        assert_eq!(sections[1].title, "Containers (1)");
        assert_eq!(
            sections[1].items,
            [("web".to_owned(), "172.30.0.2/16, fd00::2/64".to_owned())],
        );
        assert_eq!(sections[2].empty, "No labels.");
    }
}

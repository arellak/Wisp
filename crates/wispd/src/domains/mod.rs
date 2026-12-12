//! Opt-in loopback endpoints for individual containers and Compose services.
mod dns;

use crate::containers::get_json;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    task::JoinSet,
    time::timeout,
};
use tracing::{debug, info, warn};
use wisp_core::{
    Config, EngineState,
    config::{DomainPorts, domain_address},
};
use wisp_engine::relay::{Activity, RequestKind};
use wisp_platform::{
    EngineHost,
    wsl::{DistroName, cli},
};

type Domains = BTreeMap<String, DomainPorts>;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    state: String,
    names: Option<Vec<String>>,
    labels: Option<BTreeMap<String, String>>,
    network_settings: Option<Networks>,
}
#[derive(Deserialize)]
struct Networks {
    #[serde(rename = "Networks")]
    networks: Option<BTreeMap<String, Endpoint>>,
}
#[derive(Deserialize)]
struct Endpoint {
    #[serde(rename = "IPAddress")]
    address: Option<String>,
    #[serde(rename = "NetworkID")]
    network: Option<String>,
}
#[derive(Deserialize)]
struct Network {
    #[serde(rename = "Driver")]
    driver: String,
}

impl Container {
    fn matches(&self, name: &str) -> bool {
        if self.state != "running" {
            return false;
        }
        if let Some((service, project)) = name.split_once('.') {
            return self.labels.as_ref().is_some_and(|labels| {
                labels
                    .get("com.docker.compose.service")
                    .is_some_and(|s| s == service)
                    && labels
                        .get("com.docker.compose.project")
                        .is_some_and(|p| p == project)
                    && !labels
                        .get("com.docker.compose.oneoff")
                        .is_some_and(|s| s.eq_ignore_ascii_case("true"))
            });
        }
        self.names
            .iter()
            .flatten()
            .any(|entry| entry.strip_prefix('/') == Some(name))
    }
}

fn candidates<'a>(list: &'a [Container], name: &str) -> impl Iterator<Item = (&'a str, Ipv4Addr)> {
    list.iter()
        .filter(move |item| item.matches(name))
        .filter_map(|item| item.network_settings.as_ref()?.networks.as_ref())
        .flat_map(|networks| networks.values())
        .filter_map(|endpoint| {
            let address = endpoint.address.as_ref()?.parse::<Ipv4Addr>().ok()?;
            let id = endpoint.network.as_deref()?;
            (address.is_private() && id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                .then_some((id, address))
        })
}

async fn resolve(engine: &impl EngineHost, name: &str) -> anyhow::Result<Ipv4Addr> {
    let transport = engine
        .transport()
        .ok_or_else(|| anyhow::anyhow!("engine stopped"))?;
    let list: Vec<Container> = get_json(transport.connect().await?, "/containers/json").await?;
    for (id, ip) in candidates(&list, name) {
        let network: Network =
            get_json(transport.connect().await?, &format!("/networks/{id}")).await?;
        if network.driver == "bridge" {
            return Ok(ip);
        }
    }
    anyhow::bail!("no running bridge container for this domain")
}

struct Proxy<H> {
    engine: Arc<H>,
    distro: DistroName,
    activity: Arc<Activity>,
    capacity: Arc<Semaphore>,
}

impl<H: EngineHost> Proxy<H> {
    async fn forward(&self, name: String, port: u16, client: tokio::net::TcpStream) {
        let _usage = self.activity.enter(RequestKind::Usage).await;
        let target = timeout(Duration::from_secs(5), resolve(self.engine.as_ref(), &name)).await;
        let Ok(Ok(ip)) = target else {
            debug!(%name, "no container domain target");
            return;
        };
        if self.engine.state() != EngineState::Running {
            return;
        }
        let address = SocketAddrV4::new(ip, port);
        if let Err(e) = cli::bridge_tcp(&self.distro, address, client).await {
            debug!(%name, error = %e, "container domain connection ended");
        }
    }

    async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        name: String,
        port: u16,
    ) -> std::io::Result<()> {
        let mut clients = JoinSet::new();
        loop {
            let (client, peer) = tokio::select! {
                Some(_) = clients.join_next() => continue,
                result = listener.accept() => result?,
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
                continue;
            };
            let proxy = self.clone();
            let name = name.clone();
            clients.spawn(async move {
                let _permit = permit;
                proxy.forward(name, port, client).await;
            });
        }
    }

    async fn bind(
        self: &Arc<Self>,
        domains: &Domains,
        tasks: &mut JoinSet<std::io::Result<()>>,
    ) -> std::io::Result<()> {
        let mut records = dns::Records::new();
        let socket = tokio::net::UdpSocket::bind((dns::RESOLVER, 53)).await?;
        for (name, ports) in domains {
            let ip = domain_address(name);
            for (host, guest) in [(80, ports.http), (443, ports.https)] {
                let Some(guest) = guest else {
                    continue;
                };
                let listener = TcpListener::bind((ip, host)).await?;
                info!(%name, %ip, host, guest = guest.get(), "listening for container domain");
                tasks.spawn(self.clone().serve(listener, name.clone(), guest.get()));
            }
            records.insert(name.clone(), ip);
        }
        tasks.spawn(dns::serve(socket, records));
        Ok(())
    }
}

pub async fn run<H: EngineHost>(
    engine: Arc<H>,
    distro: DistroName,
    mut config: watch::Receiver<Config>,
    activity: Arc<Activity>,
) {
    let mut states = engine.subscribe();
    let proxy = Arc::new(Proxy {
        engine,
        distro,
        activity,
        capacity: Arc::new(Semaphore::new(32)),
    });
    let mut tasks = JoinSet::new();
    loop {
        let running = *states.borrow_and_update() == EngineState::Running;
        let domains = config.borrow_and_update().docker.domains.clone();
        if running
            && !domains.is_empty()
            && let Err(error) = proxy.bind(&domains, &mut tasks).await
        {
            tasks.shutdown().await;
            warn!(%error, "container domains unavailable, check loopback ports 53, 80 and 443");
        }
        let closed = tokio::select! {
            result = states.changed() => result.is_err(),
            closed = async { config.wait_for(|c| c.docker.domains != domains).await.is_err() } => closed,
            Some(result) = tasks.join_next() => {
                warn!(?result, "container domain listener stopped");
                tokio::time::sleep(Duration::from_secs(1)).await;
                false
            },
        };
        tasks.shutdown().await;
        if closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fixture(ip: &str) -> Container {
        serde_json::from_value(json!({
            "State":"running","Names":["/demo-web-1"],
            "Labels":{"com.docker.compose.service":"web","com.docker.compose.project":"demo"},
            "NetworkSettings":{"Networks":{"demo_default":{"IPAddress":ip,"NetworkID":"a".repeat(64)}}},
        })).unwrap()
    }
    #[test]
    fn resolves_only_a_running_service_or_its_exact_name() {
        let mut item = fixture("172.18.0.2");
        assert!(item.matches("web.demo"));
        assert!(item.matches("demo-web-1"));
        assert!(!item.matches("demo.web"));
        assert!(!item.matches("web"));
        item.labels
            .as_mut()
            .unwrap()
            .insert("com.docker.compose.oneoff".into(), "True".into());
        assert!(!item.matches("web.demo"));
        item.state = "paused".into();
        assert!(!item.matches("demo-web-1"));
    }
    #[test]
    fn ignores_missing_public_and_loopback_targets() {
        let list = ["", "127.0.0.1", "169.254.1.1", "8.8.8.8", "172.18.0.2"].map(fixture);
        let ips: Vec<_> = candidates(&list, "web.demo").map(|(_, ip)| ip).collect();
        assert_eq!(ips, [Ipv4Addr::new(172, 18, 0, 2)]);
    }
    #[test]
    fn domains_are_opt_in_and_checked_before_binding() {
        let parse = |text: &str| Config::parse(text, std::path::Path::new("config.toml"));
        assert!(parse("").unwrap().config.docker.domains.is_empty());
        let good = parse("[docker.domains]\n'web.demo' = { http = 8080, https = 8443 }\n").unwrap();
        assert_eq!(
            good.config.docker.domains["web.demo"].http.unwrap().get(),
            8080,
        );
        assert!(domain_address("web.demo").is_loopback());
        assert_eq!(
            parse(&good.config.to_toml().unwrap()).unwrap().config,
            good.config,
        );
        for bad in [
            "'bad.name.extra' = { http = 80 }",
            "'-bad' = { https = 443 }",
            "web = { http = 0 }",
            "web = {}",
            "'a..b' = {http=80}",
        ] {
            assert!(parse(&format!("[docker.domains]\n{bad}")).is_err());
        }
    }
}

#![cfg(windows)]
#![allow(clippy::unwrap_used)]

mod common;
#[path = "common/engine.rs"]
mod engine;

use std::time::Instant;

use common::{Recorded, headless, render};
use engine::{IMAGE, TARBALL_ENV, WISPD_ENV, docker, memory, pull, remove, shell, sleeper};
use slint::{ComponentHandle, Model};
use wisp_core::EngineState;
use wisp_gui::{
    services::{
        Update,
        docker::{
            BollardApi, DockerApi, DockerObjects, NetworkSpec, VolumePrune, VolumeSpec,
            api::snapshot,
        },
    },
    state::{
        resources::{Change, FeedStatus},
        store,
    },
    ui::{self, NetworkState, VolumeState},
};

const POPULATE: &str = "set -e; cd /v; mkdir -p 'a/b c' empty; printf hello > 'a/b c/hello.txt'; \
    head -c 3000000 /dev/urandom > blob.bin; chmod 640 blob.bin; chown 1000:1000 blob.bin; \
    ln -s 'a/b c/hello.txt' link; printf 'grüße' > 'ümlaut file.txt'; touch -d '2020-01-02 03:04:05' blob.bin";
const LISTING: &str = "cd \"$1\" && { find . -type f -exec sha256sum {} + ; \
    find . -mindepth 1 -exec stat -c '%n %a %u:%g %F %s %Y %N' {} + ; stat -c '. %a %u:%g' . ; } | sort";

fn listing(dir: &str) -> String {
    format!("set -- {dir}; {LISTING}")
}

/// GH-51 acceptance: a volume exported to a .tar and imported into a new volume holds the same
/// files, modes, owners, times and links. The engine stamps the new volume's root directory with
/// the import time, so only its mode and owner are compared. Runs a real engine in a throwaway `wisp-test-gui4-*`
/// distro and drives the Volumes and Networks pages with what it lists.
#[test]
#[ignore = "needs WSL 2, WISP_TEST_DISTRO_TARBALL and WISP_TEST_WISPD"]
fn volumes_round_trip_through_a_tar_and_networks_list_their_containers() {
    let Some(tarball) = std::env::var_os(TARBALL_ENV) else {
        eprintln!("skipped: set {TARBALL_ENV} and {WISPD_ENV}");
        return;
    };
    let suffix = std::process::id();
    let pipe = format!("wisp-test-gui4-{suffix}");
    let distro = format!("wisp-test-gui4-{suffix}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (guard, client) = runtime.block_on(engine::engine(&pipe, &distro, &tarball));
    let docker = docker(&pipe);
    let api = BollardApi::for_pipe(&pipe).unwrap();
    let folder = guard.home.join("Exporte mit Leerzeichen äöü");
    std::fs::create_dir_all(&folder).unwrap();
    let archive = folder.join("quelle.tar");

    let endpoint = runtime.block_on(async {
        pull(&docker, IMAGE).await;
        api.create_volume(&VolumeSpec {
            name: "source".to_owned(),
            driver: "local".to_owned(),
            labels: vec![("team".to_owned(), "web".to_owned())],
        })
        .await
        .unwrap();
        let (code, output) = shell(&docker, &["source:/v"], POPULATE).await;
        assert_eq!(code, 0, "{output}");

        let started = Instant::now();
        let exported = api.export_volume("source", &archive, false).await.unwrap();
        eprintln!("exported {exported} bytes in {:?}", started.elapsed());
        assert_eq!(exported, std::fs::metadata(&archive).unwrap().len());
        assert!(exported > 3_000_000);
        assert!(
            api.export_volume("missing", &folder.join("missing.tar"), false)
                .await
                .is_err(),
            "exporting a volume that does not exist fails and creates none",
        );
        assert!(!folder.join("missing.tar").exists());
        assert_eq!(
            std::fs::read_dir(&folder).unwrap().count(),
            1,
            "no staging file is left",
        );

        let imported = api.import_volume("copy", &archive).await.unwrap();
        assert_eq!(imported, exported);
        let (code, original) = shell(&docker, &["source:/v:ro"], &listing("/v")).await;
        assert_eq!(code, 0, "{original}");
        let (code, copy) = shell(&docker, &["copy:/v:ro"], &listing("/v")).await;
        assert_eq!(code, 0, "{copy}");
        eprintln!("source volume:\n{original}");
        assert!(original.contains("hello.txt") && original.contains("ümlaut file.txt"));
        assert!(original.contains("blob.bin 640 1000:1000"), "{original}");
        assert_eq!(copy, original, "the import holds exactly what was exported");

        let volumes = api.volumes().await.unwrap();
        assert!(
            !volumes
                .iter()
                .any(|v| v.name.starts_with("wisp-volume-helper")),
            "no helper is left behind",
        );
        let sizes = api.volume_sizes().await.unwrap();
        let size = sizes.iter().find(|(name, _)| name == "source").unwrap().1;
        assert!(size >= 3_000_000, "source is {size} bytes");
        let detail = api.inspect_volume("source").await.unwrap();
        assert_eq!(detail.labels, [("team".to_owned(), "web".to_owned())]);
        assert!(detail.mountpoint.ends_with("/source/_data"));

        api.create_network(&NetworkSpec {
            name: "wisp-test-net".to_owned(),
            subnet: Some("172.31.0.0/16".to_owned()),
            gateway: Some("172.31.0.1".to_owned()),
            ..NetworkSpec::default()
        })
        .await
        .unwrap();
        let sleeper = sleeper(&docker, "on-the-net", "wisp-test-net").await;
        let networks = api.networks().await.unwrap();
        let net = networks.iter().find(|n| n.name == "wisp-test-net").unwrap();
        assert_eq!(net.subnets, ["172.31.0.0/16"]);
        let detail = api.inspect_network(&net.id).await.unwrap();
        assert_eq!(detail.pools[0].gateway, "172.31.0.1");
        assert_eq!(detail.endpoints.len(), 1);
        let endpoint = detail.endpoints[0].clone();
        assert!(endpoint.ipv4.starts_with("172.31."), "{endpoint:?}");
        let snap = snapshot(&api).await.unwrap();
        remove(&docker, &sleeper).await;
        assert!(api.remove_network("bridge").await.is_err());
        let pruned = api.prune_networks().await.unwrap();
        assert_eq!(pruned, 1, "the test network is unused now");
        api.remove_volume("copy").await.unwrap();
        let report = api.prune_volumes(VolumePrune::All).await.unwrap();
        assert_eq!(report.deleted, 1, "source is unused");
        assert!(report.reclaimed >= 3_000_000);
        (endpoint, snap)
    });
    let (endpoint, snap) = endpoint;

    let window = headless(1180, 720);
    let recorded = Recorded::default();
    let (app, context) = common::window(&recorded);
    app.show().unwrap();
    common::start(&app, &context, EngineState::Running);
    store::apply(&app, &context, Update::Feed(FeedStatus::Live));
    store::apply(
        &app,
        &context,
        Update::Resources(vec![Change::Reset(Box::new(snap))]),
    );
    app.set_page(ui::Page::Volumes);
    render(&window);
    let volumes = app.get_volumes();
    let names: Vec<String> = volumes.iter().map(|row| row.name.to_string()).collect();
    assert_eq!(names, ["copy", "source"]);
    assert_eq!(
        app.global::<VolumeState>().get_stats().summary,
        "2 volumes, 0 in use",
    );
    app.set_page(ui::Page::Networks);
    render(&window);
    let state = app.global::<NetworkState>();
    assert_eq!(state.get_stats().summary, "4 networks, 1 custom");
    eprintln!("endpoint {endpoint:?}");
    let (ws, private) = memory();
    eprintln!("GUI with real volumes and networks: working set {ws} MiB, private {private} MiB");

    runtime.block_on(client.stop_engine()).unwrap();
    drop(client);
    drop(guard);
    app.hide().unwrap();
}

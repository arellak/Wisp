use std::{sync::Arc, time::Duration};

use tokio::{task::JoinHandle, time::sleep};
use tracing::warn;
use wisp_core::{EngineState, disk::low_space_threshold};
use wisp_platform::{EngineHost, disk::DiskControl};

use super::DiskService;

/// Online discard (`/` is mounted with `discard`) already returns most freed blocks; the
/// periodic trim catches what it skipped.
pub const TRIM_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Warns when the drive runs full or the disk is not sparse each time the engine starts, and
/// trims the running engine every `interval`.
pub fn spawn_maintenance<H: EngineHost, D: DiskControl>(
    service: Arc<DiskService<H, D>>,
    interval: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut states = service.engine.subscribe();
        loop {
            if states
                .wait_for(|state| *state == EngineState::Running)
                .await
                .is_err()
            {
                return;
            }
            warn_if_low(&service).await;
            warn_if_not_sparse(&service).await;
            loop {
                tokio::select! {
                    () = sleep(interval) => {
                        if let Err(e) = service.trim_running().await {
                            warn!(error = %e, "the periodic trim failed");
                        }
                    }
                    changed = states.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        if *states.borrow_and_update() != EngineState::Running {
                            break;
                        }
                    }
                }
            }
        }
    })
}

async fn warn_if_low<H: EngineHost, D: DiskControl>(service: &DiskService<H, D>) {
    let disk = service.disk().clone();
    match tokio::task::spawn_blocking(move || disk.host_drive()).await {
        Ok(Ok(drive)) if drive.is_low() => warn!(
            drive = %drive.path.display(),
            free_mib = drive.free_bytes >> 20,
            threshold_mib = low_space_threshold(drive.total_bytes) >> 20,
            "the drive that holds the engine disk is almost full; run `wisp disk usage`",
        ),
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!(error = %e, "cannot read the free space of the Wisp drive"),
        Err(e) => warn!(error = %e, "the free space check failed"),
    }
}

/// Compacting an old disk stops the engine and can take minutes, so it is left to the user
/// instead of an engine stop (GH-91).
async fn warn_if_not_sparse<H: EngineHost, D: DiskControl>(service: &DiskService<H, D>) {
    match service.vhdx().await {
        Ok(Some(vhdx)) if !vhdx.sparse => warn!(
            disk = %vhdx.path.display(),
            "the engine disk is not sparse, so space freed in the engine stays allocated on \
             Windows; run `wisp disk compact` once",
        ),
        Ok(_) => {}
        Err(e) => warn!(error = %e, "cannot read the engine disk"),
    }
}

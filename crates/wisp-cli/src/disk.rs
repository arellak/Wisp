use std::{
    fmt::Write as _,
    io::{BufRead as _, IsTerminal as _},
};

use wisp_core::{
    ByteSize, EngineState, ErrorCode, HasErrorCode,
    disk::{
        CompactMethod, CompactParams, CompactResult, DiskReport, DiskWarning, RunningEngine,
        TrimResult, UsageRow,
    },
};
use wisp_ipc::{COMPACT_PARAMS_VERSION, Client};

use crate::{
    cli::DiskCommand,
    docker_api::{self, ContainerSummary, DockerApiError},
    output::{Painter, Table, Tone, eprint, print, print_json},
    session::Session,
};

pub async fn run(session: &Session, command: DiskCommand) -> anyhow::Result<()> {
    let painter = Painter::ansi();
    match command {
        DiskCommand::Move { dir } => {
            let instance =
                wisp_ipc::acquire(&session.endpoint, wisp_ipc::PeerInfo::new("wisp-cli")).await?;
            let wisp_ipc::Instance::Primary(_listener) = instance else {
                anyhow::bail!("run `wisp shutdown` before moving the disk");
            };
            wisp_platform::wsl::move_disk(&session.paths, &session.distro, &dir).await?;
            print(&format!("Moved the engine disk to {}.\n", dir.display()));
        }
        DiskCommand::Usage(args) => {
            let client = session.connect_or_launch().await?;
            let report = client.disk_usage().await?;
            if args.json {
                print_json(&report)?;
            } else {
                print(&render_usage(&report, painter));
            }
        }
        DiskCommand::Trim(args) => {
            let client = session.connect_or_launch().await?;
            if !args.json {
                print(&format!(
                    "{}\n",
                    painter.paint(Tone::Dim, "Trimming the engine disk..."),
                ));
            }
            let result = client.disk_trim().await?;
            if args.json {
                print_json(&result)?;
            } else {
                print(&render_trim(&result, painter));
            }
        }
        DiskCommand::Compact(args) => {
            let client = session.connect_or_launch().await?;
            let mut running_engine = if args.yes {
                RunningEngine::Stop
            } else {
                match confirm_compact(session, &client, painter).await? {
                    Consent::Given => RunningEngine::Stop,
                    Consent::NotNeeded => unasked(&client),
                    Consent::Refused => {
                        eprint("Not compacted.\n");
                        return Ok(());
                    }
                }
            };
            if !args.json {
                print(&format!(
                    "{}\n",
                    painter.paint(Tone::Dim, "Compacting the engine disk..."),
                ));
            }
            let result = loop {
                match client
                    .disk_compact_with(CompactParams { running_engine })
                    .await
                {
                    Err(e) if e.code() == ErrorCode::Conflict => {
                        match confirm_compact(session, &client, painter).await? {
                            Consent::Given => running_engine = RunningEngine::Stop,
                            Consent::NotNeeded => {}
                            Consent::Refused => {
                                eprint("Not compacted.\n");
                                return Ok(());
                            }
                        }
                    }
                    result => break result?,
                }
            };
            if args.json {
                print_json(&result)?;
            } else {
                print(&render_compact(&result, painter));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Consent {
    Given,
    Refused,
    /// Nothing to stop right now: the engine does not run, or the disk is sparse.
    NotNeeded,
}

/// Unasked, the compaction must not stop an engine that starts in the meantime (GH-93). A wispd
/// older than 1.6 cannot be told so.
fn unasked(client: &Client) -> RunningEngine {
    if client.server().protocol_version >= COMPACT_PARAMS_VERSION {
        RunningEngine::Keep
    } else {
        RunningEngine::Stop
    }
}

/// Only a disk that is not sparse yet stops the engine; its containers stop with it (GH-90).
async fn confirm_compact(
    session: &Session,
    client: &Client,
    painter: Painter,
) -> anyhow::Result<Consent> {
    if client.get_state().await? != EngineState::Running {
        return Ok(Consent::NotNeeded);
    }
    let report = client.disk_usage().await?;
    if report.vhdx.as_ref().is_none_or(|vhdx| vhdx.sparse) {
        return Ok(Consent::NotNeeded);
    }
    let containers = docker_api::running_containers(&session.docker_pipe).await;
    eprint(&render_compact_stop(&containers, painter));
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("compacting stops the engine; pass --yes to confirm");
    }
    eprint("Stop the engine and compact its disk? [y/N] ");
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(if is_yes(&answer) {
        Consent::Given
    } else {
        Consent::Refused
    })
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

pub fn render_compact_stop(
    containers: &Result<Vec<ContainerSummary>, DockerApiError>,
    painter: Painter,
) -> String {
    let mut out = format!(
        "{} the disk is not sparse yet, so the engine stops for the compaction and starts again afterwards.\n",
        painter.paint(Tone::Warn, "warning:"),
    );
    match containers {
        Ok(containers) if containers.is_empty() => out.push_str("No containers are running.\n"),
        Ok(containers) => {
            out.push_str("These containers stop with it:\n");
            for container in containers {
                let _ = writeln!(out, "  {} ({})", container.name(), container.image);
            }
        }
        Err(e) => {
            let _ = writeln!(
                out,
                "Cannot list the running containers ({e}); all of them stop with it.",
            );
        }
    }
    out
}

fn size(bytes: u64) -> String {
    ByteSize(bytes).to_string()
}

fn row_text(row: &UsageRow) -> String {
    format!(
        "{} ({} active), {}, {} reclaimable",
        row.total,
        row.active,
        size(row.size_bytes),
        size(row.reclaimable_bytes),
    )
}

pub fn render_usage(report: &DiskReport, painter: Painter) -> String {
    let mut table = Table::default();
    match &report.vhdx {
        Some(vhdx) => {
            table.row("Disk", vhdx.path.display().to_string());
            let mode = if vhdx.sparse { "sparse" } else { "not sparse" };
            table.row(
                "On the host",
                format!(
                    "{} allocated, file size {} ({mode})",
                    size(vhdx.allocated_bytes),
                    size(vhdx.logical_bytes),
                ),
            );
        }
        None => {
            table.row("Disk", "not installed yet");
        }
    }
    if let Some(host) = &report.host {
        table.row(
            &format!("Drive {}", host.path.display()),
            format!(
                "{} free of {}",
                size(host.free_bytes),
                size(host.total_bytes),
            ),
        );
    }
    match &report.filesystem {
        Some(fs) => {
            table.row(
                "In the engine",
                format!(
                    "{} used, {} free",
                    size(fs.used_bytes),
                    size(fs.available_bytes),
                ),
            );
        }
        None => {
            table.row("In the engine", "start the engine to see its usage");
        }
    }
    if let Some(docker) = &report.docker {
        table
            .row("Images", row_text(&docker.images))
            .row("Containers", row_text(&docker.containers))
            .row("Volumes", row_text(&docker.volumes))
            .row("Build cache", row_text(&docker.build_cache));
    }
    let mut out = table.render(painter);
    for warning in &report.warnings {
        let _ = writeln!(
            out,
            "{} {}",
            painter.paint(Tone::Warn, "warning:"),
            warning_text(warning),
        );
    }
    out
}

fn warning_text(warning: &DiskWarning) -> String {
    match warning {
        DiskWarning::LowHostSpace {
            free_bytes,
            threshold_bytes,
        } => format!(
            "only {} free on the drive (Wisp warns below {}). Remove what you do not need, e.g. `docker system prune`.",
            size(*free_bytes),
            size(*threshold_bytes),
        ),
        DiskWarning::NotSparse => {
            "the disk is not sparse, so space freed in the engine stays allocated on the host. Run `wisp disk compact`.".to_owned()
        }
        DiskWarning::Slack { bytes } => format!(
            "the disk holds {} more than the engine uses. Run `wisp disk compact`.",
            size(*bytes),
        ),
    }
}

pub fn render_trim(result: &TrimResult, painter: Painter) -> String {
    format!(
        "{} {} released; the disk now takes {} on the host.\n",
        painter.paint(Tone::Good, "Trimmed."),
        size(result.released_bytes()),
        size(result.allocated_after),
    )
}

pub fn render_compact(result: &CompactResult, painter: Painter) -> String {
    let how = match result.method {
        CompactMethod::Trim => "trimmed the sparse disk",
        CompactMethod::WslCompact => "compacted with wsl --manage --compact",
    };
    let mut out = format!(
        "{} {} released ({how}); the disk now takes {} on the host.\n",
        painter.paint(Tone::Good, "Compacted."),
        size(result.released_bytes()),
        size(result.allocated_after),
    );
    if !result.sparse {
        let _ = writeln!(
            out,
            "{} the disk is still not sparse; see `wisp logs` for why.",
            painter.paint(Tone::Warn, "warning:"),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use wisp_core::disk::{DockerUsage, FilesystemUsage, HostDrive, VhdxUsage};

    use super::*;

    const GIB: u64 = 1 << 30;

    fn report() -> DiskReport {
        let mut report = DiskReport {
            vhdx: Some(VhdxUsage {
                path: PathBuf::from(r"C:\Users\me\AppData\Local\Wisp\distro\ext4.vhdx"),
                logical_bytes: 12 * GIB,
                allocated_bytes: 3 * GIB,
                sparse: true,
            }),
            host: Some(HostDrive {
                path: PathBuf::from(r"C:\"),
                free_bytes: 4 * GIB,
                total_bytes: 500 * GIB,
            }),
            filesystem: Some(FilesystemUsage {
                total_bytes: 1 << 40,
                used_bytes: 2 * GIB + GIB / 2,
                available_bytes: 900 * GIB,
            }),
            docker: Some(DockerUsage {
                images: UsageRow {
                    total: 5,
                    active: 2,
                    size_bytes: 2 * GIB,
                    reclaimable_bytes: GIB,
                },
                ..DockerUsage::default()
            }),
            warnings: Vec::new(),
        };
        report.assess();
        report
    }

    #[test]
    fn usage_shows_host_engine_and_docker_sizes() {
        let text = render_usage(&report(), Painter::plain());
        assert!(
            text.contains("3GiB allocated, file size 12GiB (sparse)"),
            "{text}",
        );
        assert!(text.contains(r"Drive C:\"), "{text}");
        assert!(text.contains("2560MiB used, 900GiB free"), "{text}");
        assert!(
            text.contains("5 (2 active), 2GiB, 1GiB reclaimable"),
            "{text}",
        );
        assert!(
            text.contains("warning: only 4GiB free on the drive (Wisp warns below 10GiB)"),
            "{text}",
        );
    }

    #[test]
    fn a_stopped_engine_points_to_start() {
        let mut report = report();
        report.filesystem = None;
        report.docker = None;
        let text = render_usage(&report, Painter::plain());
        assert!(text.contains("start the engine to see its usage"), "{text}");
        assert!(!text.contains("Images"), "{text}");
    }

    #[test]
    fn results_name_the_released_space() {
        let trim = TrimResult {
            discarded_bytes: 1 << 40,
            elapsed_ms: 800,
            allocated_before: 3 * GIB,
            allocated_after: GIB,
        };
        assert_eq!(
            render_trim(&trim, Painter::plain()),
            "Trimmed. 2GiB released; the disk now takes 1GiB on the host.\n",
        );
        let compact = CompactResult {
            method: CompactMethod::WslCompact,
            allocated_before: 8 * GIB,
            allocated_after: GIB,
            sparse: false,
        };
        let text = render_compact(&compact, Painter::plain());
        assert!(
            text.starts_with("Compacted. 7GiB released (compacted with wsl --manage --compact)"),
        );
        assert!(text.contains("still not sparse"), "{text}");
    }

    #[test]
    fn the_compaction_stop_lists_the_containers() {
        let containers = Ok(vec![
            ContainerSummary {
                names: vec!["/web".to_owned()],
                image: "nginx".to_owned(),
            },
            ContainerSummary {
                names: vec!["/db".to_owned()],
                image: "postgres:17".to_owned(),
            },
        ]);
        let text = render_compact_stop(&containers, Painter::plain());
        assert!(
            text.starts_with("warning: the disk is not sparse yet"),
            "{text}",
        );
        assert!(
            text.ends_with("These containers stop with it:\n  web (nginx)\n  db (postgres:17)\n"),
            "{text}",
        );
        let none = render_compact_stop(&Ok(Vec::new()), Painter::plain());
        assert!(none.ends_with("No containers are running.\n"), "{none}");
        let unknown = render_compact_stop(&Err(DockerApiError::NoResponse), Painter::plain());
        assert!(unknown.contains("all of them stop"), "{unknown}");
    }

    #[test]
    fn only_yes_confirms() {
        for answer in ["y\n", "Yes\r\n", " YES "] {
            assert!(is_yes(answer), "{answer:?}");
        }
        for answer in ["", "\n", "n\n", "yep\n"] {
            assert!(!is_yes(answer), "{answer:?}");
        }
    }
}

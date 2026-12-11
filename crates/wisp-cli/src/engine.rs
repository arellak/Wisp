use std::future::Future;

use serde::Serialize;
use wisp_core::EngineState;
use wisp_ipc::{Client, ClientError, Event, Topic};

use crate::{
    cli::{ATTRIBUTION_LINE, LICENSE_LINE},
    output::{Painter, Table, Tone, print, print_json},
    session::Session,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineAction {
    Start,
    Stop,
    Restart,
}

impl EngineAction {
    fn progress(self) -> &'static str {
        match self {
            Self::Start => "Starting the engine...",
            Self::Stop => "Stopping the engine...",
            Self::Restart => "Restarting the engine...",
        }
    }
}

pub async fn run(session: &Session, action: EngineAction) -> anyhow::Result<()> {
    let painter = Painter::ansi();
    let client = match action {
        EngineAction::Stop => match session.connect().await? {
            Some(client) => client,
            None => {
                print("wispd is not running, so the engine is stopped.\n");
                return Ok(());
            }
        },
        EngineAction::Start | EngineAction::Restart => session.connect_or_launch().await?,
    };
    let before = client.get_state().await?;
    let done = match (action, &before) {
        (EngineAction::Start, EngineState::Running) => Some("The engine is already running."),
        (EngineAction::Stop, EngineState::Stopped | EngineState::NotInstalled) => {
            Some("The engine is not running.")
        }
        _ => None,
    };
    if let Some(done) = done {
        print(&format!("{done}\n"));
        return Ok(());
    }
    print(&format!(
        "{}\n",
        painter.paint(Tone::Dim, action.progress()),
    ));
    let request = async {
        match action {
            EngineAction::Start => client.start_engine().await,
            EngineAction::Stop => client.stop_engine().await,
            EngineAction::Restart => client.restart_engine().await,
        }
    };
    with_progress(&client, request, |state| {
        print(&format!(
            "  {}\n",
            painter.paint(Tone::Dim, &state.to_string()),
        ));
    })
    .await?;
    let after = client.get_state().await?;
    print(&format!("{}\n", final_line(&after, painter)));
    match after {
        EngineState::Failed { code, message } => {
            Err(ClientError::Remote(wisp_ipc::ErrorPayload::new(code, message)).into())
        }
        _ => Ok(()),
    }
}

/// Runs `request` while printing the engine states wispd publishes meanwhile.
async fn with_progress<T>(
    client: &Client,
    request: impl Future<Output = Result<T, ClientError>>,
    mut show: impl FnMut(&EngineState),
) -> Result<T, ClientError> {
    let mut states = client.subscribe(Topic::EngineState).await.ok();
    tokio::pin!(request);
    loop {
        let Some(subscription) = states.as_mut() else {
            return request.await;
        };
        tokio::select! {
            result = &mut request => return result,
            event = subscription.recv() => match event {
                Some(Event::EngineState(state)) => show(&state),
                Some(_) => {}
                None => states = None,
            },
        }
    }
}

pub fn final_line(state: &EngineState, painter: Painter) -> String {
    match state {
        EngineState::Running => painter.paint(Tone::Good, "The engine is running."),
        EngineState::Stopped => painter.paint(Tone::Good, "The engine is stopped."),
        EngineState::Failed { .. } => painter.paint(Tone::Bad, "The engine failed."),
        other => format!("The engine is {other}."),
    }
}

pub async fn shutdown(session: &Session) -> anyhow::Result<()> {
    let Some(client) = session.connect().await? else {
        print("wispd is not running.\n");
        return Ok(());
    };
    print(&format!(
        "{}\n",
        Painter::ansi().paint(Tone::Dim, "Stopping the engine and wispd..."),
    ));
    client.shutdown().await?;
    print("wispd is shutting down.\n");
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionReport {
    pub version: String,
    pub license: String,
    pub attribution: String,
    pub wispd: Option<String>,
    pub protocol_version: String,
}

pub async fn version(session: &Session, json: bool) -> anyhow::Result<()> {
    let wispd = match session.connect().await {
        Ok(Some(client)) => Some(client.server().server.version.clone()),
        _ => None,
    };
    let report = VersionReport {
        version: wisp_core::VERSION.to_owned(),
        license: LICENSE_LINE.to_owned(),
        attribution: ATTRIBUTION_LINE.to_owned(),
        wispd,
        protocol_version: wisp_ipc::PROTOCOL_VERSION.to_string(),
    };
    if json {
        return print_json(&report);
    }
    print(&render_version(&report, Painter::ansi()));
    Ok(())
}

pub fn render_version(report: &VersionReport, painter: Painter) -> String {
    let mut table = Table::default();
    table.row("wisp", report.version.clone());
    table.row(
        "wispd",
        report
            .wispd
            .clone()
            .unwrap_or_else(|| painter.paint(Tone::Dim, "not running")),
    );
    table.row("protocol", report.protocol_version.clone());
    format!(
        "{}{}\n{}\n",
        table.render(painter),
        report.license,
        report.attribution,
    )
}

#[cfg(test)]
mod tests {
    use wisp_core::ErrorCode;

    use super::*;

    #[test]
    fn final_lines_name_the_state() {
        assert_eq!(
            final_line(&EngineState::Running, Painter::plain()),
            "The engine is running.",
        );
        assert_eq!(
            final_line(&EngineState::Starting, Painter::plain()),
            "The engine is starting.",
        );
        assert_eq!(
            final_line(
                &EngineState::Failed {
                    code: ErrorCode::EngineFailed,
                    message: "x".to_owned(),
                },
                Painter::plain(),
            ),
            "The engine failed.",
        );
    }

    #[test]
    fn version_output_carries_license_and_attribution() {
        let report = VersionReport {
            version: "0.1.0".to_owned(),
            license: LICENSE_LINE.to_owned(),
            attribution: ATTRIBUTION_LINE.to_owned(),
            wispd: None,
            protocol_version: "1.0".to_owned(),
        };
        assert_eq!(
            render_version(&report, Painter::plain()),
            "wisp      0.1.0\nwispd     not running\nprotocol  1.0\n\
             Licensed under GPL-3.0-or-later\n\
             Based on Wisp by arellak (https://github.com/arellak/Wisp)\n",
        );
    }
}

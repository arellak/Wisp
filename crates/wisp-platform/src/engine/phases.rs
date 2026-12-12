//! One log line per engine start that says where its time went (GH-158, GH-168).

use std::{fmt, time::Duration};

use tokio::time::Instant;

use super::LinkTimings;

#[derive(Debug, Clone, Copy)]
pub(super) struct StartPhases {
    began: Instant,
    launched: Option<Instant>,
    connected: Option<Instant>,
    link: Option<LinkTimings>,
    running: Option<Instant>,
}

impl StartPhases {
    pub(super) fn begin() -> Self {
        Self {
            began: Instant::now(),
            launched: None,
            connected: None,
            link: None,
            running: None,
        }
    }

    pub(super) fn launched(&mut self) {
        self.launched = Some(Instant::now());
    }

    pub(super) fn connected(&mut self) {
        self.connected = Some(Instant::now());
    }

    pub(super) fn running(&mut self, link: Option<LinkTimings>) {
        self.link = link;
        self.running = Some(Instant::now());
    }

    fn since(&self, at: Instant) -> u128 {
        at.saturating_duration_since(self.began).as_millis()
    }

    /// The agent counts from its receipt of `config`, which wispd sends just before the
    /// handshake ends.
    fn agent(&self, ms: impl Fn(&wisp_agent_proto::StartTimings) -> u64) -> Option<Instant> {
        let connected = self.connected?;
        let agent = self.link?.agent?;
        Some(connected + Duration::from_millis(ms(&agent)))
    }
}

impl fmt::Display for StartPhases {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let phases = [
            ("launched", self.launched),
            ("agent connected", self.connected),
            ("containerd spawned", self.agent(|a| a.prepared_ms)),
            ("containerd ready", self.agent(|a| a.containerd_ms)),
            ("dockerd ready", self.agent(|a| a.dockerd_ms)),
            ("agent ready", self.link.map(|link| link.ready_at)),
            ("transport ready", self.running),
        ];
        match self.running {
            Some(running) => write!(f, "engine started in {} ms (", self.since(running))?,
            None => f.write_str("engine start (")?,
        }
        let mut first = true;
        for (name, at) in phases {
            if let Some(at) = at {
                if !first {
                    f.write_str(", ")?;
                }
                first = false;
                write!(f, "{name} {}", self.since(at))?;
            }
        }
        f.write_str(" ms after the start began)")
    }
}

#[cfg(test)]
mod tests {
    use wisp_agent_proto::StartTimings;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn names_each_phase_after_the_start() {
        let mut phases = StartPhases::begin();
        tokio::time::advance(Duration::from_millis(5)).await;
        phases.launched();
        tokio::time::advance(Duration::from_millis(595)).await;
        phases.connected();
        tokio::time::advance(Duration::from_millis(1000)).await;
        let ready_at = Instant::now();
        tokio::time::advance(Duration::from_millis(3)).await;
        phases.running(Some(LinkTimings {
            ready_at,
            agent: Some(StartTimings {
                prepared_ms: 20,
                containerd_ms: 230,
                dockerd_ms: 990,
            }),
        }));
        assert_eq!(
            phases.to_string(),
            "engine started in 1603 ms (launched 5, agent connected 600, containerd spawned \
             620, containerd ready 830, dockerd ready 1590, agent ready 1600, transport ready \
             1603 ms after the start began)",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn leaves_out_what_an_old_agent_does_not_report() {
        let mut phases = StartPhases::begin();
        phases.launched();
        tokio::time::advance(Duration::from_millis(400)).await;
        phases.connected();
        phases.running(Some(LinkTimings {
            ready_at: Instant::now(),
            agent: None,
        }));
        assert_eq!(
            phases.to_string(),
            "engine started in 400 ms (launched 0, agent connected 400, agent ready 400, \
             transport ready 400 ms after the start began)",
        );
    }
}

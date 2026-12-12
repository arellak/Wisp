mod failure;
pub mod flow;

use std::collections::HashMap;

pub use failure::PullFailure;

use crate::{services::docker::control::PullMessage, state::resources::format::human_size};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullPhase {
    /// Waiting for the engine, which the pull started.
    Starting,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullLine {
    pub id: Option<String>,
    pub status: String,
    pub progress: String,
    pub fraction: Option<f32>,
}

impl PullLine {
    /// The line as `docker pull` prints it on a terminal, without the progress bar.
    pub fn text(&self) -> String {
        let mut text = match &self.id {
            Some(id) => format!("{id}: {}", self.status),
            None => self.status.clone(),
        };
        if !self.progress.is_empty() {
            text.push(' ');
            text.push_str(&self.progress);
        }
        text
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullView {
    pub reference: String,
    pub phase: PullPhase,
    pub message: String,
    pub failure: Option<PullFailure>,
    pub overall: Option<Overall>,
    pub lines: Vec<PullLine>,
}

impl PullView {
    pub fn new(reference: &str, phase: PullPhase) -> Self {
        Self {
            reference: reference.to_owned(),
            phase,
            message: String::new(),
            failure: None,
            overall: None,
            lines: Vec::new(),
        }
    }
}

/// The progress of all layers together.
#[derive(Debug, Clone, PartialEq)]
pub struct Overall {
    pub fraction: f32,
    pub summary: String,
}

/// How far a layer is: downloading counts for most of the work, extracting for the rest.
const DOWNLOAD_SHARE: f32 = 0.8;

fn layer_progress(line: &PullLine) -> Option<f32> {
    line.id.as_ref()?;
    let fraction = line.fraction.unwrap_or_default();
    Some(match line.status.as_str() {
        "Pulling fs layer" | "Waiting" => 0.0,
        "Downloading" => DOWNLOAD_SHARE * fraction,
        "Verifying Checksum" | "Download complete" => DOWNLOAD_SHARE,
        "Extracting" => DOWNLOAD_SHARE + (1.0 - DOWNLOAD_SHARE) * fraction,
        "Pull complete" | "Already exists" => 1.0,
        status if status.starts_with("Retrying") => 0.0,
        _ => return None,
    })
}

/// The state of one pull, folded from the `/images/create` stream the way the docker CLI renders
/// it on a terminal (`jsonmessage.DisplayJSONMessagesStream`): one line per ID, updated in place,
/// and one line per message without an ID.
#[derive(Debug, Clone)]
pub struct PullProgress {
    reference: String,
    phase: PullPhase,
    message: String,
    failure: Option<PullFailure>,
    lines: Vec<PullLine>,
    /// The compressed size of each layer, remembered after its download line is replaced.
    sizes: HashMap<String, i64>,
}

impl PullProgress {
    pub fn new(reference: &str) -> Self {
        Self {
            reference: reference.to_owned(),
            phase: PullPhase::Running,
            message: String::new(),
            failure: None,
            lines: Vec::new(),
            sizes: HashMap::new(),
        }
    }

    pub fn apply(&mut self, message: PullMessage) {
        if let (Some(id), Some(total), "Downloading") =
            (&message.id, message.total, message.status.as_str())
            && total > 0
        {
            self.sizes.insert(id.clone(), total);
        }
        let line = PullLine {
            progress: progress_text(message.current, message.total),
            fraction: fraction(message.current, message.total),
            id: message.id,
            status: message.status,
        };
        let existing = line
            .id
            .as_ref()
            .and_then(|id| self.lines.iter_mut().find(|l| l.id.as_ref() == Some(id)));
        match existing {
            Some(existing) => *existing = line,
            None => self.lines.push(line),
        }
    }

    pub fn finish(&mut self) {
        self.phase = PullPhase::Done;
        self.message = self.reference.clone();
    }

    pub fn fail(&mut self, message: String) {
        self.failure = Some(PullFailure::classify(&message));
        self.phase = PullPhase::Failed;
        self.message = message;
    }

    pub fn fail_with(&mut self, failure: PullFailure, message: String) {
        self.failure = Some(failure);
        self.phase = PullPhase::Failed;
        self.message = message;
    }

    pub fn cancel(&mut self) {
        self.phase = PullPhase::Cancelled;
        self.message = "The pull was cancelled.".to_owned();
    }

    pub fn phase(&self) -> PullPhase {
        self.phase
    }

    pub fn view(&self) -> PullView {
        PullView {
            reference: self.reference.clone(),
            phase: self.phase,
            message: self.message.clone(),
            failure: self.failure,
            overall: self.overall(),
            lines: self.lines.clone(),
        }
    }

    pub fn overall(&self) -> Option<Overall> {
        let layers: Vec<(&PullLine, f32)> = self
            .lines
            .iter()
            .filter_map(|line| layer_progress(line).map(|progress| (line, progress)))
            .collect();
        if layers.is_empty() {
            return None;
        }
        let done = layers
            .iter()
            .filter(|(line, _)| matches!(line.status.as_str(), "Pull complete" | "Already exists"))
            .count();
        let fraction =
            layers.iter().map(|(_, progress)| progress).sum::<f32>() / layers.len() as f32;
        let (mut downloaded, mut total) = (0, 0);
        for (line, progress) in &layers {
            let Some(size) = line.id.as_ref().and_then(|id| self.sizes.get(id)) else {
                continue;
            };
            total += size;
            downloaded += if line.status == "Downloading" {
                (*size as f32 * progress / DOWNLOAD_SHARE) as i64
            } else if *progress >= DOWNLOAD_SHARE {
                *size
            } else {
                0
            };
        }
        let plural = if layers.len() == 1 { "" } else { "s" };
        let mut summary = format!("{done} of {} layer{plural} done", layers.len());
        if total > 0 {
            summary.push_str(&format!(
                ", {} of {} downloaded",
                human_size(downloaded.min(total)),
                human_size(total),
            ));
        }
        Some(Overall { fraction, summary })
    }

    pub fn text(&self) -> Vec<String> {
        self.lines.iter().map(PullLine::text).collect()
    }
}

/// `JSONProgress.String()` from docker/docker `pkg/jsonmessage`, without the bar and time left.
fn progress_text(current: Option<i64>, total: Option<i64>) -> String {
    let current = current.unwrap_or_default();
    let total = total.unwrap_or_default();
    if current <= 0 && total <= 0 {
        return String::new();
    }
    if total <= 0 {
        return human_size(current);
    }
    format!("{}/{}", human_size(current), human_size(total))
}

fn fraction(current: Option<i64>, total: Option<i64>) -> Option<f32> {
    let total = total.filter(|total| *total > 0)?;
    let current = current.unwrap_or_default().clamp(0, total);
    Some((current as f64 / total as f64) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: Option<&str>, status: &str, progress: Option<(i64, i64)>) -> PullMessage {
        PullMessage {
            id: id.map(ToOwned::to_owned),
            status: status.to_owned(),
            current: progress.map(|(current, _)| current),
            total: progress.map(|(_, total)| total),
        }
    }

    #[test]
    fn folds_the_stream_like_the_docker_cli() {
        let mut pull = PullProgress::new("alpine:3.20");
        let stream = [
            message(Some("3.20"), "Pulling from library/alpine", None),
            message(Some("a258b2a6b59a"), "Pulling fs layer", None),
            message(Some("b1c2d3e4f5a6"), "Pulling fs layer", None),
            message(
                Some("a258b2a6b59a"),
                "Downloading",
                Some((1_048_576, 3_623_807)),
            ),
            message(Some("b1c2d3e4f5a6"), "Already exists", None),
        ];
        for m in stream {
            pull.apply(m);
        }
        assert_eq!(
            pull.text(),
            [
                "3.20: Pulling from library/alpine",
                "a258b2a6b59a: Downloading 1.049MB/3.624MB",
                "b1c2d3e4f5a6: Already exists",
            ],
        );
        assert_eq!(
            pull.view().lines[1].fraction,
            Some(1_048_576.0 / 3_623_807.0),
        );

        for m in [
            message(Some("a258b2a6b59a"), "Verifying Checksum", None),
            message(Some("a258b2a6b59a"), "Download complete", None),
            message(
                Some("a258b2a6b59a"),
                "Extracting",
                Some((3_623_807, 3_623_807)),
            ),
            message(Some("a258b2a6b59a"), "Pull complete", None),
            message(
                None,
                "Digest: sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
                None,
            ),
            message(None, "Status: Downloaded newer image for alpine:3.20", None),
        ] {
            pull.apply(m);
        }
        pull.finish();
        assert_eq!(
            pull.text(),
            [
                "3.20: Pulling from library/alpine",
                "a258b2a6b59a: Pull complete",
                "b1c2d3e4f5a6: Already exists",
                "Digest: sha256:beefdbd8a1da6d2915566fde36db9db0b524eb737fc57cd1367effd16dc0d06d",
                "Status: Downloaded newer image for alpine:3.20",
            ],
        );
        assert_eq!(pull.phase(), PullPhase::Done);
        assert_eq!(pull.view().message, "alpine:3.20");
    }

    #[test]
    fn overall_progress_weighs_download_and_extraction() {
        let mut pull = PullProgress::new("app:1");
        assert_eq!(pull.overall(), None);
        for m in [
            message(Some("1"), "Pulling from acme/app", None),
            message(Some("aaaa"), "Already exists", None),
            message(Some("bbbb"), "Downloading", Some((500_000, 1_000_000))),
            message(Some("cccc"), "Waiting", None),
            message(None, "Digest: sha256:00", None),
        ] {
            pull.apply(m);
        }
        let overall = pull.overall().unwrap();
        assert!(
            (overall.fraction - (1.0 + 0.4) / 3.0).abs() < 1e-6,
            "{overall:?}",
        );
        assert_eq!(
            overall.summary,
            "1 of 3 layers done, 500kB of 1MB downloaded",
        );

        pull.apply(message(
            Some("bbbb"),
            "Extracting",
            Some((1_000_000, 1_000_000)),
        ));
        pull.apply(message(Some("cccc"), "Pull complete", None));
        let overall = pull.overall().unwrap();
        assert!((overall.fraction - 1.0).abs() < 1e-5, "{overall:?}");
        assert_eq!(overall.summary, "2 of 3 layers done, 1MB of 1MB downloaded");
        pull.apply(message(Some("bbbb"), "Pull complete", None));
        assert_eq!(
            pull.view().overall.unwrap().summary,
            "3 of 3 layers done, 1MB of 1MB downloaded",
        );
    }

    #[test]
    fn a_failure_is_sorted_for_the_dialog() {
        let mut pull = PullProgress::new("nosuch/thing:latest");
        pull.fail("pull access denied for nosuch/thing".to_owned());
        let view = pull.view();
        assert_eq!(view.phase, PullPhase::Failed);
        assert_eq!(view.failure, Some(PullFailure::Denied));
        assert_eq!(view.message, "pull access denied for nosuch/thing");
    }

    #[test]
    fn progress_without_a_total_shows_the_current_size() {
        assert_eq!(progress_text(Some(2_500_000), None), "2.5MB");
        assert_eq!(progress_text(Some(0), Some(0)), "");
        assert_eq!(fraction(Some(5), Some(0)), None);
        assert_eq!(fraction(Some(15), Some(10)), Some(1.0));
    }
}

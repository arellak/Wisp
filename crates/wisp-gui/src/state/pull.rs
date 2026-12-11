use crate::{services::docker::control::PullMessage, state::resources::format::human_size};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullPhase {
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
    pub lines: Vec<PullLine>,
}

/// The state of one pull, folded from the `/images/create` stream the way the docker CLI renders
/// it on a terminal (`jsonmessage.DisplayJSONMessagesStream`): one line per ID, updated in place,
/// and one line per message without an ID.
#[derive(Debug, Clone)]
pub struct PullProgress {
    reference: String,
    phase: PullPhase,
    message: String,
    lines: Vec<PullLine>,
}

impl PullProgress {
    pub fn new(reference: &str) -> Self {
        Self {
            reference: reference.to_owned(),
            phase: PullPhase::Running,
            message: String::new(),
            lines: Vec::new(),
        }
    }

    pub fn apply(&mut self, message: PullMessage) {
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
            lines: self.lines.clone(),
        }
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
    fn progress_without_a_total_shows_the_current_size() {
        assert_eq!(progress_text(Some(2_500_000), None), "2.5MB");
        assert_eq!(progress_text(Some(0), Some(0)), "");
        assert_eq!(fraction(Some(5), Some(0)), None);
        assert_eq!(fraction(Some(15), Some(10)), Some(1.0));
    }
}

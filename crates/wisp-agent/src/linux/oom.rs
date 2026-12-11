use std::{fs, io};

/// `target` is a PID or `self`.
pub fn set_score_adj(target: &str, score: i32) -> io::Result<()> {
    fs::write(format!("/proc/{target}/oom_score_adj"), score.to_string())
}

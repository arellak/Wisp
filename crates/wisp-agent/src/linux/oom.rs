use std::{fs, io};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OomTarget {
    Current,
    Pid(u32),
}

pub fn set_score_adj(target: OomTarget, score: i32) -> io::Result<()> {
    let path = match target {
        OomTarget::Current => "/proc/self/oom_score_adj".to_owned(),
        OomTarget::Pid(pid) => format!("/proc/{pid}/oom_score_adj"),
    };
    fs::write(path, score.to_string())
}

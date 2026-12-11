mod transform;

use std::process::Command;

use anyhow::Context;
use serde::Deserialize;

use crate::util::{output, workspace_root};
use transform::{Issue, Milestone, sync_body};

#[derive(clap::Args)]
pub struct SyncArgs {
    /// Print the diff without updating the issue
    #[arg(long)]
    dry_run: bool,
    #[arg(long, default_value = "arellak/Wisp")]
    repo: String,
    #[arg(long, default_value_t = 1)]
    roadmap: u64,
}

#[derive(Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Deserialize)]
struct GhMilestoneRef {
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssue {
    number: u64,
    title: String,
    state: String,
    #[serde(default)]
    state_reason: Option<String>,
    labels: Vec<GhLabel>,
    milestone: Option<GhMilestoneRef>,
}

#[derive(Deserialize)]
struct GhMilestone {
    number: u64,
    title: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct GhBody {
    body: String,
}

fn gh(args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = Command::new("gh");
    cmd.args(args).current_dir(workspace_root());
    output(cmd).context("gh failed (is the GitHub CLI installed and logged in?)")
}

pub fn run(args: SyncArgs) -> anyhow::Result<()> {
    let repo = args.repo.as_str();
    let issues: Vec<GhIssue> = serde_json::from_str(&gh(&[
        "issue",
        "list",
        "-R",
        repo,
        "--state",
        "all",
        "--limit",
        "2000",
        "--json",
        "number,title,state,stateReason,labels,milestone",
    ])?)?;
    let milestones: Vec<GhMilestone> = serde_json::from_str(&gh(&[
        "api",
        &format!("repos/{repo}/milestones?state=all&per_page=100"),
    ])?)?;
    let roadmap = args.roadmap.to_string();
    let current: GhBody = serde_json::from_str(&gh(&[
        "issue", "view", &roadmap, "-R", repo, "--json", "body",
    ])?)?;

    let issues: Vec<Issue> = issues
        .into_iter()
        .map(|i| Issue {
            number: i.number,
            title: i.title,
            closed: i.state.eq_ignore_ascii_case("closed"),
            not_planned: i
                .state_reason
                .is_some_and(|r| r.eq_ignore_ascii_case("not_planned")),
            labels: i.labels.into_iter().map(|l| l.name).collect(),
            milestone: i.milestone.map(|m| m.title),
        })
        .collect();
    let milestones: Vec<Milestone> = milestones
        .into_iter()
        .map(|m| Milestone {
            number: m.number,
            title: m.title,
            description: m.description.unwrap_or_default(),
        })
        .collect();

    let current_body = current.body.replace("\r\n", "\n");
    let next = sync_body(&current_body, args.roadmap, &issues, &milestones)?;
    if next == current_body {
        println!("roadmap #{} is up to date", args.roadmap);
        return Ok(());
    }
    let diff = similar::TextDiff::from_lines(&current_body, &next);
    print!(
        "{}",
        diff.unified_diff()
            .context_radius(1)
            .header("roadmap (GitHub)", "roadmap (synced)"),
    );
    if args.dry_run {
        println!("dry run: issue not updated");
        return Ok(());
    }
    let tmp = std::env::temp_dir().join(format!("wisp-roadmap-{}.md", std::process::id()));
    std::fs::write(&tmp, &next)?;
    let path = tmp.to_string_lossy().into_owned();
    let result = gh(&["issue", "edit", &roadmap, "-R", repo, "--body-file", &path]);
    let _ = std::fs::remove_file(&tmp);
    result?;
    println!("roadmap #{} updated", args.roadmap);
    Ok(())
}

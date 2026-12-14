//! Release versions from the commit messages since the last `vX.Y.Z` tag (GH-294). The rules are
//! described in AGENTS.md; 1.0.0 is never computed and needs the owner's approval.

use std::{fs, process::Command};

use anyhow::{Context, bail, ensure};
use clap::Args;
use wisp_update::Version;

use crate::util::{output, run_status, workspace_root};

#[derive(Args)]
pub struct BumpArgs {
    /// Print the next version and the changelog section without changing anything
    #[arg(long)]
    dry_run: bool,
    /// Release this version instead of the computed one
    #[arg(long)]
    set: Option<Version>,
    /// Confirms the owner approved a release of 1.0.0 or later
    #[arg(long)]
    owner_approved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Bump {
    None,
    Patch,
    Minor,
    Major,
}

#[derive(Debug, PartialEq, Eq)]
struct Commit {
    kind: String,
    breaking: bool,
    summary: String,
    issues: Vec<u32>,
}

impl Commit {
    fn parse(subject: &str, body: &str) -> Self {
        let (head, summary) = subject.split_once(": ").unwrap_or(("", subject));
        let breaking = head.ends_with('!') || body.contains("BREAKING CHANGE:");
        let kind = head
            .trim_end_matches('!')
            .split('(')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let issues = body
            .lines()
            .filter_map(|line| line.trim().strip_prefix("Fixes #"))
            .filter_map(|n| n.trim().parse().ok())
            .collect();
        Self {
            kind,
            breaking,
            summary: summary.trim().to_owned(),
            issues,
        }
    }

    fn bump(&self) -> Bump {
        if self.breaking {
            return Bump::Major;
        }
        match self.kind.as_str() {
            "feat" => Bump::Minor,
            "fix" | "perf" => Bump::Patch,
            _ => Bump::None,
        }
    }
}

/// Below 1.0.0 a breaking change raises the minor version, so 1.0.0 is never reached here.
fn next(current: &Version, bump: Bump) -> Option<Version> {
    let pre_one = current.major == 0;
    let version = match bump {
        Bump::None => return None,
        Bump::Major if !pre_one => Version::new(current.major + 1, 0, 0),
        Bump::Major | Bump::Minor => Version::new(current.major, current.minor + 1, 0),
        Bump::Patch => Version::new(current.major, current.minor, current.patch + 1),
    };
    Some(version)
}

fn check_target(current: &Version, target: &Version, owner_approved: bool) -> anyhow::Result<()> {
    ensure!(
        target > current,
        "{target} is not newer than the current {current}",
    );
    if target.major >= 1 && current.major == 0 {
        ensure!(
            owner_approved,
            "{target} needs the owner's explicit approval: pass --owner-approved only after they gave it",
        );
    }
    Ok(())
}

type Group = fn(&Commit) -> bool;

fn changelog(version: &Version, date: &str, commits: &[Commit]) -> String {
    let mut out = format!("## {version} ({date})\n");
    let groups: [(&str, Group); 4] = [
        ("Breaking changes", |c| c.breaking),
        ("Features", |c| !c.breaking && c.kind == "feat"),
        ("Fixes", |c| !c.breaking && c.kind == "fix"),
        ("Performance", |c| !c.breaking && c.kind == "perf"),
    ];
    for (title, wanted) in groups {
        let entries: Vec<_> = commits.iter().filter(|c| wanted(c)).collect();
        if entries.is_empty() {
            continue;
        }
        out.push_str(&format!("\n### {title}\n\n"));
        for commit in entries {
            out.push_str(&format!("- {}", commit.summary));
            if !commit.issues.is_empty() {
                let refs: Vec<_> = commit.issues.iter().map(|n| format!("#{n}")).collect();
                out.push_str(&format!(" ({})", refs.join(", ")));
            }
            out.push('\n');
        }
    }
    out
}

fn set_workspace_version(manifest: &str, version: &Version) -> anyhow::Result<String> {
    let start = manifest
        .find("[workspace.package]")
        .context("Cargo.toml has no [workspace.package]")?;
    let offset = manifest[start..]
        .find("\nversion = \"")
        .context("[workspace.package] has no version")?;
    let value = start + offset + "\nversion = \"".len();
    let end = value
        + manifest[value..]
            .find('"')
            .context("unterminated version")?;
    Ok(format!(
        "{}{version}{}",
        &manifest[..value],
        &manifest[end..],
    ))
}

fn git(args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace_root()).args(args);
    cmd
}

fn last_tag() -> Option<String> {
    output(git(&[
        "describe",
        "--tags",
        "--abbrev=0",
        "--match",
        "v[0-9]*",
    ]))
    .ok()
    .map(|tag| tag.trim().to_owned())
    .filter(|tag| !tag.is_empty())
}

fn commits_since(tag: Option<&str>) -> anyhow::Result<Vec<Commit>> {
    let range = tag.map_or_else(|| "HEAD".to_owned(), |tag| format!("{tag}..HEAD"));
    let log = output(git(&["log", "--format=%s%x1f%b%x1e", "--reverse", &range]))?;
    Ok(log
        .split('\u{1e}')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (subject, body) = entry.split_once('\u{1f}').unwrap_or((entry, ""));
            Commit::parse(subject, body)
        })
        .collect())
}

pub fn run(args: BumpArgs) -> anyhow::Result<()> {
    let root = workspace_root();
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let tag = last_tag();
    let commits = commits_since(tag.as_deref())?;
    let computed = commits
        .iter()
        .map(Commit::bump)
        .max()
        .and_then(|bump| next(&current, bump));
    let target = match (args.set, computed) {
        (Some(set), _) => set,
        (None, Some(version)) => version,
        (None, None) => {
            println!(
                "no release: no feat, fix, perf or breaking commit since {}",
                tag.as_deref().unwrap_or("the start"),
            );
            return Ok(());
        }
    };
    check_target(&current, &target, args.owner_approved)?;
    let date = output(git(&["log", "-1", "--format=%cs"]))?
        .trim()
        .to_owned();
    let section = changelog(&target, &date, &commits);
    println!(
        "{current} -> {target} ({} commits since {})\n\n{section}",
        commits.len(),
        tag.as_deref().unwrap_or("the start"),
    );
    if args.dry_run {
        return Ok(());
    }
    ensure!(
        output(git(&["status", "--porcelain"]))?.trim().is_empty(),
        "commit or stash your changes first",
    );

    let manifest_path = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    fs::write(&manifest_path, set_workspace_version(&manifest, &target)?)?;
    let mut lock = crate::util::cargo();
    lock.current_dir(&root)
        .args(["update", "--workspace", "--offline"]);
    if !run_status(lock)? {
        bail!("cargo update --workspace failed");
    }
    let changelog_path = root.join("CHANGELOG.md");
    let previous = fs::read_to_string(&changelog_path).unwrap_or_default();
    let rest = previous.strip_prefix(CHANGELOG_HEADER).unwrap_or(&previous);
    fs::write(
        &changelog_path,
        format!("{CHANGELOG_HEADER}{section}\n{rest}"),
    )?;

    let tag_name = format!("v{target}");
    let message = format!("chore(release): {tag_name}\n\nRefs GH-294");
    for args in [
        vec!["add", "Cargo.toml", "Cargo.lock", "CHANGELOG.md"],
        vec!["commit", "-q", "-m", &message],
        vec!["tag", "-a", &tag_name, "-m", &format!("Wisp {target}")],
    ] {
        if !run_status(git(&args))? {
            bail!("git {} failed", args.join(" "));
        }
    }
    println!("released {tag_name}; push with `git push --follow-tags`");
    Ok(())
}

const CHANGELOG_HEADER: &str =
    "# Changelog\n\nVersions follow the rules in AGENTS.md (GH-294).\n\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn commit_types_choose_the_bump() {
        assert_eq!(
            Commit::parse("feat(gui): new table", "").bump(),
            Bump::Minor,
        );
        assert_eq!(Commit::parse("fix: crash", "").bump(), Bump::Patch);
        assert_eq!(
            Commit::parse("perf(platform): faster", "").bump(),
            Bump::Patch,
        );
        assert_eq!(Commit::parse("docs: guide", "").bump(), Bump::None);
        assert_eq!(Commit::parse("Merge branch x", "").bump(), Bump::None);
        assert_eq!(Commit::parse("feat!: new protocol", "").bump(), Bump::Major);
        assert_eq!(
            Commit::parse("fix: x", "text\n\nBREAKING CHANGE: the pipe moved").bump(),
            Bump::Major,
        );
    }

    #[test]
    fn below_one_a_breaking_change_raises_the_minor_version() {
        assert_eq!(next(&v("0.1.0"), Bump::Major), Some(v("0.2.0")));
        assert_eq!(next(&v("0.9.3"), Bump::Major), Some(v("0.10.0")));
        assert_eq!(next(&v("0.1.0"), Bump::Minor), Some(v("0.2.0")));
        assert_eq!(next(&v("0.2.0"), Bump::Patch), Some(v("0.2.1")));
        assert_eq!(next(&v("0.2.0"), Bump::None), None);
        assert_eq!(next(&v("1.4.2"), Bump::Major), Some(v("2.0.0")));
    }

    #[test]
    fn one_point_zero_needs_the_owners_approval() {
        assert!(check_target(&v("0.9.0"), &v("1.0.0"), false).is_err());
        assert!(check_target(&v("0.9.0"), &v("1.0.0"), true).is_ok());
        assert!(check_target(&v("0.2.0"), &v("0.2.0"), true).is_err());
        assert!(check_target(&v("0.2.0"), &v("0.1.9"), false).is_err());
        assert!(check_target(&v("1.0.0"), &v("2.0.0"), false).is_ok());
    }

    #[test]
    fn the_changelog_groups_commits_and_names_their_issues() {
        let commits = [
            Commit::parse("fix(gui): show the logo", "Fixes #285"),
            Commit::parse("feat(gui): context menus", "Fixes #300\nFixes #301"),
            Commit::parse("docs: guide", ""),
            Commit::parse("perf: faster start", "Fixes #291"),
        ];
        assert_eq!(
            changelog(&v("0.2.0"), "2026-12-14", &commits),
            "## 0.2.0 (2026-12-14)\n\n### Features\n\n- context menus (#300, #301)\n\n\
             ### Fixes\n\n- show the logo (#285)\n\n### Performance\n\n- faster start (#291)\n",
        );
    }

    #[test]
    fn only_the_workspace_version_changes() {
        let manifest = "[package]\nversion = \"9.9.9\"\n\n[workspace.package]\nedition = \"2024\"\nversion = \"0.1.0\"\n";
        assert_eq!(
            set_workspace_version(manifest, &v("0.2.0")).unwrap(),
            "[package]\nversion = \"9.9.9\"\n\n[workspace.package]\nedition = \"2024\"\nversion = \"0.2.0\"\n",
        );
    }
}

use std::collections::HashMap;

pub const SECTION_HEADING: &str = "## Issues per milestone";
pub const FOOTER_MARKER: &str = "\n---\n";
const NEXT_SECTION: &str = "\n## ";
pub const TITLE_MARKER: &str = "<!--/title-->";
const NOT_PLANNED: &str = " (not planned)";
const UNSCHEDULED: &str = "Unscheduled";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub closed: bool,
    pub not_planned: bool,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Milestone {
    pub number: u64,
    pub title: String,
    pub description: String,
}

const GROUPS: [(&str, &str); 4] = [
    ("Decisions", "type:decision"),
    ("Questions", "type:question"),
    ("Problems", "type:problem"),
    ("Research", "type:research"),
];

#[derive(Debug, PartialEq, Eq)]
pub enum TransformError {
    MissingSection,
}

impl std::fmt::Display for TransformError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingSection => write!(f, "roadmap body has no '{SECTION_HEADING}' section"),
        }
    }
}

impl std::error::Error for TransformError {}

pub fn sync_body(
    body: &str,
    roadmap_number: u64,
    issues: &[Issue],
    milestones: &[Milestone],
) -> Result<String, TransformError> {
    let body = body.replace("\r\n", "\n");
    let start = body
        .find(SECTION_HEADING)
        .ok_or(TransformError::MissingSection)?;
    let section_start = body[start..]
        .find('\n')
        .map(|i| start + i + 1)
        .unwrap_or(body.len());
    let section_end = [FOOTER_MARKER, NEXT_SECTION]
        .iter()
        .filter_map(|marker| body[section_start..].find(marker))
        .min()
        .map(|i| section_start + i)
        .unwrap_or(body.len());
    let notes = parse_notes(&body[section_start..section_end]);
    let section = render(roadmap_number, issues, milestones, &notes);
    let mut out = String::with_capacity(body.len());
    out.push_str(&body[..section_start]);
    out.push_str(&section);
    out.push_str(&body[section_end..]);
    Ok(out)
}

fn parse_notes(section: &str) -> HashMap<u64, String> {
    let mut notes = HashMap::new();
    for line in section.lines() {
        let Some(rest) = line
            .strip_prefix("- [ ] #")
            .or_else(|| line.strip_prefix("- [x] #"))
        else {
            continue;
        };
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let Ok(number) = digits.parse::<u64>() else {
            continue;
        };
        if let Some(idx) = line.find(TITLE_MARKER) {
            let note = line[idx + TITLE_MARKER.len()..].replace(NOT_PLANNED, "");
            if !note.trim().is_empty() {
                notes.insert(number, note);
            }
        }
    }
    notes
}

fn render(
    roadmap_number: u64,
    issues: &[Issue],
    milestones: &[Milestone],
    notes: &HashMap<u64, String>,
) -> String {
    let mut sorted_milestones = milestones.to_vec();
    sorted_milestones.sort_by_key(|m| m.number);
    let mut out = String::new();
    let mut blocks: Vec<(String, String, Vec<&Issue>)> = sorted_milestones
        .iter()
        .map(|m| {
            let items = issues
                .iter()
                .filter(|i| i.milestone.as_deref() == Some(m.title.as_str()))
                .collect();
            (m.title.clone(), m.description.clone(), items)
        })
        .collect();
    let known: Vec<&str> = sorted_milestones.iter().map(|m| m.title.as_str()).collect();
    let unscheduled: Vec<&Issue> = issues
        .iter()
        .filter(|i| i.number != roadmap_number)
        .filter(|i| i.milestone.as_deref().is_none_or(|m| !known.contains(&m)))
        .collect();
    if !unscheduled.is_empty() {
        blocks.push((UNSCHEDULED.to_owned(), String::new(), unscheduled));
    }
    for (title, description, mut items) in blocks {
        items.sort_by_key(|i| i.number);
        out.push_str(&format!("\n### {title}\n"));
        if !description.is_empty() {
            let one_line = description.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push_str(&format!("_{one_line}_\n"));
        }
        out.push('\n');
        let mut used = Vec::new();
        for (group, label) in GROUPS {
            let rows: Vec<&&Issue> = items
                .iter()
                .filter(|i| i.labels.iter().any(|l| l == label))
                .collect();
            if rows.is_empty() {
                continue;
            }
            out.push_str(&format!("**{group}**\n"));
            for issue in rows {
                out.push_str(&row(issue, notes));
                used.push(issue.number);
            }
            out.push('\n');
        }
        let rest: Vec<&&Issue> = items.iter().filter(|i| !used.contains(&i.number)).collect();
        if !rest.is_empty() {
            out.push_str("**Tasks**\n");
            for issue in rest {
                out.push_str(&row(issue, notes));
            }
            out.push('\n');
        }
    }
    out
}

fn row(issue: &Issue, notes: &HashMap<u64, String>) -> String {
    let check = if issue.closed { "x" } else { " " };
    let mut line = format!(
        "- [{check}] #{} — {}{TITLE_MARKER}",
        issue.number,
        issue.title.replace('\n', " "),
    );
    if issue.closed && issue.not_planned {
        line.push_str(NOT_PLANNED);
    }
    if let Some(note) = notes.get(&issue.number) {
        line.push_str(note);
    }
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms() -> Vec<Milestone> {
        vec![
            Milestone {
                number: 2,
                title: "M1 Engine".into(),
                description: "Engine work.".into(),
            },
            Milestone {
                number: 1,
                title: "M0 Foundation".into(),
                description: "Base.".into(),
            },
        ]
    }

    fn issue(number: u64, title: &str, label: &str, milestone: Option<&str>) -> Issue {
        Issue {
            number,
            title: title.into(),
            closed: false,
            not_planned: false,
            labels: vec![label.into(), "priority:P0".into()],
            milestone: milestone.map(Into::into),
        }
    }

    fn base() -> Vec<Issue> {
        vec![
            issue(1, "Roadmap", "type:docs", None),
            issue(2, "ADR-001: Layout", "type:decision", Some("M0 Foundation")),
            issue(3, "Scaffold", "type:chore", Some("M0 Foundation")),
            issue(4, "Research: transport", "type:research", Some("M1 Engine")),
            issue(5, "Relay", "type:feature", Some("M1 Engine")),
        ]
    }

    const BODY: &str = "Intro text.\n\n## Issues per milestone\nSTALE-ROW\n\n---\nFooter text.\n";

    #[test]
    fn renders_groups_in_milestone_order() {
        let out = sync_body(BODY, 1, &base(), &ms()).unwrap();
        let m0 = out.find("### M0 Foundation").unwrap();
        let m1 = out.find("### M1 Engine").unwrap();
        assert!(m0 < m1);
        assert!(out.contains("**Decisions**\n- [ ] #2 — ADR-001: Layout<!--/title-->\n"));
        assert!(out.contains("**Research**\n- [ ] #4 — Research: transport<!--/title-->\n"));
        assert!(out.contains("**Tasks**\n- [ ] #5 — Relay<!--/title-->\n"));
        assert!(!out.contains("#1 —"));
        assert!(out.starts_with("Intro text.\n\n## Issues per milestone\n"));
        assert!(out.ends_with("\n---\nFooter text.\n"));
        assert!(!out.contains("STALE-ROW"));
    }

    #[test]
    fn idempotent() {
        let once = sync_body(BODY, 1, &base(), &ms()).unwrap();
        let twice = sync_body(&once, 1, &base(), &ms()).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn closed_reopened_and_not_planned() {
        let mut issues = base();
        issues[2].closed = true;
        issues[4].closed = true;
        issues[4].not_planned = true;
        let out = sync_body(BODY, 1, &issues, &ms()).unwrap();
        assert!(out.contains("- [x] #3 — Scaffold<!--/title-->\n"));
        assert!(out.contains("- [x] #5 — Relay<!--/title--> (not planned)\n"));
        issues[4].closed = false;
        issues[4].not_planned = false;
        let reopened = sync_body(&out, 1, &issues, &ms()).unwrap();
        assert!(reopened.contains("- [ ] #5 — Relay<!--/title-->\n"));
    }

    #[test]
    fn keeps_manual_notes_across_renames_and_moves() {
        let first = sync_body(BODY, 1, &base(), &ms()).unwrap();
        let with_note = first.replace(
            "- [ ] #3 — Scaffold<!--/title-->",
            "- [ ] #3 — Scaffold<!--/title--> (see #9)",
        );
        let mut issues = base();
        issues[2].title = "Workspace scaffold".into();
        issues[2].milestone = Some("M1 Engine".into());
        issues[2].labels = vec!["type:problem".into()];
        let out = sync_body(&with_note, 1, &issues, &ms()).unwrap();
        assert!(
            out.contains("**Problems**\n- [ ] #3 — Workspace scaffold<!--/title--> (see #9)\n"),
        );
        let m1 = out.find("### M1 Engine").unwrap();
        assert!(out.find("#3 —").unwrap() > m1);
    }

    #[test]
    fn new_issue_without_milestone_is_unscheduled() {
        let mut issues = base();
        issues.push(issue(6, "Stray bug", "type:bug", None));
        let out = sync_body(BODY, 1, &issues, &ms()).unwrap();
        assert!(out.contains("### Unscheduled\n\n**Tasks**\n- [ ] #6 — Stray bug<!--/title-->\n",));
    }

    #[test]
    fn footer_with_its_own_rule_is_kept() {
        let body = "Intro\n\n## Issues per milestone\nrows\n\n---\nFooter A\n\n---\nFooter B\n";
        let out = sync_body(body, 1, &base(), &ms()).unwrap();
        assert!(out.ends_with("\n---\nFooter A\n\n---\nFooter B\n"), "{out}");
    }

    #[test]
    fn later_section_without_footer_is_kept() {
        let body = "## Issues per milestone\nrows\n\n## Notes\nkeep me\n";
        let out = sync_body(body, 1, &base(), &ms()).unwrap();
        assert!(out.ends_with("\n## Notes\nkeep me\n"), "{out}");
    }

    #[test]
    fn heading_suffix_is_kept() {
        let body = "## Issues per milestone (synced)\nrows\n";
        let out = sync_body(body, 1, &base(), &ms()).unwrap();
        assert!(
            out.starts_with("## Issues per milestone (synced)\n"),
            "{out}",
        );
    }

    #[test]
    fn multi_line_description_stays_idempotent() {
        let mut milestones = ms();
        milestones[0].description = "Line one\n---\nline two".into();
        let once = sync_body(BODY, 1, &base(), &milestones).unwrap();
        let twice = sync_body(&once, 1, &base(), &milestones).unwrap();
        assert_eq!(once, twice);
        assert!(once.contains("_Line one --- line two_\n"));
    }

    #[test]
    fn missing_section_is_an_error() {
        assert_eq!(
            sync_body("nothing", 1, &base(), &ms()),
            Err(TransformError::MissingSection),
        );
    }

    #[test]
    fn crlf_body_is_normalized() {
        let crlf = BODY.replace('\n', "\r\n");
        let out = sync_body(&crlf, 1, &base(), &ms()).unwrap();
        assert!(!out.contains('\r'));
    }
}

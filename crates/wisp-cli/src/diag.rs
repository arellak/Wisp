use std::fmt::Write as _;

use wisp_doctor::bundle::{self, Bundle};

use crate::{
    output::{Painter, Tone, print, print_json},
    session::Session,
};

pub async fn run(session: &Session, json: bool) -> anyhow::Result<()> {
    let bundle = bundle::create(&session.doctor_target()).await?;
    if json {
        return print_json(&bundle);
    }
    print(&render(&bundle, Painter::ansi()));
    Ok(())
}

pub fn render(bundle: &Bundle, painter: Painter) -> String {
    let mut out = format!(
        "{} {}\n",
        painter.paint(Tone::Good, "Wrote"),
        bundle.path.display(),
    );
    for entry in &bundle.entries {
        let _ = writeln!(out, "  {entry}");
    }
    for problem in &bundle.problems {
        let _ = writeln!(
            out,
            "{}",
            painter.paint(Tone::Dim, &format!("not included: {problem}")),
        );
    }
    out.push_str(&painter.paint(
        Tone::Dim,
        "Secrets are redacted. Read the files before you share the zip.\n",
    ));
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn lists_the_entries_and_what_is_missing() {
        let bundle = Bundle {
            path: PathBuf::from(r"C:\Wisp\diag\wisp-diag-20261211-143005.zip"),
            entries: vec!["README.txt".to_owned(), "doctor.json".to_owned()],
            problems: vec!["docker info: timed out".to_owned()],
        };
        assert_eq!(
            render(&bundle, Painter::plain()),
            "Wrote C:\\Wisp\\diag\\wisp-diag-20261211-143005.zip\n  README.txt\n  doctor.json\n\
             not included: docker info: timed out\n\
             Secrets are redacted. Read the files before you share the zip.\n",
        );
    }
}

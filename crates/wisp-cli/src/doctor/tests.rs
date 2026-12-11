use wisp_doctor::fixtures::with_docker_desktop_running;

use super::*;

#[test]
fn human_output_lists_findings_and_hints() {
    let report = Report::new(evaluate(&with_docker_desktop_running()));
    let text = render(&report, Painter::plain());
    assert!(
        text.contains("warn  Docker Desktop       Docker Desktop is running (Docker Desktop.exe, com.docker.backend.exe)"),
        "{text}",
    );
    assert!(text.contains("-> Both engines use memory."), "{text}");
    assert!(text.ends_with("\n6 warnings.\n"), "{text}");
    assert!(!text.contains('\u{1b}'));
}

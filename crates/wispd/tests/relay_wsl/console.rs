//! GH-89 requires a person at the Windows console. The container records the
//! terminal events independently of what the operator sees in the window.
use std::{
    io::{IsTerminal, stderr, stdin, stdout},
    process::Stdio,
    time::Duration,
};

use super::{Docker, wait};

pub(super) fn requested() -> bool {
    if std::env::var("WISP_TEST_CONSOLE").as_deref() != Ok("1") {
        return false;
    }
    assert!(
        stdin().is_terminal() && stdout().is_terminal() && stderr().is_terminal(),
        "run the console check interactively without redirection",
    );
    true
}

const SESSION: &str = r#"
set -eu
test -t 0 && test -t 1 || exit 1
size() { stty size; }
until first=$(size) && [ "$first" != "0 0" ]; do sleep 1; done
echo "$first" > /tmp/console-check
echo "Initial rows and columns: $first. Resize the terminal and wait for the next prompt."
until second=$(size) && [ "$second" != "0 0" ] && [ "$second" != "$first" ]; do sleep 1; done
echo "$second" >> /tmp/console-check
trap 'echo INT >> /tmp/console-check; echo "Interrupt received. Press Ctrl+P then Ctrl+Q to detach."' INT
echo "New rows and columns: $second. Press Ctrl+C once."
while :; do sleep 1 || true; done
"#;

fn dimensions(line: &str) -> Option<(u16, u16)> {
    let (rows, cols) = line.split_once(' ')?;
    let size = (rows.parse().ok()?, cols.parse().ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

fn verified(record: &str) -> bool {
    let mut lines = record.lines();
    let Some(before) = lines.next().and_then(dimensions) else {
        return false;
    };
    lines
        .next()
        .and_then(dimensions)
        .is_some_and(|after| after != before)
        && lines.next() == Some("INT")
}

pub(super) fn run(docker: &Docker) {
    let name = format!("wisp-test-console-{}", std::process::id());
    let child = docker
        .command(&["run", "--name", &name, "-it", "alpine", "sh", "-c", SESSION])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let output = wait(child, Duration::from_secs(180));
    assert!(
        output.status.success(),
        "docker run returned {}",
        output.status,
    );
    // A successful exec after detach proves the original shell is still running.
    let record = docker.run(&["exec", &name, "cat", "/tmp/console-check"]);
    docker.run(&["rm", "-f", &name]);
    eprintln!("Console events after detach:\n{record}");
    assert!(verified(&record), "missing resize or interrupt");
}

#[test]
fn requires_a_real_size_change_and_interrupt_in_order() {
    assert!(verified("24 80\r\n30 80\r\nINT\r\n"));
    assert!(verified("24 80\n24 120\nINT\n"));
    for bad in [
        "0 0\n24 80\nINT\n",
        "24 80\n24 80\nINT\n",
        "24 80\n30 80\n",
        "24 80\nINT\n30 80\n",
        "24 80\n30 x\nINT\n",
    ] {
        assert!(!verified(bad), "{bad}");
    }
}

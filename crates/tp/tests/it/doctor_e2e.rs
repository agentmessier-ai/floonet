//! `fl doctor` through the real binary, on a machine where nothing works yet.

use std::process::Command;

/// The worst case is the one it is for: no daemon, no agents. It must still
/// answer, name the next step, and claim nothing it has not seen.
#[test]
fn on_a_machine_with_nothing_running_it_says_what_to_do_and_claims_nothing() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".codex/sessions")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fl"))
        .arg("doctor")
        .env("HOME", home.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    let line = |what: &str| {
        text.lines()
            .find(|l| l.contains(what))
            .unwrap_or_else(|| panic!("no line for {what}: {text}"))
    };
    assert!(line("background service").starts_with('!'), "{text}");
    assert!(text.contains("launchctl kickstart"), "{text}");
    assert!(line("Codex").starts_with('?'), "{text}");
    assert!(line("Claude Code").starts_with('-'), "{text}");
}

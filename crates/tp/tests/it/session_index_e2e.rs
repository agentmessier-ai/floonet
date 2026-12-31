//! `fl index` and `fl sessions --topic`, end to end: a transcript becomes a
//! locate row, and the row survives the transcript's deletion.
//!
//! The index exists for the 35% of queries that ask "which session discussed
//! X", and for the history a runtime deletes after about a month. Both are
//! asserted here with a scratch HOME and CLAUDE_CONFIG_DIR, so the test never
//! reads or writes the real corpus.

use std::path::{Path, PathBuf};
use std::process::Command;

fn fl(home: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_fl"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .args(args)
        .output()
        .expect("run fl");
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

const NATIVE: &str = "00000000-0000-4000-8000-0000000000aa";

fn write_transcript(home: &Path) -> PathBuf {
    let dir = home.join("claude/projects/-w-proj");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{NATIVE}.jsonl"));
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "user", "uuid": "u1", "parentUuid": null, "sessionId": NATIVE,
                "timestamp": "2026-10-20T10:00:00Z", "cwd": "/w/proj",
                "message": {"role": "user", "content": [{"type": "text", "text": "who started gpu0"}]}
            }),
            serde_json::json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": NATIVE,
                "timestamp": "2026-10-20T10:01:00Z", "cwd": "/w/proj",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "The vllm server was started by oneserv."}]}
            }),
        ),
    )
    .unwrap();
    path
}

#[test]
fn a_transcript_becomes_a_locate_row_and_survives_its_deletion() {
    let home = tempfile::tempdir().unwrap();
    let path = write_transcript(home.path());

    let (ok, out) = fl(home.path(), &["index", "--runtime", "claude_code"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("1 session(s)"),
        "index did not report a session: {out}"
    );

    let (ok, out) = fl(home.path(), &["sessions", "--topic", "gpu0"]);
    assert!(ok, "{out}");
    assert!(
        out.contains(NATIVE),
        "the session was not found by its term: {out}"
    );
    assert!(
        out.contains("who started gpu0"),
        "the premise is the title fallback: {out}"
    );
    assert!(out.contains("/w/proj"), "{out}");

    // The runtime deletes the transcript. The index is what remains.
    std::fs::remove_file(&path).unwrap();
    let (ok, out) = fl(home.path(), &["index", "--runtime", "claude_code"]);
    assert!(ok, "{out}");
    assert!(out.contains("1 source(s) gone"), "{out}");

    let (ok, out) = fl(home.path(), &["sessions", "--topic", "gpu0"]);
    assert!(ok, "{out}");
    assert!(out.contains(NATIVE), "the row must survive deletion: {out}");
    assert!(out.contains("transcript gone"), "and must say so: {out}");
}

#[test]
fn an_unchanged_file_is_not_read_again() {
    let home = tempfile::tempdir().unwrap();
    write_transcript(home.path());
    let _ = fl(home.path(), &["index", "--runtime", "claude_code"]);
    let (ok, out) = fl(home.path(), &["index", "--runtime", "claude_code"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("1 unchanged"),
        "second pass re-read a file: {out}"
    );
}

#[test]
fn a_topic_with_no_indexed_match_says_what_to_do() {
    let home = tempfile::tempdir().unwrap();
    let (ok, out) = fl(home.path(), &["sessions", "--topic", "gpu0"]);
    assert!(ok, "{out}");
    assert!(out.contains("run `fl index` first"), "{out}");
}

/// A transcript the way `claude -p` writes it: the first lines are
/// queue-operations and every conversation line carries `entrypoint: sdk-cli`.
fn write_programmatic_transcript(home: &Path) {
    let dir = home.join("claude/projects/-w-batch");
    std::fs::create_dir_all(&dir).unwrap();
    let native = "00000000-0000-4000-8000-0000000000bb";
    let line = |kind: &str, n: u32, role: &str, text: &str| {
        serde_json::json!({
            "type": kind, "entrypoint": "sdk-cli", "uuid": format!("u{n}"),
            "parentUuid": null, "sessionId": native,
            "timestamp": format!("2026-10-20T10:0{n}:00Z"), "cwd": "/w/batch",
            "message": {"role": role, "content": [{"type": "text", "text": text}]}
        })
    };
    std::fs::write(
        dir.join(format!("{native}.jsonl")),
        format!(
            "{}\n{}\n{}\n",
            serde_json::json!({"type": "queue-operation", "operation": "enqueue"}),
            line("user", 1, "user", "grade the heron essay"),
            line("assistant", 2, "assistant", "the sandpiper section is weak"),
        ),
    )
    .unwrap();
}

#[test]
fn a_programmatic_session_is_never_a_topic_hit() {
    let home = tempfile::tempdir().unwrap();
    write_transcript(home.path());
    write_programmatic_transcript(home.path());
    let (ok, out) = fl(home.path(), &["index", "--runtime", "claude_code"]);
    assert!(ok, "{out}");

    // It keeps no text and is not in the full-text index, title included.
    for q in ["heron essay", "sandpiper"] {
        let (ok, out) = fl(home.path(), &["sessions", "--topic", q]);
        assert!(ok, "{out}");
        assert!(
            !out.contains("0000000000bb"),
            "a programmatic session was found by {q:?}: {out}"
        );
    }
    // There is nothing left to opt in to.
    let (ok, out) = fl(
        home.path(),
        &[
            "sessions",
            "--topic",
            "heron essay",
            "--include-programmatic",
        ],
    );
    assert!(!ok, "the retired flag is still accepted: {out}");
}

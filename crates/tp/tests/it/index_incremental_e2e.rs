//! Incremental indexing keeps what the first pass learned and recomputes what
//! a reset invalidates. A later chunk of a transcript is a mid-session slice:
//! it must not rename the session, and a file read again from the start must
//! not add to a count it already made.
//!
//! Scratch HOME and CLAUDE_CONFIG_DIR throughout; the real corpus is never read.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const NATIVE: &str = "00000000-0000-4000-8000-0000000000bb";

fn fl_index(home: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_fl"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .args(["index", "--runtime", "claude_code"])
        .output()
        .expect("run fl");
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{s}");
    s
}

fn line(kind: &str, n: u32, text: &str) -> String {
    serde_json::json!({
        "type": kind, "uuid": format!("{kind}{n}"), "parentUuid": null, "sessionId": NATIVE,
        "timestamp": format!("2026-10-20T10:{n:02}:00Z"), "cwd": "/w/proj",
        "message": {"role": kind, "content": [{"type": "text", "text": text}]}
    })
    .to_string()
        + "\n"
}

fn transcript_path(home: &Path) -> PathBuf {
    let dir = home.join("claude/projects/-w-proj");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{NATIVE}.jsonl"))
}

fn append(path: &Path, text: &str) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

fn index_db(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join(".teleport/teleport.db")).unwrap()
}

fn title_and_count(home: &Path) -> (Option<String>, i64) {
    index_db(home)
        .query_row("SELECT title, turn_count FROM session", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
}

#[test]
fn a_later_chunk_does_not_rename_the_session() {
    let home = tempfile::tempdir().unwrap();
    let path = transcript_path(home.path());
    append(&path, &line("user", 0, "the real subject of this session"));
    append(&path, &line("assistant", 1, "ok"));
    fl_index(home.path());
    assert_eq!(
        title_and_count(home.path()).0.as_deref(),
        Some("the real subject of this session")
    );

    // The session continues; the next chunk opens with injected boilerplate.
    append(
        &path,
        &line("user", 2, "a mid-session message, not a subject"),
    );
    append(&path, &line("assistant", 3, "ok"));
    fl_index(home.path());
    let (title, turns) = title_and_count(home.path());
    assert_eq!(turns, 4, "the second chunk adds its turns");
    assert_eq!(
        title.as_deref(),
        Some("the real subject of this session"),
        "a later chunk's first message replaced the title"
    );
}

#[test]
fn a_truncated_file_recounts_instead_of_adding() {
    let home = tempfile::tempdir().unwrap();
    let path = transcript_path(home.path());
    for n in 0..3 {
        append(
            &path,
            &line("user", n, &format!("a long first message number {n}")),
        );
    }
    fl_index(home.path());
    assert_eq!(title_and_count(home.path()).1, 3);

    // Rewritten shorter, same inode: the stored offset is past the end.
    std::fs::write(&path, line("user", 0, "x")).unwrap();
    fl_index(home.path());
    let seq: i64 = index_db(home.path())
        .query_row("SELECT last_seq FROM scan_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(title_and_count(home.path()).1, 1, "the count was added to");
    assert_eq!(seq, 1, "the sequence was not reset with the offset");
}

#[test]
fn a_reused_inode_is_a_new_file_not_a_resume() {
    let home = tempfile::tempdir().unwrap();
    let path = transcript_path(home.path());
    append(&path, &line("user", 0, "first"));
    append(&path, &line("assistant", 1, "second"));
    fl_index(home.path());
    let size = std::fs::metadata(&path).unwrap().len();

    // Another file's position left under this inode, mid-way through this one:
    // what ext4 hands a new transcript when it reuses a dead file's inode.
    index_db(home.path())
        .execute(
            "UPDATE scan_state SET session_id = 'someone/else', byte_offset = ?1, last_seq = 40",
            [(size / 2) as i64],
        )
        .unwrap();
    append(&path, &line("user", 2, "third"));
    fl_index(home.path());

    assert_eq!(
        title_and_count(home.path()).1,
        3,
        "parsed from the middle, or added to the old count"
    );
    let (sid, seq): (String, i64) = index_db(home.path())
        .query_row("SELECT session_id, last_seq FROM scan_state", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(sid.ends_with(NATIVE), "{sid}");
    assert_eq!(seq, 3);
}

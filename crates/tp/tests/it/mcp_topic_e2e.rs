//! `floo_sessions` with `topic`: an agent asking "which session ever discussed
//! X" against the index, over the real stdio MCP transport.
//!
//! Scratch HOME and CLAUDE_CONFIG_DIR, so the real corpus and database are
//! never touched.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const NATIVE: &str = "00000000-0000-4000-8000-0000000000cc";

fn base(home: &Path, cmd: &mut Command) {
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"));
}

fn fl_index(home: &Path) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fl"));
    base(home, &mut cmd);
    let out = cmd
        .args(["index", "--runtime", "claude_code"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn write_transcript(home: &Path) -> std::path::PathBuf {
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
                "message": {"role": "user", "content": [{"type": "text", "text": "tune the zebrafish pipeline"}]}
            }),
            serde_json::json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": NATIVE,
                "timestamp": "2026-10-20T10:01:00Z", "cwd": "/w/proj",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]}
            }),
        ),
    )
    .unwrap();
    path
}

/// One `floo_sessions` call per element of `calls`; the parsed result of each.
fn call_sessions(home: &Path, calls: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fl"));
    base(home, &mut cmd);
    let mut child = cmd
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn fl mcp");
    let mut stdin = child.stdin.take().unwrap();
    for (i, args) in calls.iter().enumerate() {
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call",
                "params":{"name":"floo_sessions","arguments":args}})
        )
        .unwrap();
    }
    drop(stdin);
    let out = BufReader::new(child.stdout.take().unwrap());
    let replies: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
        .collect();
    child.wait().unwrap();
    assert_eq!(replies.len(), calls.len(), "{replies:?}");
    replies.into_iter().map(|r| r["result"].clone()).collect()
}

fn body(result: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
        .unwrap_or_else(|_| result["content"][0]["text"].clone())
}

#[test]
fn topic_finds_an_indexed_session_even_after_its_transcript_is_gone() {
    let home = tempfile::tempdir().unwrap();
    let path = write_transcript(home.path());
    fl_index(home.path());
    std::fs::remove_file(&path).unwrap();
    fl_index(home.path());

    let r = call_sessions(home.path(), &[serde_json::json!({"topic": "zebrafish"})]);
    assert_ne!(r[0]["isError"], true, "{r:?}");
    let b = body(&r[0]);
    let items = b["items"].as_array().unwrap_or_else(|| panic!("{b}"));
    assert_eq!(items.len(), 1, "{b}");
    let it = &items[0];
    assert!(it["session_id"].as_str().unwrap().ends_with(NATIVE), "{it}");
    assert_eq!(it["cwd"], "/w/proj");
    assert_eq!(it["turn_count"], 2);
    assert_eq!(it["content_available"], false, "the transcript was removed");
    assert!(it.get("address").is_some(), "{it}");
    assert!(it.get("title").is_some() && it.get("last_turn_at").is_some());
}

#[test]
fn topic_shorter_than_three_characters_is_a_tool_error() {
    let home = tempfile::tempdir().unwrap();
    let r = call_sessions(home.path(), &[serde_json::json!({"topic": "ab"})]);
    assert_eq!(r[0]["isError"], true, "{r:?}");
    let msg = r[0]["content"][0]["text"].as_str().unwrap();
    assert!(msg.contains("three characters"), "{msg}");
}

#[test]
fn an_empty_result_points_at_fl_index_only_when_the_index_is_empty() {
    let home = tempfile::tempdir().unwrap();
    let r = call_sessions(home.path(), &[serde_json::json!({"topic": "zebrafish"})]);
    let b = body(&r[0]);
    assert_eq!(b["items"].as_array().unwrap().len(), 0, "{b}");
    assert!(b["hint"].as_str().unwrap().contains("fl index"), "{b}");

    write_transcript(home.path());
    fl_index(home.path());
    let r = call_sessions(home.path(), &[serde_json::json!({"topic": "narwhal"})]);
    let b = body(&r[0]);
    assert_eq!(b["items"].as_array().unwrap().len(), 0, "{b}");
    assert!(
        !b["hint"].as_str().unwrap_or("").contains("fl index"),
        "the index is not empty, so running it is not the answer: {b}"
    );
}

#[test]
fn a_programmatic_session_is_never_a_topic_hit() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("claude/projects/-w-batch");
    std::fs::create_dir_all(&dir).unwrap();
    let native = "00000000-0000-4000-8000-0000000000dd";
    std::fs::write(
        dir.join(format!("{native}.jsonl")),
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "user", "entrypoint": "sdk-cli", "uuid": "u1", "parentUuid": null,
                "sessionId": native, "timestamp": "2026-10-20T10:00:00Z", "cwd": "/w/batch",
                "message": {"role": "user", "content": [{"type": "text", "text": "grade the heron essay"}]}
            }),
            serde_json::json!({
                "type": "assistant", "entrypoint": "sdk-cli", "uuid": "a1", "parentUuid": "u1",
                "sessionId": native, "timestamp": "2026-10-20T10:01:00Z", "cwd": "/w/batch",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}]}
            }),
        ),
    )
    .unwrap();
    fl_index(home.path());

    // It keeps no text and is not in the full-text index, title included.
    let r = call_sessions(
        home.path(),
        &[
            serde_json::json!({"topic": "heron essay"}),
            serde_json::json!({"topic": "done"}),
        ],
    );
    for result in &r {
        let b = body(result);
        let items = b["items"].as_array().unwrap_or_else(|| panic!("{r:?}"));
        assert_eq!(items.len(), 0, "{b}");
    }
}

#[test]
fn a_topic_list_cut_by_its_limit_says_so() {
    let home = tempfile::tempdir().unwrap();
    let path = write_transcript(home.path());
    let other = path.with_file_name("00000000-0000-4000-8000-0000000000ce.jsonl");
    std::fs::copy(&path, &other).unwrap();
    fl_index(home.path());
    let r = call_sessions(
        home.path(),
        &[
            serde_json::json!({"topic": "zebrafish", "limit": 1}),
            serde_json::json!({"topic": "zebrafish", "limit": 2}),
        ],
    );
    let (cut, whole) = (body(&r[0]), body(&r[1]));
    assert_eq!(cut["items"].as_array().unwrap().len(), 1, "{cut}");
    assert_eq!(cut["coverage"]["truncated"], true, "{cut}");
    assert_eq!(whole["items"].as_array().unwrap().len(), 2, "{whole}");
    assert_eq!(whole["coverage"]["truncated"], false, "{whole}");
}

#[test]
fn a_session_whose_transcript_is_gone_is_mentioned_by_the_time_window_too() {
    let home = tempfile::tempdir().unwrap();
    let path = write_transcript(home.path());
    fl_index(home.path());
    std::fs::remove_file(&path).unwrap();
    let r = call_sessions(home.path(), &[serde_json::json!({"since": "3650d"})]);
    let b = body(&r[0]);
    let note = b["coverage"]["unscannable"].as_str().unwrap_or_default();
    assert!(note.contains("1 session(s)"), "{b}");
}

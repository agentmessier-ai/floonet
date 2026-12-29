//! Reading turns through the address `floo_live` hands out.
//!
//! `floo_live` recommends the conversation address (`…/conv-<uuid>`) over the
//! segment id because it survives compaction. A read given that address
//! answered with zero turns while the segment id answered with the session, so
//! a client following the advice saw an empty session.

use std::path::Path;
use std::process::Command;

const NATIVE: &str = "00000000-0000-4000-8000-00000000ad01";

fn mcp(home: &Path, tool: &str, args: serde_json::Value) -> serde_json::Value {
    use std::io::Write as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_fl"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn fl mcp");
    write!(
        child.stdin.take().unwrap(),
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let last = String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .unwrap()
        .to_string();
    let v: serde_json::Value = serde_json::from_str(&last).unwrap();
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| serde_json::json!({ "error": text }))
}

fn fl(home: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_fl"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .args(args)
        .output()
        .expect("run fl");
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

#[test]
fn the_address_floo_live_hands_out_reads_the_session() {
    let home = tempfile::tempdir().unwrap();
    let proj = home.path().join(".claude/projects/-w");
    std::fs::create_dir_all(&proj).unwrap();
    let line = serde_json::json!({
        "type": "user", "entrypoint": "cli", "cwd": "/w",
        "timestamp": "2026-12-01T10:00:00Z",
        "message": {"content": "a turn worth reading by address"}
    });
    std::fs::write(proj.join(format!("{NATIVE}.jsonl")), format!("{line}\n")).unwrap();
    let (ok, out) = fl(
        home.path(),
        &[
            "register",
            "--session-id",
            NATIVE,
            "--runtime",
            "claude_code",
            "--pid",
            &std::process::id().to_string(),
            "--cwd",
            "/w",
        ],
    );
    assert!(ok, "register: {out}");

    let live = mcp(home.path(), "floo_live", serde_json::json!({}));
    let address = live["live"]
        .as_array()
        .expect("live array")
        .iter()
        .find_map(|r| r["address"].as_str().filter(|a| a.contains("/conv-")))
        .unwrap_or_else(|| panic!("no conversation address in {live}"))
        .to_string();

    let got = mcp(
        home.path(),
        "floo_turns",
        serde_json::json!({ "session_id": address }),
    );
    let turns = got["turns"].as_array().unwrap_or_else(|| panic!("{got}"));
    assert_eq!(turns.len(), 1, "{got}");
    assert_eq!(turns[0]["text"], "a turn worth reading by address");
    assert!(
        got["session_id"].as_str().unwrap().ends_with(NATIVE),
        "the segment that answered is named: {got}"
    );
    assert_eq!(got["address"], address.as_str(), "{got}");

    let (ok, out) = fl(home.path(), &["turns", &address]);
    assert!(ok, "{out}");
    assert!(out.contains("a turn worth reading by address"), "{out}");
}

const FOLLOWED: &str = "00000000-0000-4000-8000-00000000ad02";

fn line(ts: &str, text: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "type": "user", "entrypoint": "cli", "cwd": "/w", "timestamp": ts,
            "message": {"content": text}
        })
    )
}

fn follow(home: &Path, args: serde_json::Value) -> serde_json::Value {
    let mut args = args;
    args["session_id"] = format!("{}/claude_code/{FOLLOWED}", machine(home)).into();
    mcp(home, "floo_turns", args)
}

fn machine(home: &Path) -> String {
    let (ok, out) = fl(home, &["id"]);
    assert!(ok, "{out}");
    out.split_whitespace()
        .find(|w| w.len() > 40 && w.contains('-'))
        .unwrap_or_else(|| panic!("no device id in {out}"))
        .to_string()
}

/// Following a running session: each read returns what was written since the
/// last one, in write order. A record stamped earlier than the one before it
/// is still returned, which a timestamp cursor cannot do.
#[test]
fn an_offset_cursor_returns_what_was_written_since_in_write_order() {
    let home = tempfile::tempdir().unwrap();
    let proj = home.path().join(".claude/projects/-w");
    std::fs::create_dir_all(&proj).unwrap();
    let file = proj.join(format!("{FOLLOWED}.jsonl"));
    let first = line("2026-12-01T10:00:02Z", "first") + &line("2026-12-01T10:00:03Z", "second");
    std::fs::write(&file, &first).unwrap();

    let got = follow(home.path(), serde_json::json!({ "after_offset": 0 }));
    let texts: Vec<_> = got["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["text"].clone())
        .collect();
    assert_eq!(texts, ["first", "second"], "{got}");
    assert_eq!(got["next_offset"], first.len() as u64, "{got}");

    // Written later, stamped earlier.
    let late = line("2026-12-01T10:00:01Z", "late but earlier");
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap();
    std::io::Write::write_all(&mut f, late.as_bytes()).unwrap();

    let got = follow(
        home.path(),
        serde_json::json!({ "after_offset": got["next_offset"] }),
    );
    let turns = got["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1, "only what was written since: {got}");
    assert_eq!(turns[0]["text"], "late but earlier");
    assert_eq!(got["next_offset"], (first.len() + late.len()) as u64);

    // Nothing new is an empty answer that keeps its place.
    let again = follow(
        home.path(),
        serde_json::json!({ "after_offset": got["next_offset"] }),
    );
    assert_eq!(again["turns"].as_array().unwrap().len(), 0, "{again}");
    assert_eq!(again["next_offset"], got["next_offset"]);
}

/// A read cut short by `limit` continues just past the last turn it returned.
#[test]
fn a_truncated_offset_read_continues_after_the_last_turn_it_returned() {
    let home = tempfile::tempdir().unwrap();
    let proj = home.path().join(".claude/projects/-w");
    std::fs::create_dir_all(&proj).unwrap();
    let a = line("2026-12-01T10:00:01Z", "one");
    let body =
        a.clone() + &line("2026-12-01T10:00:02Z", "two") + &line("2026-12-01T10:00:03Z", "three");
    std::fs::write(proj.join(format!("{FOLLOWED}.jsonl")), body).unwrap();

    let got = follow(
        home.path(),
        serde_json::json!({ "after_offset": 0, "limit": 1 }),
    );
    assert_eq!(got["truncated"], true, "{got}");
    assert_eq!(got["turns"][0]["text"], "one");
    assert_eq!(got["next_offset"], a.len() as u64, "{got}");

    let got = follow(
        home.path(),
        serde_json::json!({ "after_offset": got["next_offset"] }),
    );
    let texts: Vec<_> = got["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["text"].clone())
        .collect();
    assert_eq!(texts, ["two", "three"], "{got}");
}

/// An offset from another transcript, or from one since rewritten, is refused
/// with the reason rather than read as an empty session.
#[test]
fn an_offset_past_the_end_says_so() {
    let home = tempfile::tempdir().unwrap();
    let proj = home.path().join(".claude/projects/-w");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(
        proj.join(format!("{FOLLOWED}.jsonl")),
        line("2026-12-01T10:00:01Z", "x"),
    )
    .unwrap();

    let got = follow(
        home.path(),
        serde_json::json!({ "after_offset": 1_000_000 }),
    );
    assert_eq!(got["turns"].as_array().unwrap().len(), 0, "{got}");
    assert!(
        got["degraded"]
            .as_str()
            .is_some_and(|d| d.contains("past the end")),
        "{got}"
    );
}

const TOOLED: &str = "00000000-0000-4000-8000-00000000ad03";

/// A session that ran one tool: the call, then its result in its own record.
fn tool_session(home: &Path, result: &str) {
    let proj = home.join(".claude/projects/-w");
    std::fs::create_dir_all(&proj).unwrap();
    let call = serde_json::json!({
        "type": "assistant", "entrypoint": "cli", "cwd": "/w",
        "timestamp": "2026-12-01T10:00:01Z",
        "message": {"content": [
            {"type": "text", "text": "listing the folder"},
            {"type": "tool_use", "id": "toolu_ad03", "name": "Bash",
             "input": {"command": "ls /w"}}
        ]}
    });
    let answer = serde_json::json!({
        "type": "user", "entrypoint": "cli", "cwd": "/w",
        "timestamp": "2026-12-01T10:00:02Z",
        "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_ad03", "is_error": false,
             "content": [{"type": "text", "text": result}]}
        ]}
    });
    std::fs::write(
        proj.join(format!("{TOOLED}.jsonl")),
        format!("{call}\n{answer}\n"),
    )
    .unwrap();
}

fn tooled(home: &Path, args: serde_json::Value) -> serde_json::Value {
    let mut args = args;
    args["session_id"] = format!("{}/claude_code/{TOOLED}", machine(home)).into();
    mcp(home, "floo_turns", args)
}

/// `detail: full` returns each record's pieces in order, the tool's input and
/// its result included, paired by id.
#[test]
fn a_full_read_returns_tool_calls_and_their_results() {
    let home = tempfile::tempdir().unwrap();
    tool_session(home.path(), "Cargo.toml\nsrc");

    let got = tooled(home.path(), serde_json::json!({ "detail": "full" }));
    let turns = got["turns"].as_array().unwrap_or_else(|| panic!("{got}"));
    assert_eq!(turns.len(), 2, "{got}");
    assert_eq!(
        turns[0]["blocks"],
        serde_json::json!([
            {"kind": "text", "text": "listing the folder"},
            {"kind": "tool_use", "id": "toolu_ad03", "name": "Bash",
             "input": "{\"command\":\"ls /w\"}"}
        ]),
        "{got}"
    );
    assert_eq!(
        turns[1]["blocks"],
        serde_json::json!([
            {"kind": "tool_result", "tool_use_id": "toolu_ad03",
             "content": "Cargo.toml\nsrc", "is_error": false}
        ]),
        "{got}"
    );

    // Without it, the answer is what it always was.
    let brief = tooled(home.path(), serde_json::json!({}));
    assert!(
        brief["turns"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t.get("blocks").is_none()),
        "{brief}"
    );
}

/// A result is cut at 4 KB and says so, and a secret in it is scrubbed like
/// one in the conversation.
#[test]
fn a_tool_result_is_capped_and_scrubbed() {
    let home = tempfile::tempdir().unwrap();
    let secret = "whsec_AbCdEfGhIjKlMnOpQrStUvWx1234";
    tool_session(home.path(), &format!("{secret}\n{}", "x".repeat(10_000)));

    let got = tooled(home.path(), serde_json::json!({ "detail": "full" }));
    let content = got["turns"][1]["blocks"][0]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("{got}"));
    assert!(!content.contains(secret), "{content}");
    assert!(content.len() < 4_300, "capped: {} bytes", content.len());
    assert!(content.contains("cut at"), "says it was cut: {content}");
}

/// What a tool printed is read from the transcript when asked, and never
/// reaches the session index: a topic search cannot find it.
#[test]
fn tool_output_is_not_indexed() {
    let home = tempfile::tempdir().unwrap();
    tool_session(home.path(), "zanzibarquokka appears only in tool output");

    let (ok, out) = fl(home.path(), &["index", "--runtime", "claude_code"]);
    assert!(ok, "{out}");
    let (_, out) = fl(home.path(), &["sessions", "--topic", "zanzibarquokka"]);
    assert!(
        !out.contains(TOOLED),
        "tool output reached the index:\n{out}"
    );
    let (_, out) = fl(home.path(), &["sessions", "--topic", "listing the folder"]);
    assert!(
        out.contains(TOOLED),
        "the conversation itself is indexed:\n{out}"
    );
}

#[test]
fn detail_takes_only_brief_or_full() {
    let home = tempfile::tempdir().unwrap();
    tool_session(home.path(), "ok");
    let got = tooled(home.path(), serde_json::json!({ "detail": "everything" }));
    assert!(
        got["error"].as_str().is_some_and(|e| e.contains("brief")),
        "{got}"
    );
}

/// An id that names no transcript is said to, not answered as a session with
/// no turns.
#[test]
fn an_id_with_no_transcript_says_so() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".claude/projects/-w")).unwrap();
    let id = format!("{}/claude_code/scan-pid-4242", machine(home.path()));
    let got = mcp(
        home.path(),
        "floo_turns",
        serde_json::json!({ "session_id": id }),
    );
    assert_eq!(got["turns"].as_array().unwrap().len(), 0, "{got}");
    assert_eq!(got["transcript_found"], false, "{got}");
    assert!(
        got["note"]
            .as_str()
            .unwrap()
            .contains("NOT an empty session"),
        "{got}"
    );

    // A transcript that exists and has no turns yet is not that.
    tool_session(home.path(), "ok");
    let got = tooled(home.path(), serde_json::json!({}));
    assert!(got.get("transcript_found").is_none(), "{got}");
}

const LONG: &str = "00000000-0000-4000-8000-00000000ad04";

/// `tail: N` opens a session from its end: the newest N turns, oldest first,
/// with the end of the file as `next_offset`. The file is larger than the
/// first window so the read has to find a line start and widen.
#[test]
fn tail_reads_the_newest_turns_from_the_end() {
    let home = tempfile::tempdir().unwrap();
    let proj = home.path().join(".claude/projects/-w");
    std::fs::create_dir_all(&proj).unwrap();
    let pad = "p".repeat(20_000);
    let mut body = String::new();
    for i in 0..400 {
        let ts = format!("2026-12-01T10:{:02}:{:02}Z", i / 60, i % 60);
        body.push_str(&line(&ts, &format!("turn {i} {pad}")));
    }
    assert!(body.len() > 6 << 20, "bigger than the first window");
    std::fs::write(proj.join(format!("{LONG}.jsonl")), &body).unwrap();
    let id = format!("{}/claude_code/{LONG}", machine(home.path()));

    let got = mcp(
        home.path(),
        "floo_turns",
        serde_json::json!({ "session_id": id, "tail": 3 }),
    );
    let texts: Vec<String> = got["turns"]
        .as_array()
        .unwrap_or_else(|| panic!("{got}"))
        .iter()
        .map(|t| {
            t["text"]
                .as_str()
                .unwrap()
                .split(' ')
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    assert_eq!(texts, ["turn 397", "turn 398", "turn 399"], "{texts:?}");
    assert_eq!(got["next_offset"], body.len() as u64);
    assert_eq!(got["truncated"], true, "older turns exist");

    // More than the session has: all of it, not truncated.
    let small = format!("{}/claude_code/{FOLLOWED}", machine(home.path()));
    std::fs::write(
        proj.join(format!("{FOLLOWED}.jsonl")),
        line("2026-12-01T10:00:01Z", "a") + &line("2026-12-01T10:00:02Z", "b"),
    )
    .unwrap();
    let got = mcp(
        home.path(),
        "floo_turns",
        serde_json::json!({ "session_id": small, "tail": 50 }),
    );
    assert_eq!(got["turns"].as_array().unwrap().len(), 2, "{got}");
    assert_eq!(got["truncated"], false, "{got}");

    let err = mcp(
        home.path(),
        "floo_turns",
        serde_json::json!({ "session_id": small, "tail": 5, "after_offset": 0 }),
    );
    assert!(
        err["error"].as_str().is_some_and(|e| e.contains("tail")),
        "{err}"
    );
}

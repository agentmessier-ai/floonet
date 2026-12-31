//! One line per retrieval call, so "what are agents looking for" is a query
//! and not an archaeology project.
//!
//! Written here rather than by `fld` because searches do not go through the
//! daemon: `fl mcp` and `fl search` read the transcripts themselves. The file
//! is local, mode 0600, one generation rotated at 1 MB, and never leaves the
//! machine. It records the QUERY and its arguments (that is the point) —
//! including the session id a `turns` call reads and a `folder` path — but
//! never a message body or a recipient address.

use serde_json::{json, Value};
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_BYTES: u64 = 1024 * 1024;
const QUERY_CAP: usize = 500;

/// Arguments worth keeping per tool. An argument not listed is not logged:
/// `message`, `from_session` and `to` never reach this file. A `turns` call's
/// `session_id` does: which session was read is part of the access pattern.
fn logged_args(tool: &str, args: &Value) -> Value {
    let keys: &[&str] = match tool.trim_start_matches("floo_") {
        "search" => &[
            "query",
            "since",
            "until",
            "folder",
            "limit",
            "all",
            "regex",
            "include_thinking",
        ],
        "sessions" => &["q", "since", "until", "folder", "limit", "topic"],
        "sessions_topic" => &["topic", "limit"],
        // Every cursor, or an empty answer to a poll ("nothing written since
        // your offset") reads in the log as an empty session.
        "turns" => &[
            "session_id",
            "since",
            "until",
            "after_ts",
            "after_offset",
            "before_ts",
            "before_offset",
            "limit",
            "include_thinking",
            "detail",
        ],
        "discover" => &["host"],
        _ => &[],
    };
    let mut out = serde_json::Map::new();
    for k in keys {
        if let Some(v) = args.get(*k) {
            if *k == "query" || *k == "q" {
                let s = v.as_str().unwrap_or_default();
                let cut: String = s.chars().take(QUERY_CAP).collect();
                out.insert((*k).to_string(), json!(cut));
            } else {
                out.insert((*k).to_string(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// What came back, as counts and flags. Never the result text itself.
fn logged_outcome(result: &Value) -> Value {
    let mut out = serde_json::Map::new();
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let cut: String = text.chars().take(200).collect();
        out.insert("error".into(), json!(cut));
        return Value::Object(out);
    }
    if let Ok(p) = serde_json::from_str::<Value>(text) {
        for (name, ptr) in [
            ("items", "/items"),
            ("turns", "/turns"),
            ("messages", "/messages"),
            ("peers", "/peers"),
            ("live", "/live"),
        ] {
            if let Some(a) = p.pointer(ptr).and_then(Value::as_array) {
                out.insert(name.into(), json!(a.len()));
            }
        }
        for (name, ptr) in [("drained", "/drained"), ("pending", "/pending")] {
            if let Some(n) = p.pointer(ptr).and_then(Value::as_u64) {
                out.insert(name.into(), json!(n));
            }
        }
        // For a turn read: where it ended, whether the id named a transcript
        // at all, and which segment a conversation address was read through.
        for key in ["next_offset", "transcript_found", "truncated"] {
            if let Some(v) = p.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        if p.get("address").is_some() {
            if let Some(seg) = p.get("session_id") {
                out.insert("read_segment".into(), seg.clone());
            }
        }
        if let Some(c) = p.get("coverage") {
            if let Some(t) = c.get("truncated") {
                out.insert("truncated".into(), t.clone());
            }
            if c.get("degraded").is_some_and(|d| !d.is_null()) {
                out.insert("degraded".into(), json!(true));
            }
        }
    }
    Value::Object(out)
}

/// A refusal quotes what it refuses, which for a tool that carries a message
/// is the message or its recipient. Those keep the fact and not the words.
fn without_quotes(tool: &str, mut outcome: Value) -> Value {
    let tool = tool.trim_start_matches("floo_");
    if matches!(tool, "ask" | "note" | "reply" | "ack" | "inbox") && outcome.get("error").is_some()
    {
        outcome["error"] = json!("refused (the reason can quote the message, so it is not logged)");
    }
    outcome
}

fn proc_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| format!("{}-{}", std::process::id(), tp_core::now_ms().get()))
}

/// Append one record. Never fails the caller: a log that breaks a search is
/// worse than no log.
pub fn record(surface: &str, tool: &str, args: &Value, took: Duration, outcome: &Value) {
    let path = tp_db::teleport_dir().join("query.log");
    write_line(&path, surface, tool, args, took, outcome);
}

fn write_line(
    path: &Path,
    surface: &str,
    tool: &str,
    args: &Value,
    took: Duration,
    outcome: &Value,
) {
    // A refused call is logged before anything opens the database, so
    // `~/.teleport` may not exist yet. The log must not depend on that.
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= MAX_BYTES {
            let _ = std::fs::rename(path, path.with_extension("log.1"));
        }
    }
    let line = json!({
        "at": crate::fmt_ts(Some(tp_core::now_ms())),
        // Groups the calls of one `fl mcp` process, so a search → refine →
        // turns sequence can be reconstructed without recording who the
        // session was. Pid plus start time, not a session id.
        "proc": proc_id(),
        "surface": surface,
        "tool": tool,
        "args": logged_args(tool, args),
        "ms": took.as_millis() as u64,
        "outcome": outcome,
    });
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    // Created 0600, not chmod-ed after: in between, the file would be readable
    // at the umask's default. The chmod stays for a file an older build made.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let Ok(mut f) = opts.open(path) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = writeln!(f, "{line}");
}

/// The CLI form: the command prints its own output, so the record carries
/// only the arguments and whether it succeeded.
pub fn around_result<F: FnOnce() -> anyhow::Result<()>>(
    surface: &str,
    tool: &str,
    args: &Value,
    f: F,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let result = f();
    let outcome = match &result {
        Ok(()) => json!({"ok": true}),
        Err(e) => {
            let cut: String = format!("{e:#}").chars().take(200).collect();
            without_quotes(tool, json!({"error": cut}))
        }
    };
    record(surface, tool, args, started.elapsed(), &outcome);
    result
}

/// Wrap one tool call: measure it, summarise the result, record it.
pub fn around<F: FnOnce() -> Value>(surface: &str, tool: &str, args: &Value, f: F) -> Value {
    let started = Instant::now();
    let result = f();
    record(
        surface,
        tool,
        args,
        started.elapsed(),
        &without_quotes(tool, logged_outcome(&result)),
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_body_and_an_address_never_reach_the_log() {
        let args = json!({
            "to": "m/claude_code/secret-address",
            "from_session": "m/claude_code/mine",
            "message": "a private thing the user said",
        });
        let logged = logged_args("floo_ask", &args);
        assert_eq!(logged, json!({}), "{logged}");
    }

    /// An empty answer to a poll and an empty session look the same unless
    /// the cursor and where the read ended are both in the record.
    #[test]
    fn a_turn_read_keeps_its_cursor_and_where_it_ended() {
        let args = json!({"session_id": "m/claude_code/conv-1", "after_offset": 302, "detail": "full", "limit": 200});
        let logged = logged_args("floo_turns", &args);
        assert_eq!(logged["after_offset"], 302, "{logged}");
        assert_eq!(logged["detail"], "full", "{logged}");
        let result = json!({"content": [{"type": "text", "text": json!({
            "turns": [], "next_offset": 302, "truncated": false,
            "address": "m/claude_code/conv-1", "session_id": "m/claude_code/seg-a"
        }).to_string()}]});
        let out = logged_outcome(&result);
        assert_eq!(out["turns"], 0);
        assert_eq!(out["next_offset"], 302);
        assert_eq!(out["read_segment"], "m/claude_code/seg-a", "{out}");
    }

    #[test]
    fn a_query_is_kept_and_capped() {
        let long = "x".repeat(900);
        let logged = logged_args("floo_search", &json!({"query": long, "since": "7d"}));
        assert_eq!(logged["since"], "7d");
        assert_eq!(logged["query"].as_str().unwrap().chars().count(), QUERY_CAP);
    }

    #[test]
    fn a_topic_search_logs_its_topic_and_limit_only() {
        for tool in ["floo_sessions", "sessions_topic"] {
            let logged = logged_args(
                tool,
                &json!({"topic": "heron", "limit": 5, "include_programmatic": true}),
            );
            assert_eq!(logged["topic"], "heron", "{tool}: {logged}");
            assert!(
                logged.get("include_programmatic").is_none(),
                "{tool}: the retired option is still logged: {logged}"
            );
        }
    }

    #[test]
    fn an_outcome_is_counts_and_flags_not_text() {
        let result = json!({"content":[{"type":"text","text":serde_json::to_string(&json!({
            "items":[{"excerpt":"private"},{"excerpt":"private"}],
            "coverage":{"truncated":true,"degraded":null}
        })).unwrap()}]});
        let o = logged_outcome(&result);
        assert_eq!(o["items"], 2);
        assert_eq!(o["truncated"], true);
        assert!(o.get("degraded").is_none());
        assert!(!o.to_string().contains("private"));
    }

    #[test]
    fn the_line_is_one_json_object_without_result_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("query.log");
        write_line(
            &path,
            "mcp",
            "floo_search",
            &json!({"query":"who started gpu0","message":"private"}),
            Duration::from_millis(37),
            &json!({"items":3}),
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        let v: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["tool"], "floo_search");
        assert_eq!(v["args"]["query"], "who started gpu0");
        assert!(v["args"].get("message").is_none(), "{v}");
        assert_eq!(v["outcome"]["items"], 3);
        assert!(v["proc"].as_str().is_some_and(|p| p.contains('-')), "{v}");
        assert!(!text.contains("private"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

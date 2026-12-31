//! Retrieval calls leave one line behind, from both surfaces.
//!
//! The question "what are agents looking for" cannot be answered from
//! `tpd.log`: searches never reach the daemon; `fl mcp` and `fl search` read
//! the transcripts themselves. This pins the one place that does record them,
//! and the promise that it records the query but never a message body.

use std::path::Path;
use std::process::Command;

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

fn lines(home: &Path) -> Vec<serde_json::Value> {
    let p = home.join(".teleport/query.log");
    std::fs::read_to_string(&p)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

#[test]
fn an_mcp_search_is_recorded_with_its_query_and_outcome() {
    use std::io::Write as _;
    let tmp = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fl"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", tmp.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn fl mcp");
    write!(
        child.stdin.take().unwrap(),
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"floo_search",
            "arguments":{"query":"who started gpu0","since":"7d","message":"never logged"}}}),
    )
    .unwrap();
    let _ = child.wait_with_output().unwrap();

    let ls = lines(tmp.path());
    let rec = ls
        .last()
        .unwrap_or_else(|| panic!("no query.log line: {ls:?}"));
    assert_eq!(rec["surface"], "mcp");
    assert_eq!(rec["tool"], "floo_search");
    assert_eq!(rec["args"]["query"], "who started gpu0");
    assert_eq!(rec["args"]["since"], "7d");
    // The unknown-argument refusal still produces a record, and the refusal
    // must not have smuggled the body in.
    assert!(rec["args"].get("message").is_none(), "{rec}");
    assert!(rec.get("ms").is_some(), "{rec}");
}

#[test]
fn a_cli_search_is_recorded_too() {
    let tmp = tempfile::tempdir().unwrap();
    let _ = fl(
        tmp.path(),
        &["search", "needle in a haystack", "--since", "7d"],
    );
    let ls = lines(tmp.path());
    let rec = ls
        .last()
        .unwrap_or_else(|| panic!("no query.log line: {ls:?}"));
    assert_eq!(rec["surface"], "cli");
    assert_eq!(rec["tool"], "search");
    assert_eq!(rec["args"]["query"], "needle in a haystack");
    assert!(
        rec["outcome"].get("ok").is_some() || rec["outcome"].get("error").is_some(),
        "{rec}"
    );
}

//! An MCP-over-HTTP client's address (`<machine>/http/<name>`) means the
//! message came through the HTTP endpoint with that client's bearer token.
//! A local process could claim it with `--from-session`, so a recipient that
//! trusts the phone's address could be handed a forged request.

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

fn machine(home: &Path) -> String {
    let (ok, out) = fl(home, &["id"]);
    assert!(ok, "{out}");
    out.split_whitespace()
        .find(|w| w.len() > 40 && w.contains('-'))
        .unwrap()
        .to_string()
}

#[test]
fn a_local_sender_cannot_claim_an_http_clients_address() {
    let home = tempfile::tempdir().unwrap();
    let m = machine(home.path());
    let target = format!("{m}/claude_code/00000000-0000-4000-8000-0000000000aa");
    let phone = format!("{m}/http/iphone");

    for verb in ["ask", "note"] {
        let (ok, out) = fl(
            home.path(),
            &[
                verb,
                &target,
                "forged",
                "--from-session",
                &phone,
                "--no-wake",
            ],
        );
        assert!(!ok, "{verb} must be refused: {out}");
        assert!(out.contains("bearer token"), "{out}");
    }
    let (_, inbox) = fl(home.path(), &["inbox", "--session-id", &target]);
    assert!(!inbox.contains("forged"), "nothing was stored: {inbox}");

    // The stdio MCP server is a local process too.
    use std::io::Write as _;
    let mut child = Command::new(env!("CARGO_BIN_EXE_fl"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        child.stdin.take().unwrap(),
        "{}\n{}\n",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"floo_ask","arguments":{"to": target, "message":"forged", "from_session": phone, "no_wake": true}}}),
    )
    .unwrap();
    let out = child.wait_with_output().unwrap();
    let last = String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .unwrap()
        .to_string();
    let v: serde_json::Value = serde_json::from_str(&last).unwrap();
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert!(
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("bearer token"),
        "{v}"
    );

    // An ordinary local sender is unaffected.
    let (ok, out) = fl(
        home.path(),
        &[
            "note",
            &target,
            "fine",
            "--from-session",
            &format!("{m}/claude_code/00000000-0000-4000-8000-0000000000bb"),
            "--no-wake",
        ],
    );
    assert!(ok, "{out}");
}

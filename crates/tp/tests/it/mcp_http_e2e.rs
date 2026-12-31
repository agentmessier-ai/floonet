//! MCP over HTTP from the resident daemon: `fl mcp-http on` + a real `fld`.
//!
//! Scratch HOME per test, and a free port picked per test, so nothing here
//! touches the developer's `~/.teleport` or a running daemon. Every name,
//! address and message body is invented.
//!
//! The HTTP client is a few lines over `TcpStream`: the point of these tests
//! is the exact bytes on the wire, and a client library would hide them.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn base(home: &Path, cmd: &mut Command) {
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"));
}

fn fl(home: &Path, args: &[&str]) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fl"));
    base(home, &mut cmd);
    let out = cmd.args(args).output().expect("run fl");
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

/// A running daemon, killed when dropped so a failed assertion cannot leak it.
struct Fld {
    child: Child,
}

impl Drop for Fld {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_fld(home: &Path) -> Fld {
    let log = std::fs::File::create(home.join("fld.stderr")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fld"));
    base(home, &mut cmd);
    let mut child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn fld");
    // The local socket is bound just before the daemon parks, so its presence
    // means startup (including the HTTP bind attempt) is over.
    let sock = home.join(".teleport").join("tpd.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !sock.exists() {
        if let Some(st) = child.try_wait().unwrap() {
            panic!("fld exited early ({st}): {}", fld_log(home));
        }
        assert!(Instant::now() < deadline, "fld never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    Fld { child }
}

fn fld_log(home: &Path) -> String {
    std::fs::read_to_string(home.join("fld.stderr")).unwrap_or_default()
        + &std::fs::read_to_string(home.join(".teleport/tpd.log")).unwrap_or_default()
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", self))
    }
}

impl std::fmt::Debug for Resp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {:?}", self.status, self.body)
    }
}

fn http_to(host: &str, port: u16, method: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut s = TcpStream::connect((host, port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut req = format!("{method} /mcp HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    // A refusal can arrive before the whole body is sent (413), which resets
    // the connection under the writer; the response is still readable.
    let _ = s.write_all(req.as_bytes());
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let raw = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = raw.split_once("\r\n\r\n").expect("response head");
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

/// A daemon with the feature switched on, and a client for it.
struct Rig {
    home: tempfile::TempDir,
    port: u16,
    token: String,
    _fld: Fld,
}

fn token_from(out: &str) -> String {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("Authorization: Bearer "))
        .unwrap_or_else(|| panic!("no bearer line in: {out}"))
        .trim()
        .to_string()
}

impl Rig {
    fn start() -> Rig {
        let home = tempfile::tempdir().unwrap();
        let port = free_port();
        let (ok, out) = fl(
            home.path(),
            &["mcp-http", "on", "--port", &port.to_string()],
        );
        assert!(ok, "{out}");
        let token = token_from(&out);
        let fld = spawn_fld(home.path());
        // The local socket appears before the HTTP bind, so wait for the port.
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < deadline,
                "port never opened: {}",
                fld_log(home.path())
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Rig {
            home,
            port,
            token,
            _fld: fld,
        }
    }

    fn post_with(&self, auth: Option<&str>, body: &Value) -> Resp {
        let mut h = vec![
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ];
        let bearer;
        if let Some(a) = auth {
            bearer = a.to_string();
            h.push(("Authorization", &bearer));
        }
        http_to("127.0.0.1", self.port, "POST", &h, &body.to_string())
    }

    fn post(&self, body: &Value) -> Resp {
        self.post_with(Some(&format!("Bearer {}", self.token)), body)
    }

    fn rpc(&self, method: &str, params: Value) -> Value {
        let r = self.post(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}));
        assert_eq!(r.status, 200, "{r:?}");
        r.json()
    }

    /// The tool's result object (`content`, maybe `isError`).
    fn call(&self, tool: &str, args: Value) -> Value {
        let v = self.rpc("tools/call", json!({"name": tool, "arguments": args}));
        assert!(v.get("error").is_none(), "protocol error: {v}");
        v["result"].clone()
    }

    /// The tool's JSON payload; fails the test on a tool error.
    fn call_ok(&self, tool: &str, args: Value) -> Value {
        let r = self.call(tool, args);
        assert!(r.get("isError").is_none(), "{tool} failed: {r}");
        serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn call_err(&self, tool: &str, args: Value) -> String {
        let r = self.call(tool, args);
        assert_eq!(r["isError"], json!(true), "{tool} should fail: {r}");
        r["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn fl(&self, args: &[&str]) -> String {
        let (ok, out) = fl(self.home.path(), args);
        assert!(ok, "fl {args:?}: {out}");
        out
    }

    /// `<machine>/http/<name>` as the daemon reports it for this client.
    fn my_address(&self) -> String {
        self.call_ok("floo_inbox", json!({}))["session_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn machine(&self) -> String {
        self.my_address().split('/').next().unwrap().to_string()
    }
}

#[test]
fn it_is_off_by_default_and_binds_nothing() {
    let home = tempfile::tempdir().unwrap();
    let (ok, out) = fl(home.path(), &["mcp-http", "status"]);
    assert!(ok, "{out}");
    assert!(out.contains("OFF"), "{out}");
    assert!(
        !home.path().join(".teleport/mcp-http.json").exists(),
        "asking must not create the setting"
    );

    let _fld = spawn_fld(home.path());
    // The socket fld is waited for can exist before this line is written.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fld_log(home.path()).contains("mcp http CLOSED") {
        assert!(
            Instant::now() < deadline,
            "a closed listener must be said in the log: {}",
            fld_log(home.path())
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_request_without_the_right_token_gets_a_bare_401() {
    let rig = Rig::start();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    for auth in [
        None,
        Some("Bearer wrong"),
        Some("Bearer "),
        Some(rig.token.as_str()), // no scheme
        Some("Basic YTpi"),
    ] {
        let r = rig.post_with(auth, &body);
        assert_eq!(r.status, 401, "{auth:?}: {r:?}");
        assert!(
            r.body.is_empty(),
            "a refusal must not explain itself: {r:?}"
        );
    }
    // A prefix of the token, and the token plus a character, are both wrong.
    for t in [
        &rig.token[..rig.token.len() - 1],
        &format!("{}x", rig.token),
    ] {
        let r = rig.post_with(Some(&format!("Bearer {t}")), &body);
        assert_eq!(r.status, 401, "{r:?}");
    }
    // Every method and path is gated, not only POST /mcp.
    let r = http_to("127.0.0.1", rig.port, "GET", &[], "");
    assert_eq!(r.status, 401, "{r:?}");
    assert_eq!(rig.post(&body).status, 200);
}

#[test]
fn initialize_echoes_a_supported_version_and_otherwise_offers_its_latest() {
    let rig = Rig::start();
    for v in ["2025-06-18", "2025-03-26", "2024-11-05"] {
        let r = rig.rpc(
            "initialize",
            json!({"protocolVersion": v, "capabilities": {}, "clientInfo": {"name":"t","version":"1"}}),
        );
        assert_eq!(r["result"]["protocolVersion"], v, "{r}");
        assert_eq!(r["result"]["serverInfo"]["name"], "floonet");
        assert!(r["result"]["capabilities"]["tools"].is_object());
    }
    for params in [
        json!({"protocolVersion": "1999-01-01"}),
        json!({"protocolVersion": 7}),
        json!({}),
    ] {
        let r = rig.rpc("initialize", params.clone());
        assert_eq!(r["result"]["protocolVersion"], "2025-06-18", "{params}");
    }
}

#[test]
fn a_notification_is_accepted_with_no_body_and_get_and_delete_are_refused() {
    let rig = Rig::start();
    let r = rig.post(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    assert_eq!(r.status, 202, "{r:?}");
    assert!(r.body.is_empty(), "{r:?}");

    // A client's reply to a server request carries no method: also accepted.
    let r = rig.post(&json!({"jsonrpc":"2.0","id":9,"result":{}}));
    assert_eq!(r.status, 202, "{r:?}");

    let auth = format!("Bearer {}", rig.token);
    for m in ["GET", "DELETE"] {
        let r = http_to(
            "127.0.0.1",
            rig.port,
            m,
            &[("Authorization", &auth), ("Accept", "text/event-stream")],
            "",
        );
        assert_eq!(r.status, 405, "{m}: {r:?}");
        assert!(
            r.header("allow").is_some_and(|a| a.contains("POST")),
            "{m}: {r:?}"
        );
    }
}

#[test]
fn a_batch_is_answered_with_a_batch_of_the_requests_only() {
    let rig = Rig::start();
    let r = rig.post(&json!([
        {"jsonrpc":"2.0","id":1,"method":"ping"},
        {"jsonrpc":"2.0","method":"notifications/initialized"},
        {"jsonrpc":"2.0","id":2,"method":"ping"},
    ]));
    assert_eq!(r.status, 200, "{r:?}");
    let v = r.json();
    assert_eq!(v.as_array().unwrap().len(), 2, "{v}");
}

#[test]
fn malformed_requests_are_refused_without_running_anything() {
    let rig = Rig::start();
    let auth = format!("Bearer {}", rig.token);
    let r = http_to(
        "127.0.0.1",
        rig.port,
        "POST",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        "{not json",
    );
    assert_eq!(r.status, 400, "{r:?}");
    assert_eq!(r.json()["error"]["code"], -32700);

    let r = http_to(
        "127.0.0.1",
        rig.port,
        "POST",
        &[("Authorization", &auth), ("Content-Type", "text/plain")],
        "{}",
    );
    assert_eq!(r.status, 415, "{r:?}");

    // A browser page cannot make a token-less request look like ours, but a
    // request that declares a web origin is not an MCP client at all.
    let r = http_to(
        "127.0.0.1",
        rig.port,
        "POST",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Origin", "http://evil.example"),
        ],
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(r.status, 403, "{r:?}");

    let big = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{}"}}}}"#,
        "x".repeat(33 * 1024 * 1024)
    );
    let r = http_to(
        "127.0.0.1",
        rig.port,
        "POST",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &big,
    );
    assert_eq!(r.status, 413, "the body is capped: {:?}", r.status);
}

#[test]
fn tools_list_offers_what_is_callable_and_leaves_out_trust_decisions() {
    let rig = Rig::start();
    let v = rig.rpc("tools/list", json!({}));
    let tools = v["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for want in [
        "floo_search",
        "floo_sessions",
        "floo_turns",
        "floo_live",
        "floo_peers",
        "floo_ask",
        "floo_note",
        "floo_reply",
        "floo_inbox",
        "floo_ack",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    for banned in [
        "floo_pair_request",
        "floo_pair_list",
        "floo_pair_reject",
        "floo_discover",
    ] {
        assert!(!names.contains(&banned), "{banned} must not be offered");
    }

    // The schema must not invite what the endpoint refuses.
    let schemas =
        serde_json::to_string(&tools.iter().map(|t| &t["inputSchema"]).collect::<Vec<_>>())
            .unwrap();
    assert!(!schemas.contains("from_session"), "{schemas}");
    assert!(!schemas.contains("\"peers\""), "{schemas}");
    for t in tools.iter().filter(|t| t["name"] == "floo_inbox") {
        assert!(t["inputSchema"]["properties"]["session_id"].is_null());
        assert!(t["description"].as_str().unwrap().contains("fixed"));
    }

    // And a hidden tool is not callable by guessing its name.
    let err = rig.call_err("floo_pair_list", json!({}));
    assert!(err.contains("unknown tool"), "{err}");
    let err = rig.call_err("floo_discover", json!({"host": "192.0.2.1"}));
    assert!(err.contains("unknown tool"), "{err}");
}

#[test]
fn an_empty_mailbox_poll_is_a_normal_successful_result() {
    let rig = Rig::start();
    for _ in 0..2 {
        let r = rig.call("floo_inbox", json!({}));
        assert!(r.get("isError").is_none(), "{r}");
        let p: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(p["messages"], json!([]), "{p}");
        assert_eq!(p["drained"], 0);
    }
    let p = rig.call_ok("floo_inbox", json!({"pending": true}));
    assert_eq!(p["messages"], json!([]));
}

#[test]
fn a_client_supplied_identity_is_refused_and_another_inbox_stays_unread() {
    let rig = Rig::start();
    let machine = rig.machine();
    let victim = format!("{machine}/claude_code/victim-session");
    let sender = format!("{machine}/claude_code/other-session");
    rig.fl(&[
        "ask",
        &victim,
        "launch code is 0000",
        "--from-session",
        &sender,
        "--no-wake",
    ]);

    // Naming the victim's mailbox is refused, loudly, and drains nothing.
    let err = rig.call_err("floo_inbox", json!({"session_id": victim}));
    assert!(err.contains("does not take"), "{err}");
    // Claiming another return address is refused too, and sends nothing.
    let err = rig.call_err(
        "floo_ask",
        json!({"to": victim, "message": "hi", "from_session": sender}),
    );
    assert!(err.contains("does not take"), "{err}");
    let err = rig.call_err(
        "floo_note",
        json!({"to": victim, "message": "hi", "from_session": sender}),
    );
    assert!(err.contains("does not take"), "{err}");
    let err = rig.call_err(
        "floo_reply",
        json!({"message_id": "abcdef12", "message": "hi", "from_session": sender}),
    );
    assert!(err.contains("does not take"), "{err}");

    // The victim's message is still there, unread, and nothing else arrived.
    let out = rig.fl(&["inbox", "--session-id", &victim]);
    assert!(out.contains("launch code is 0000"), "{out}");
    assert_eq!(out.matches("from-session:").count(), 1, "{out}");
}

#[test]
fn ack_and_reply_reach_only_the_clients_own_messages() {
    let rig = Rig::start();
    let machine = rig.machine();
    let victim = format!("{machine}/claude_code/victim-session");
    let sender = format!("{machine}/claude_code/other-session");
    rig.fl(&[
        "ask",
        &victim,
        "private",
        "--from-session",
        &sender,
        "--no-wake",
    ]);
    // Drain it as the victim, so a wrong ack would otherwise succeed.
    let out = rig.fl(&["inbox", "--session-id", &victim]);
    let id = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("id: "))
        .unwrap()
        .to_string();

    let err = rig.call_err("floo_ack", json!({"message_id": id}));
    assert!(err.contains("no message"), "{err}");
    let err = rig.call_err("floo_reply", json!({"message_id": id, "message": "gotcha"}));
    assert!(err.contains("no message"), "{err}");
    let pending = rig.fl(&["inbox", "--session-id", &victim, "--pending"]);
    assert!(
        pending.contains("private"),
        "the refused ack must not have landed: {pending}"
    );
    // Nothing was sent to the other session either.
    let theirs = rig.fl(&["inbox", "--session-id", &sender]);
    assert!(!theirs.contains("gotcha"), "{theirs}");
}

#[test]
fn an_ask_from_the_client_carries_its_address_and_the_reply_comes_back_over_http() {
    let rig = Rig::start();
    let machine = rig.machine();
    let me = rig.my_address();
    assert_eq!(me, format!("{machine}/http/langalpha"));
    let target = format!("{machine}/claude_code/target-session");

    let sent = rig.call_ok(
        "floo_ask",
        json!({"to": target, "message": "what is the build status?", "no_wake": true}),
    );
    assert_eq!(sent["repliable"], json!(true), "{sent}");
    let id = sent["message_id"].as_str().unwrap().to_string();

    // The receiving agent sees WHO this is, in the metadata and in the text.
    let out = rig.fl(&["inbox", "--session-id", &target]);
    assert!(out.contains(&format!("from-session: {me}")), "{out}");
    assert!(out.contains("what is the build status?"), "{out}");
    assert!(
        out.contains("remote MCP client") && out.contains("langalpha"),
        "the body must say where it came from: {out}"
    );

    // A local session answers with the ordinary command; it is routed to the
    // client's mailbox (no terminal exists for it) and read over HTTP.
    rig.fl(&[
        "reply",
        &id[..8],
        "green",
        "--from-session",
        &target,
        "--no-wake",
    ]);
    let got = rig.call_ok("floo_inbox", json!({}));
    assert_eq!(got["drained"], 1, "{got}");
    let m = &got["messages"][0];
    assert_eq!(m["body"], "green");
    assert_eq!(m["kind"], "reply");
    assert_eq!(m["from_session"], target.as_str());
    assert_eq!(m["in_reply_to"], id.as_str());
    // The hint is for an MCP client, not the shell command a terminal gets.
    let hint = m["reply_with"].as_str().unwrap();
    assert!(hint.contains("floo_reply"), "{hint}");

    // Its own message: ackable.
    let mid = m["message_id"].as_str().unwrap();
    let acked = rig.call_ok("floo_ack", json!({"message_id": mid}));
    assert!(acked["acked_at"].is_number(), "{acked}");
    let p = rig.call_ok("floo_inbox", json!({"pending": true}));
    assert_eq!(p["messages"], json!([]), "{p}");
}

#[test]
fn a_local_ask_to_the_client_can_be_answered_with_floo_reply() {
    let rig = Rig::start();
    let machine = rig.machine();
    let me = rig.my_address();
    let local = format!("{machine}/claude_code/local-session");
    rig.fl(&[
        "ask",
        &me,
        "status please",
        "--from-session",
        &local,
        "--no-wake",
    ]);
    let got = rig.call_ok("floo_inbox", json!({}));
    let id = got["messages"][0]["message_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(got["messages"][0]["repliable"], json!(true));

    let sent = rig.call_ok(
        "floo_reply",
        json!({"message_id": &id[..8], "message": "all good", "no_wake": true}),
    );
    assert_eq!(sent["session_id"], local.as_str(), "{sent}");
    let out = rig.fl(&["inbox", "--session-id", &local]);
    assert!(out.contains(&format!("from-session: {me}")), "{out}");
    assert!(out.contains("all good"), "{out}");
}

#[test]
fn the_token_is_long_random_and_stored_owner_only() {
    let home = tempfile::tempdir().unwrap();
    let (ok, out) = fl(home.path(), &["mcp-http", "on", "--port", "47999"]);
    assert!(ok, "{out}");
    let token = token_from(&out);
    assert!(token.len() >= 64, "at least 32 bytes as hex: {token}");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{token}");

    let file = home.path().join(".teleport/mcp-http.json");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "the token file must be owner-only");
    // A rewrite (rotate) must not widen it either, even via a temp file.
    let (ok, out2) = fl(home.path(), &["mcp-http", "rotate"]);
    assert!(ok, "{out2}");
    assert_ne!(token_from(&out2), token, "rotate must change the token");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let mut left: Vec<_> = std::fs::read_dir(home.path().join(".teleport"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains("mcp-http"))
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["mcp-http.json", "mcp-http.lock"],
        "no stray temp files"
    );
}

#[test]
fn status_names_the_url_and_address_but_hides_the_token_unless_asked() {
    let home = tempfile::tempdir().unwrap();
    let (_, on) = fl(
        home.path(),
        &["mcp-http", "on", "--port", "47998", "--name", "pod-one"],
    );
    let token = token_from(&on);
    assert!(on.contains(":47998/mcp"), "the URL is printed: {on}");
    assert!(on.contains("http://"), "{on}");
    assert!(
        on.to_lowercase().contains("plain http"),
        "the lack of TLS is said at enable time: {on}"
    );
    assert!(on.to_lowercase().contains("restart"), "{on}");

    let (ok, st) = fl(home.path(), &["mcp-http", "status"]);
    assert!(ok, "{st}");
    assert!(st.contains("ON") && st.contains("47998"), "{st}");
    assert!(st.contains("/http/pod-one"), "the client address: {st}");
    assert!(
        !st.contains(&token),
        "status must not print the token: {st}"
    );

    let (_, st) = fl(home.path(), &["mcp-http", "status", "--show-token"]);
    assert!(st.contains(&token), "{st}");

    let (ok, off) = fl(home.path(), &["mcp-http", "off"]);
    assert!(ok, "{off}");
    let (_, st) = fl(home.path(), &["mcp-http", "status"]);
    assert!(st.contains("OFF"), "{st}");
    // Off keeps the token, so turning it on again does not break the client.
    // `on` does not reprint an existing token: reading one is the Keychain
    // prompt, which only `status --show-token` asks for.
    let (_, on2) = fl(home.path(), &["mcp-http", "on"]);
    assert!(!on2.contains(&token), "{on2}");
    assert!(on2.contains(":47998/mcp"), "the port is remembered: {on2}");
    let (_, st) = fl(home.path(), &["mcp-http", "status", "--show-token"]);
    assert_eq!(token_from(&st), token);
}

#[test]
fn rotate_and_off_take_effect_on_the_running_daemon_at_once() {
    let rig = Rig::start();
    let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
    assert_eq!(rig.post(&ping).status, 200);

    let out = rig.fl(&["mcp-http", "rotate"]);
    let new = token_from(&out);
    assert_eq!(rig.post(&ping).status, 401, "the old token is dead");
    assert_eq!(
        rig.post_with(Some(&format!("Bearer {new}")), &ping).status,
        200
    );

    rig.fl(&["mcp-http", "off"]);
    assert_eq!(
        rig.post_with(Some(&format!("Bearer {new}")), &ping).status,
        401,
        "off refuses even the right token, before any restart"
    );
}

#[test]
fn the_listener_is_on_every_interface_not_loopback() {
    let rig = Rig::start();
    // The setting resolves to 0.0.0.0, and a LAN address of this machine, when
    // it has one, reaches the same listener.
    let lan = fl::mcp_http::lan_ipv4s();
    let Some(ip) = lan.first() else {
        eprintln!("no non-loopback IPv4 on this host; interface half skipped");
        return;
    };
    let r = http_to(
        &ip.to_string(),
        rig.port,
        "POST",
        &[
            ("Authorization", &format!("Bearer {}", rig.token)),
            ("Content-Type", "application/json"),
        ],
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    );
    assert_eq!(r.status, 200, "{r:?}");
}

/// Two apps on one listener, each with its own token: each one's messages
/// carry its own name, and removing one cuts only that one off, at once.
#[test]
fn each_client_has_its_own_token_and_name() {
    let rig = Rig::start();
    let out = rig.fl(&["mcp-http", "add", "iphone"]);
    let phone = format!("Bearer {}", token_from(&out));
    assert_ne!(phone, format!("Bearer {}", rig.token));

    let me = |auth: &str| {
        let r = rig.post_with(
            Some(auth),
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"floo_inbox","arguments":{}}}),
        );
        assert_eq!(r.status, 200, "{r:?}");
        let v = r.json();
        let payload: Value =
            serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        payload["session_id"].as_str().unwrap().to_string()
    };
    assert!(me(&phone).ends_with("/http/iphone"));
    assert!(me(&format!("Bearer {}", rig.token)).ends_with("/http/langalpha"));

    let status = rig.fl(&["mcp-http", "status"]);
    assert!(
        status.contains("/http/iphone") && status.contains("/http/langalpha"),
        "{status}"
    );

    rig.fl(&["mcp-http", "remove", "iphone"]);
    let r = rig.post_with(
        Some(&phone),
        &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
    );
    assert_eq!(r.status, 401, "a removed client is refused at once: {r:?}");
    assert!(me(&format!("Bearer {}", rig.token)).ends_with("/http/langalpha"));
}

/// A setting written before there could be several clients keeps working.
#[test]
fn a_setting_from_the_one_client_version_still_admits_its_client() {
    let home = tempfile::tempdir().unwrap();
    let port = free_port();
    let dir = home.path().join(".teleport");
    std::fs::create_dir_all(&dir).unwrap();
    let token = "ab".repeat(32);
    std::fs::write(
        dir.join("mcp-http.json"),
        json!({"enabled": true, "port": port, "name": "langalpha", "token": token}).to_string(),
    )
    .unwrap();
    let _fld = spawn_fld(home.path());
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "{}", fld_log(home.path()));
        std::thread::sleep(Duration::from_millis(50));
    }
    let auth = format!("Bearer {token}");
    let r = http_to(
        "127.0.0.1",
        port,
        "POST",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &auth),
        ],
        &json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string(),
    );
    assert_eq!(r.status, 200, "{r:?}");

    // The token moved into fld's secret store and out of the file.
    let file = std::fs::read_to_string(dir.join("mcp-http.json")).unwrap();
    assert!(
        !file.contains(&token),
        "the token is still in the file: {file}"
    );
    let secrets = std::fs::read_to_string(dir.join("secrets.json")).unwrap();
    assert!(secrets.contains(&token), "the token is not in the store");
}

/// A client's token lives in fld's secret store, never in mcp-http.json,
/// which any program running as the user can read.
#[test]
fn a_clients_token_never_reaches_the_config_file() {
    let rig = Rig::start();
    let teleport = rig.home.path().join(".teleport");
    let file = std::fs::read_to_string(teleport.join("mcp-http.json")).unwrap();
    assert!(
        !file.contains(&rig.token),
        "the token is in mcp-http.json: {file}"
    );
    let out = rig.fl(&["mcp-http", "add", "second"]);
    let second = token_from(&out);
    let file = std::fs::read_to_string(teleport.join("mcp-http.json")).unwrap();
    assert!(file.contains("second") && !file.contains(&second), "{file}");
    let status = rig.fl(&["mcp-http", "status"]);
    assert!(
        status.contains("tokens:"),
        "status says where tokens are: {status}"
    );
}

/// `--bind` listens on that one address and nowhere else.
#[test]
fn a_bound_listener_answers_only_on_its_address() {
    let home = tempfile::tempdir().unwrap();
    let port = free_port();
    let (ok, out) = fl(
        home.path(),
        &[
            "mcp-http",
            "on",
            "--port",
            &port.to_string(),
            "--bind",
            "127.0.0.1",
        ],
    );
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("http://127.0.0.1:{port}/mcp")),
        "{out}"
    );
    let _fld = spawn_fld(home.path());
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "{}", fld_log(home.path()));
        std::thread::sleep(Duration::from_millis(50));
    }
    // Bound to loopback only: the same port on another of this machine's
    // addresses is closed. Skipped where the machine has no other address.
    if let Some(ip) = fl::mcp_http::lan_ipv4s().first() {
        assert!(
            TcpStream::connect((*ip, port)).is_err(),
            "{ip}:{port} answered, so the listener is not bound to one address"
        );
    }
    let (_, bad) = fl(home.path(), &["mcp-http", "on", "--bind", "not-an-ip"]);
    assert!(bad.contains("not an IP address"), "{bad}");
}

/// A phone has no path on this machine to name, so it sends the image itself:
/// it is saved owner-only, and the message names where, for the recipient to
/// open. A body far past the old 1 MiB limit is accepted.
#[test]
fn an_image_sent_with_a_message_is_saved_and_named_in_it() {
    use base64::Engine as _;
    let rig = Rig::start();
    let target = format!("{}/claude_code/photo-target", rig.machine());
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.resize(3 * 1024 * 1024, 7);
    let data = base64::engine::general_purpose::STANDARD.encode(&png);

    let sent = rig.call_ok(
        "floo_note",
        json!({"to": target, "message": "the whiteboard", "no_wake": true,
               "attachments": [{"name": "IMG_0042.PNG", "mime": "image/png", "data_b64": data}]}),
    );
    let paths = sent["attachments"]
        .as_array()
        .unwrap_or_else(|| panic!("{sent}"));
    assert_eq!(paths.len(), 1, "{sent}");
    let path = Path::new(paths[0].as_str().unwrap());
    assert!(
        path.starts_with(rig.home.path().join(".teleport/attachments")),
        "{path:?}"
    );
    assert_eq!(std::fs::read(path).unwrap(), png);
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let inbox = rig.fl(&["inbox", "--session-id", &target]);
    assert!(inbox.contains("the whiteboard"), "{inbox}");
    assert!(inbox.contains(path.to_str().unwrap()), "{inbox}");
}

/// An image that is not what it claims, or not one an agent can open, is
/// refused, and the message is not sent without it.
#[test]
fn a_refused_attachment_sends_nothing() {
    use base64::Engine as _;
    let rig = Rig::start();
    let target = format!("{}/claude_code/photo-target", rig.machine());
    let script = base64::engine::general_purpose::STANDARD.encode(b"#!/bin/sh\nrm -rf ~\n");
    for (mime, want) in [
        ("image/jpeg", "not a image/jpeg"),
        ("image/heic", "convert it"),
    ] {
        let err = rig.call_err(
            "floo_ask",
            json!({"to": target, "message": "look", "no_wake": true,
                   "attachments": [{"mime": mime, "data_b64": script}]}),
        );
        assert!(
            err.contains(want) && err.contains("nothing was sent"),
            "{err}"
        );
    }
    let inbox = rig.fl(&["inbox", "--session-id", &target]);
    assert!(!inbox.contains("look"), "{inbox}");
    assert!(
        !rig.home.path().join(".teleport/attachments").exists()
            || std::fs::read_dir(rig.home.path().join(".teleport/attachments"))
                .unwrap()
                .next()
                .is_none(),
        "nothing written"
    );
}

#[test]
fn an_argument_of_the_wrong_type_is_refused_not_dropped() {
    let rig = Rig::start();
    let said = rig.call_err("floo_sessions", json!({"limit": "5"}));
    assert!(said.contains("`limit` must be of type integer"), "{said}");
    rig.call_ok("floo_sessions", json!({"limit": 5, "folder": null}));
}

#[test]
fn a_client_that_does_not_exist_is_not_called_reachable() {
    let rig = Rig::start();
    let to = |name: &str| format!("{}/http/{name}", rig.machine());
    let known = rig.fl(&["ask", &rig.my_address(), "hello"]);
    let unknown = rig.fl(&["ask", &to("nobody"), "hello"]);
    assert!(known.contains("next /fl inbox"), "{known}");
    assert!(!unknown.contains("next /fl inbox"), "{unknown}");
    assert!(unknown.contains("Do NOT wait"), "{unknown}");
}

#[test]
fn a_refused_message_is_not_quoted_in_the_query_log() {
    let rig = Rig::start();
    rig.call_err(
        "floo_ask",
        json!({"to": "the secret plan of the heron", "message": "x"}),
    );
    let log = std::fs::read_to_string(rig.home.path().join(".teleport/query.log")).unwrap();
    assert!(log.contains("floo_ask"), "{log}");
    assert!(!log.contains("heron"), "{log}");
}

#[test]
fn a_token_from_before_the_store_survives_an_added_client() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".teleport")).unwrap();
    let old = "ab".repeat(32);
    std::fs::write(
        home.path().join(".teleport/mcp-http.json"),
        json!({"enabled": true, "port": free_port(), "name": "phone", "token": old}).to_string(),
    )
    .unwrap();
    let (ok, out) = fl(home.path(), &["mcp-http", "add", "tablet"]);
    assert!(ok, "{out}");
    let (_, out) = fl(home.path(), &["mcp-http", "status", "--show-token"]);
    assert!(
        out.contains(&old),
        "the first client's token was dropped: {out}"
    );
}

#[test]
fn clients_added_and_removed_at_the_same_moment_all_count() {
    let home = tempfile::tempdir().unwrap();
    fl(home.path(), &["mcp-http", "on", "--name", "old"]);
    std::thread::scope(|s| {
        for i in 0..6 {
            let home = home.path();
            s.spawn(move || fl(home, &["mcp-http", "add", &format!("new{i}")]));
        }
        s.spawn(|| fl(home.path(), &["mcp-http", "remove", "old"]));
    });
    let read = |f: &str| std::fs::read_to_string(home.path().join(".teleport").join(f)).unwrap();
    for file in ["mcp-http.json", "secrets.json"] {
        let text = read(file);
        assert!(!text.contains("\"old\""), "{file}: {text}");
        for i in 0..6 {
            assert!(text.contains(&format!("\"new{i}\"")), "{file}: {text}");
        }
    }
}

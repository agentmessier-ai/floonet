//! Which session is which, when two of them share a process, a folder or a
//! pane, and when one session changes its id. The hosts are real processes
//! because the rules ask the OS whether a process is alive and has a terminal.

use std::process::{Child, Command, Stdio};
use tp_db::Db;
use tp_reach::resolve::{process_start, register, register_with, Presence};
use tp_reach::{mailbox, own_session_as, Asking, OwnSession};

struct Host {
    pid: i32,
    child: Child,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.pid.to_string()).status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn host(program: &str, args: &[&str]) -> Host {
    use std::io::{BufRead, BufReader};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let digits: String = line.chars().filter(char::is_ascii_digit).collect();
    Host {
        pid: digits.parse().unwrap(),
        child,
    }
}

/// A process with no terminal, as a server that hosts sessions has none.
fn server() -> Host {
    host(
        "perl",
        &[
            "-MPOSIX",
            "-e",
            "POSIX::setsid(); $|=1; print \"$$\\n\"; sleep 60",
        ],
    )
}

/// A process on a terminal of its own.
fn pane() -> Host {
    host(
        "script",
        &[
            "-q",
            "/dev/null",
            "perl",
            "-e",
            "$|=1; print \"$$\\n\"; sleep 60",
        ],
    )
}

fn db() -> Db {
    let d = Db::open_in_memory().unwrap();
    d.ensure_self_machine("m1", "h").unwrap();
    d
}

fn mail(db: &Db, to: &str, body: &str) {
    mailbox::enqueue(db.conn(), to, None, "m1", "ask", body, None).unwrap();
}

fn reads(db: &Db, sid: &str) -> Vec<String> {
    mailbox::inbox(db.conn(), sid)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

fn conversation(db: &Db, sid: &str) -> Option<String> {
    tp_db::reach::conversation_of(db.conn(), sid).unwrap()
}

#[test]
fn two_sessions_of_one_server_in_one_folder_do_not_share_mail() {
    let (db, h) = (db(), server());
    for sid in ["m1/codex/a", "m1/codex/b"] {
        register(db.conn(), sid, h.pid, None, Some("/w")).unwrap();
    }
    mail(&db, "m1/codex/b", "for b");
    assert!(reads(&db, "m1/codex/a").is_empty());
    assert_eq!(reads(&db, "m1/codex/b"), ["for b"]);
}

/// The declaring runtime says which sessions it hosts; that its server was
/// started from a terminal does not make them one pane.
#[test]
fn declared_sessions_of_a_server_on_a_terminal_do_not_share_mail() {
    let (db, h) = (db(), pane());
    for sid in ["m1/dsh/a", "m1/dsh/b"] {
        register_with(
            db.conn(),
            sid,
            h.pid,
            Some("ttys001"),
            Some("/w"),
            Presence::Declared,
            None,
        )
        .unwrap();
    }
    mail(&db, "m1/dsh/b", "for b");
    assert!(reads(&db, "m1/dsh/a").is_empty());
    assert_eq!(reads(&db, "m1/dsh/b"), ["for b"]);
}

#[test]
fn a_session_that_ended_on_a_server_is_continued_by_the_next_id_in_its_folder() {
    let (db, h) = (db(), server());
    register(db.conn(), "m1/codex/a", h.pid, None, Some("/w")).unwrap();
    let before = conversation(&db, "m1/codex/a");
    tp_reach::resolve::unregister(db.conn(), "m1/codex/a", Some(h.pid)).unwrap();
    register(db.conn(), "m1/codex/b", h.pid, None, Some("/w")).unwrap();
    assert!(before.is_some());
    assert_eq!(conversation(&db, "m1/codex/b"), before);
}

/// Resumed in a new window, then `/clear`: the conversation has to follow the
/// session to its new process before the id changes there, in any folder.
#[test]
fn a_resumed_session_keeps_its_conversation_when_its_id_changes_later() {
    let (db, first, second) = (db(), pane(), pane());
    register(
        db.conn(),
        "m1/claude_code/a",
        first.pid,
        Some("ttys001"),
        Some("/w"),
    )
    .unwrap();
    let before = conversation(&db, "m1/claude_code/a");
    drop(first);
    register(
        db.conn(),
        "m1/claude_code/a",
        second.pid,
        Some("ttys002"),
        Some("/w"),
    )
    .unwrap();
    register(
        db.conn(),
        "m1/claude_code/b",
        second.pid,
        Some("ttys002"),
        Some("/w/sub"),
    )
    .unwrap();
    assert!(before.is_some());
    assert_eq!(conversation(&db, "m1/claude_code/b"), before);
}

/// `/clear` in one window, then the cleared session resumed in another. Both
/// run now, so they are two correspondents.
#[test]
fn a_cleared_session_resumed_in_a_second_window_parts_from_its_successor() {
    let (db, first, second) = (db(), pane(), pane());
    for sid in ["m1/claude_code/a", "m1/claude_code/b"] {
        register(db.conn(), sid, first.pid, Some("ttys001"), Some("/w")).unwrap();
    }
    register(
        db.conn(),
        "m1/claude_code/a",
        second.pid,
        Some("ttys002"),
        Some("/w"),
    )
    .unwrap();
    mail(&db, "m1/claude_code/b", "for b");
    assert!(reads(&db, "m1/claude_code/a").is_empty());
    assert_eq!(reads(&db, "m1/claude_code/b"), ["for b"]);
}

/// The scan sees a session before it can register. What it asked then carries
/// the placeholder's address, and the reply must still reach it.
#[test]
fn a_reply_to_what_a_session_asked_before_it_registered_reaches_it() {
    let (db, h) = (db(), pane());
    let placeholder = format!("m1/codex/scan-pid-{}", h.pid);
    tp_db::reach::insert_scanned(
        db.conn(),
        &placeholder,
        h.pid,
        Some("ttys001"),
        Some("/w"),
        mailbox::now_ms(),
    )
    .unwrap();
    let asked = mailbox::enqueue(
        db.conn(),
        "m1/codex/other",
        Some(&placeholder),
        "m1",
        "ask",
        "early",
        None,
    )
    .unwrap();
    register(
        db.conn(),
        "m1/codex/real",
        h.pid,
        Some("ttys001"),
        Some("/w"),
    )
    .unwrap();
    let from: String = db
        .conn()
        .query_row(
            "SELECT from_session FROM message WHERE id = ?1",
            [&asked.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(from, "m1/codex/real");
}

/// Start times are compared as text with ones recorded earlier, so a change
/// of time zone must not change them.
#[test]
fn a_start_time_does_not_depend_on_the_time_zone() {
    let h = server();
    let out = Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .args(["-o", "lstart=", "-p", &h.pid.to_string()])
        .output()
        .unwrap();
    assert_eq!(
        process_start(h.pid).unwrap(),
        String::from_utf8_lossy(&out.stdout).trim()
    );
}

fn asked(db: &Db, pid: i32, stated: Option<&str>, cwd: Option<&str>) -> OwnSession {
    let asking = Asking {
        stated,
        cwd,
        agents: &[],
    };
    own_session_as(db.conn(), pid, asking).unwrap()
}

#[test]
fn the_caller_is_told_apart_by_the_id_its_runtime_states_and_then_by_its_folder() {
    let (db, h) = (db(), server());
    for (sid, cwd) in [
        ("m1/codex/a", "/w"),
        ("m1/codex/b", "/w"),
        ("m1/codex/c", "/other"),
    ] {
        register(db.conn(), sid, h.pid, None, Some(cwd)).unwrap();
    }
    let is = |sid: &str| OwnSession::Resolved(sid.to_string());
    assert_eq!(asked(&db, h.pid, Some("b"), Some("/w")), is("m1/codex/b"));
    assert_eq!(asked(&db, h.pid, None, Some("/other")), is("m1/codex/c"));
    // A sub-agent's id: known to its runtime, registered by nobody.
    assert_eq!(
        asked(&db, h.pid, Some("nobody"), Some("/other")),
        OwnSession::Unknown
    );
    assert!(matches!(
        asked(&db, h.pid, None, Some("/w")),
        OwnSession::Ambiguous(_)
    ));
}

/// `claude -p` started by a session: an agent with no registration, whose
/// parent chain leads to somebody else's.
#[test]
fn an_unregistered_agent_is_not_the_session_that_started_it() {
    let db = db();
    let me = std::process::id() as i32;
    let parent = std::os::unix::process::parent_id() as i32;
    let grandparent = {
        let out = Command::new("ps")
            .args(["-o", "ppid=", "-p", &parent.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<i32>()
            .unwrap()
    };
    register(
        db.conn(),
        "m1/claude_code/outer",
        grandparent,
        None,
        Some("/w"),
    )
    .unwrap();
    let comm = Command::new("ps")
        .args(["-o", "comm=", "-p", &me.to_string()])
        .output()
        .unwrap();
    let comm = String::from_utf8_lossy(&comm.stdout).trim().to_string();
    let name = comm.rsplit('/').next().unwrap().to_string();
    let agents = [("claude_code".to_string(), name)];
    let ask = |agents: &[(String, String)]| {
        let asking = Asking {
            stated: None,
            cwd: None,
            agents,
        };
        own_session_as(db.conn(), me, asking).unwrap()
    };
    assert_eq!(
        ask(&[]),
        OwnSession::Resolved("m1/claude_code/outer".into())
    );
    assert_eq!(ask(&agents), OwnSession::Unknown);
}

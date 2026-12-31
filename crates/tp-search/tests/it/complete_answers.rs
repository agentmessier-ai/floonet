//! What a scan leaves out, it says; what it can read, it finds.

use std::path::{Path, PathBuf};
use std::time::Duration;
use tp_core::retrieval::{Query, Scope, TurnCursor};
use tp_core::SessionId;
use tp_ingest::adapter::decl::{load_configs, DeclAdapter};
use tp_search::{Retrieval, ScanProvider};

const ID: &str = "0197c0de-0000-7000-8000-000000000001";

fn shipped(id: &str) -> DeclAdapter {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install/runtimes.d");
    let cfg = load_configs(&dir)
        .into_iter()
        .find(|c| c.id == id)
        .expect("a shipped descriptor");
    DeclAdapter::new(cfg)
}

fn retrieval(runtime: &str, root: &Path) -> Retrieval {
    Retrieval::new(Box::new(ScanProvider::new(
        "m1",
        vec![Box::new(shipped(runtime))],
        vec![(runtime.to_string(), root.to_path_buf())],
    )))
}

fn stamp(secs_ago: i64) -> String {
    chrono::DateTime::from_timestamp_millis(tp_core::now_ms().get() - secs_ago * 1000)
        .unwrap()
        .to_rfc3339()
}

fn claude(text: &str, secs_ago: i64, uuid: &str, cwd: &str) -> String {
    serde_json::json!({
        "type": "user", "uuid": uuid, "cwd": cwd, "timestamp": stamp(secs_ago),
        "message": {"role": "user", "content": text},
    })
    .to_string()
}

fn put(root: &Path, dir: &str, lines: &[String]) -> PathBuf {
    let dir = root.join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{ID}.jsonl"));
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

fn scope(folder: Option<&str>) -> Scope {
    Scope {
        folder: folder.map(str::to_string),
        since: Duration::from_secs(3600),
        ..Scope::default()
    }
}

fn search(r: &Retrieval, text: &str, folder: Option<&str>) -> tp_core::Retrieved<tp_core::Hit> {
    let q = Query {
        text: text.to_string(),
        regex: false,
        include_thinking: false,
        limit: 50,
        budget: None,
    };
    r.search(&q, &scope(folder)).unwrap()
}

#[test]
fn a_phrase_that_json_escapes_is_found() {
    let tmp = tempfile::tempdir().unwrap();
    let phrases = [
        "say \"hello\" twice",
        "C:\\temp\\heron",
        "first line\nsecond line",
        "a\ttab",
        "\"",
    ];
    let mut lines: Vec<String> = phrases
        .iter()
        .enumerate()
        .map(|(i, p)| claude(&format!("please {p} ok"), 60, &format!("u{i}"), "/w"))
        .collect();
    // A writer that escapes every non-ASCII letter.
    lines.push(claude("PLACE", 60, "u9", "/w").replace("PLACE", "caf\\u00e9 \\u9e6d here"));
    put(tmp.path(), "-w", &lines);
    let r = retrieval("claude_code", tmp.path());
    for p in phrases.iter().copied().chain(["\u{9e6d} here"]) {
        assert!(!search(&r, p, None).items.is_empty(), "{p:?} was not found");
    }
    assert!(search(&r, "say \"goodbye\" twice", None).items.is_empty());
}

#[test]
fn a_folder_is_matched_by_the_directory_the_session_states() {
    let tmp = tempfile::tempdir().unwrap();
    let day = tmp.path().join("2026/12/29");
    std::fs::create_dir_all(&day).unwrap();
    let lines = [
        serde_json::json!({"timestamp": stamp(60), "type": "session_meta",
            "payload": {"id": ID, "cwd": "/w/heron"}}),
        serde_json::json!({"timestamp": stamp(50), "type": "response_item",
            "payload": {"type": "message", "role": "user",
                        "content": [{"type": "input_text", "text": "the needle"}]}}),
    ];
    std::fs::write(
        day.join(format!("rollout-2026-12-29T10-00-00-{ID}.jsonl")),
        format!("{}\n{}\n", lines[0], lines[1]),
    )
    .unwrap();
    let r = retrieval("codex", tmp.path());
    assert_eq!(search(&r, "needle", Some("/w/heron")).items.len(), 1);
    assert_eq!(
        r.sessions(&scope(Some("heron")), 10).unwrap().items.len(),
        1
    );
    assert!(search(&r, "needle", Some("/w/egret")).items.is_empty());

    // Claude Code spells a non-ASCII folder with dashes.
    let tmp = tempfile::tempdir().unwrap();
    let cwd = "/w/\u{9e6d}\u{9e1f}";
    put(tmp.path(), "-w---", &[claude("the needle", 60, "u1", cwd)]);
    let r = retrieval("claude_code", tmp.path());
    assert_eq!(search(&r, "needle", Some(cwd)).items.len(), 1);
}

/// Turns that share a timestamp, and one stamped earlier than its neighbours.
fn awkward_stamps() -> Vec<String> {
    [100, 90, 90, 90, 80, 95, 70, 60]
        .iter()
        .enumerate()
        .map(|(i, ago)| claude(&format!("turn {i}"), *ago, &format!("u{i}"), "/w"))
        .collect()
}

#[test]
fn paging_by_the_offsets_handed_over_gives_every_turn_once() {
    let tmp = tempfile::tempdir().unwrap();
    let lines = awkward_stamps();
    put(tmp.path(), "-w", &lines);
    let r = retrieval("claude_code", tmp.path());
    let sid = SessionId::new("m1", "claude_code", ID);
    let want: Vec<String> = (0..lines.len()).map(|i| format!("turn {i}")).collect();
    let read = |at, limit| {
        let got = r.turns(&sid, at, false, false, limit, None).unwrap();
        let texts: Vec<String> = got.items.iter().map(|t| t.text.clone()).collect();
        (
            texts,
            got.next_offset,
            got.prev_offset,
            got.coverage.truncated,
        )
    };
    for limit in 1..=3 {
        let (mut forward, mut at) = (Vec::new(), TurnCursor::Start);
        loop {
            let (texts, next, _, more) = read(at, limit);
            forward.extend(texts);
            if !more {
                break;
            }
            at = TurnCursor::AfterOffset(next.unwrap());
        }
        assert_eq!(forward, want, "forward by {limit}");

        for window in [false, true] {
            let (mut back, mut before_offset) = (Vec::new(), None);
            loop {
                let at = if window {
                    TurnCursor::Window {
                        since_ms: 0,
                        before_ms: None,
                        before_offset,
                    }
                } else {
                    TurnCursor::Tail { before_offset }
                };
                let (mut texts, _, prev, _) = read(at, limit);
                texts.append(&mut back);
                back = texts;
                before_offset = prev;
                if prev.is_none() {
                    break;
                }
            }
            assert_eq!(back, want, "back by {limit}, window {window}");
        }
    }
}

#[test]
fn an_unreadable_transcript_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = put(tmp.path(), "-w", &[claude("the needle", 60, "u1", "/w")]);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        return; // running as root, which no mode keeps out
    }
    let r = retrieval("claude_code", tmp.path());
    let found = search(&r, "needle", None).coverage.degraded;
    let listed = r.sessions(&scope(None), 10).unwrap().coverage.degraded;
    let sid = SessionId::new("m1", "claude_code", ID);
    let read = r
        .turns(&sid, TurnCursor::Start, false, false, 10, None)
        .unwrap()
        .coverage
        .degraded;
    for note in [found, listed, read] {
        assert!(note.expect("a note").contains(ID));
    }
}

#[test]
fn an_id_in_two_folders_is_read_from_the_newest_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let old = put(tmp.path(), "-a", &[claude("older half", 90, "u1", "/a")]);
    put(tmp.path(), "-b", &[claude("newer half", 60, "u2", "/b")]);
    let past = std::time::SystemTime::now() - Duration::from_secs(600);
    std::fs::File::options()
        .append(true)
        .open(&old)
        .unwrap()
        .set_modified(past)
        .unwrap();
    let r = retrieval("claude_code", tmp.path());
    let sid = SessionId::new("m1", "claude_code", ID);
    for at in [
        TurnCursor::Start,
        TurnCursor::Tail {
            before_offset: None,
        },
    ] {
        let got = r.turns(&sid, at, false, false, 10, None).unwrap();
        assert_eq!(got.items[0].text, "newer half");
        assert!(got.coverage.degraded.expect("a note").contains("/-a/"));
    }
}

#[test]
fn a_compressed_transcript_is_followed_and_read_from_its_end() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tp-ingest/tests/fixtures/dsh");
    let r = retrieval("dsh", &root);
    let sid = SessionId::new("m1", "dsh", "session-aaa11111");
    let read = |at, limit| r.turns(&sid, at, false, false, limit, None).unwrap();
    let all = read(TurnCursor::Start, 50);
    let texts = |g: &tp_core::Retrieved<tp_core::NormalizedTurn>| -> Vec<String> {
        g.items.iter().map(|t| t.text.clone()).collect()
    };
    let rest = read(TurnCursor::AfterOffset(all.next_offset.unwrap()), 50);
    assert!(rest.items.is_empty());
    assert_eq!(
        rest.coverage.degraded, None,
        "the offset is this file's end"
    );
    let last = read(
        TurnCursor::Tail {
            before_offset: None,
        },
        1,
    );
    assert_eq!(texts(&last)[..], texts(&all)[all.items.len() - 1..]);
}

#[test]
fn a_refused_version_is_said_by_every_read() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("-w").join("session-x");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("session.jsonl"),
        "{\"type\":\"session\",\"version\":1}\n",
    )
    .unwrap();
    let r = retrieval("dsh", tmp.path());
    let sid = SessionId::new("m1", "dsh", "session-x");
    let read = r
        .turns(&sid, TurnCursor::Start, false, false, 10, None)
        .unwrap();
    let listed = r.sessions(&scope(None), 10).unwrap();
    for c in [read.coverage, listed.coverage] {
        assert!(c.degraded.expect("a note").contains("version 1"));
    }
}

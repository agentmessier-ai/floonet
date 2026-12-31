//! A search bounded by `since` reads each transcript from its end, so a
//! long-lived session costs its window, not its age. The answer must be the one
//! a read from byte 0 gives, so the reference here is the same adapter with the
//! backward read switched off.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tp_core::retrieval::{Query, Scope};
use tp_core::turn::{NormalizedTurn, ParseChunk, TitleSource};
use tp_ingest::adapter::{Adapter, SourceFile};
use tp_search::{Retrieval, ScanProvider};

const MACHINE: &str = "m-tail";
const SESSION: &str = "aaaaaaaa-1111-2222-3333-444444444444";
const NEEDLE: &str = "zebra";

/// Delegates everything but `line_ts`, whose default says "no timestamps to
/// walk by", so the scan reads from byte 0 exactly as it did before.
struct ForwardOnly(tp_ingest::adapter::decl::DeclAdapter);

impl Adapter for ForwardOnly {
    fn id(&self) -> &'static str {
        self.0.id()
    }
    fn unsupported_reason(&self, first_line: &str) -> Option<String> {
        self.0.unsupported_reason(first_line)
    }
    fn discover(&self, root: &Path) -> Result<Vec<SourceFile>> {
        self.0.discover(root)
    }
    fn parse_line(&self, line: &str) -> Option<NormalizedTurn> {
        self.0.parse_line(line)
    }
    fn cwd_of_line(&self, line: &str) -> Option<String> {
        self.0.cwd_of_line(line)
    }
    fn title_of_line(&self, line: &str) -> Option<(TitleSource, String)> {
        self.0.title_of_line(line)
    }
    fn parse_from(&self, path: &Path, offset: u64) -> Result<ParseChunk> {
        self.0.parse_from(path, offset)
    }
    fn locate_all(&self, root: &Path, native_id: &str) -> Result<Vec<SourceFile>> {
        self.0.locate_all(root, native_id)
    }
}

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp(ms / 1000, ((ms % 1000) * 1_000_000) as u32)
        .unwrap()
        .to_rfc3339()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn turn(n: usize, ts: Option<i64>, text: &str) -> String {
    let mut v = serde_json::json!({
        "type": if n.is_multiple_of(2) { "user" } else { "assistant" },
        "uuid": format!("u-{n}"),
        "cwd": "/work/demo",
        "message": {"content": text},
    });
    if let Some(ts) = ts {
        v["timestamp"] = serde_json::json!(rfc3339(ts));
    }
    format!("{v}\n")
}

/// A session ~2 MB long whose window is its last few hundred records. Every
/// line holds the needle, so only the window can tell a hit from a miss.
/// Near the window's start the stamps run out of order, the way a compaction
/// replay or a queued operation leaves them.
fn fixture(extra_head: &str) -> (tempfile::TempDir, PathBuf, Duration) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("projects");
    let proj = root.join("-work-demo");
    std::fs::create_dir_all(&proj).unwrap();
    let since = Duration::from_secs(3600);
    let start = now_ms() - since.as_millis() as i64; // the window's lower edge
    let min = 60_000;

    let mut body = String::from(extra_head);
    let mut n = 0;
    let pad = "x".repeat(80);
    for i in 0..16_000 {
        let ts = start - 3 * 3600 * 1000 + i;
        body.push_str(&turn(n, Some(ts), &format!("{NEEDLE} old {i} {pad}")));
        n += 1;
    }
    // (offset from the window start in minutes, text); `None` text is a
    // compaction marker. Negative offsets are outside the window, and sit
    // after in-window records, inside the slack.
    let edge: [(i64, Option<&str>); 12] = [
        (-8, Some("replayed before")),
        (1, Some("first inside")),
        (-5, Some("replayed between")),
        (2, Some("second inside")),
        (3, Some("third inside")),
        (4, None),
        (5, Some("after the marker")),
        (-1, Some("replayed late")),
        (6, Some("sixth inside")),
        (7, Some("seventh inside")),
        (-30, Some("a far older replay")),
        (8, Some("eighth inside")),
    ];
    for (off, text) in edge {
        let ts = start + off * min;
        match text {
            Some(t) => body.push_str(&turn(n, Some(ts), &format!("{NEEDLE} {t}"))),
            None => body.push_str(&format!(
                "{}\n",
                serde_json::json!({
                    "type": "system", "subtype": "compact_boundary",
                    "timestamp": rfc3339(ts), "uuid": "m-1",
                })
            )),
        }
        n += 1;
    }
    for i in 0..400 {
        let ts = start + 10 * min + i * 1000;
        body.push_str(&turn(n, Some(ts), &format!("{NEEDLE} recent {i} {pad}")));
        n += 1;
    }
    std::fs::write(proj.join(format!("{SESSION}.jsonl")), body).unwrap();
    (dir, root, since)
}

fn retrieval(root: &Path, forward_only: bool) -> Retrieval {
    let real = tp_ingest::builtin("claude_code");
    let adapter: Box<dyn Adapter> = if forward_only {
        Box::new(ForwardOnly(real))
    } else {
        Box::new(real)
    };
    Retrieval::new(Box::new(ScanProvider::new(
        MACHINE,
        vec![adapter],
        vec![("claude_code".to_string(), root.to_path_buf())],
    )))
}

fn scope(since: Duration) -> Scope {
    Scope {
        folder: None,
        since,
        runtimes: vec![],
        until: None,
    }
}

fn query(limit: usize) -> Query {
    Query {
        text: NEEDLE.to_string(),
        regex: false,
        include_thinking: false,
        limit,
        budget: None,
    }
}

/// Everything a caller sees of a search, as comparable text.
fn answer(r: &Retrieval, q: &Query, s: &Scope) -> Vec<String> {
    let got = r.search(q, s).unwrap();
    let mut out: Vec<String> = got
        .items
        .iter()
        .map(|h| {
            format!(
                "{:?} {:?} {:?} {:?} {:?} {} {:?} {:?}",
                h.at.session_id,
                h.at.ts,
                h.at.uuid,
                h.role,
                h.cwd,
                h.excerpt(),
                h.surface,
                h.sidechain
            )
        })
        .collect();
    out.push(format!(
        "truncated={} degraded={:?}",
        got.coverage.truncated, got.coverage.degraded
    ));
    out
}

#[test]
fn a_backward_read_answers_exactly_like_a_read_from_byte_zero() {
    let (_d, root, since) = fixture("");
    for limit in [1000, 6, 3] {
        let want = answer(&retrieval(&root, true), &query(limit), &scope(since));
        let got = answer(&retrieval(&root, false), &query(limit), &scope(since));
        // The window holds 8 + 400 matching records and the marker's
        // `superseded` split: a vacuous comparison would be an empty one.
        assert!(want.len() > 3, "reference found nothing: {want:?}");
        assert_eq!(got, want, "limit {limit}");
    }
    let all = answer(&retrieval(&root, true), &query(1000), &scope(since));
    assert!(
        all.iter().any(|l| l.contains("Superseded")) && all.iter().any(|l| l.contains("Current")),
        "the fixture must exercise both surfaces: {all:?}"
    );
}

/// Where the two reads are allowed to differ, pinned so it is a decision and
/// not an accident. A record with no timestamp cannot be placed in a window:
/// the read from byte 0 keeps it (the mtime prune stands in), the backward
/// read never gets to it in a head it did not open. This is also the proof the
/// head is skipped at all.
#[test]
fn the_old_head_of_a_long_session_is_not_read() {
    let unstamped = turn(99_999, None, &format!("{NEEDLE} unstamped head record"));
    let (_d, root, since) = fixture(&unstamped);
    let forward = answer(&retrieval(&root, true), &query(1000), &scope(since));
    let backward = answer(&retrieval(&root, false), &query(1000), &scope(since));
    assert!(
        forward.iter().any(|l| l.contains("u-99999")),
        "the reference keeps an unstamped record: {forward:?}"
    );
    assert!(
        !backward.iter().any(|l| l.contains("u-99999")),
        "the head was read: {backward:?}"
    );
    // Nothing else moved.
    let without = |v: &[String]| -> Vec<String> {
        v.iter()
            .filter(|l| !l.contains("u-99999"))
            .cloned()
            .collect()
    };
    assert_eq!(without(&backward), without(&forward));
}

/// The directory is stated once, at the head; a read that starts in the window
/// must still hand it to every hit.
#[test]
fn a_head_only_cwd_reaches_hits_read_from_the_tail() {
    let head = format!(
        "{}\n",
        serde_json::json!({"type": "queue-operation", "cwd": "/head/only"})
    );
    let (_d, root, since) = fixture(&head);
    let got = retrieval(&root, false)
        .search(&query(1000), &scope(since))
        .unwrap();
    assert!(!got.items.is_empty());
    assert!(got
        .items
        .iter()
        .all(|h| h.cwd.as_deref() == Some("/head/only")));
    assert_eq!(
        answer(&retrieval(&root, false), &query(1000), &scope(since)),
        answer(&retrieval(&root, true), &query(1000), &scope(since))
    );
}

/// Every shipped runtime stamps its records in time order, one per line, and
/// each says how: this is what lets the scan walk any of them backwards.
#[test]
fn every_shipped_runtime_reads_its_own_stamp() {
    let ms = 1_786_767_323_971_i64;
    let iso = rfc3339(ms);
    for (id, line) in [
        (
            "claude_code",
            format!(r#"{{"type":"user","timestamp":"{iso}"}}"#),
        ),
        ("pi", format!(r#"{{"type":"message","timestamp":"{iso}"}}"#)),
        (
            "codex",
            format!(r#"{{"type":"response_item","timestamp":"{iso}"}}"#),
        ),
        ("dsh", format!(r#"{{"type":"x","time":{ms}}}"#)),
    ] {
        assert_eq!(
            tp_ingest::builtin(id).line_ts(&line),
            Some(ms),
            "{id} could not read its own stamp"
        );
    }
    assert_eq!(tp_ingest::builtin("pi").line_ts("not json"), None);
}

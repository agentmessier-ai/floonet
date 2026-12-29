//! A search can be given a time budget. When it is spent the scan stops
//! opening files and says how far it got, instead of running to the end.

use std::path::{Path, PathBuf};
use std::time::Duration;
use tp_core::retrieval::{Query, Scope};
use tp_search::{Retrieval, ScanProvider};

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Four sessions, each holding the needle once, inside the window.
fn fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("projects");
    let proj = root.join("-work-demo");
    std::fs::create_dir_all(&proj).unwrap();
    for i in 0..4 {
        let line = serde_json::json!({
            "type": "user", "uuid": format!("u-{i}"), "cwd": "/work/demo",
            "timestamp": chrono::DateTime::from_timestamp_millis(now_ms() - 1000)
                .unwrap()
                .to_rfc3339(),
            "message": {"content": format!("budget needle {i}")},
        });
        std::fs::write(
            proj.join(format!("aaaaaaaa-0000-0000-0000-00000000000{i}.jsonl")),
            format!("{line}\n"),
        )
        .unwrap();
    }
    (dir, root)
}

fn search(root: &Path, budget: Option<Duration>) -> tp_core::Retrieved<tp_core::Hit> {
    let r = Retrieval::new(Box::new(ScanProvider::new(
        "m-budget",
        vec![Box::new(tp_ingest::builtin("claude_code"))],
        vec![("claude_code".to_string(), root.to_path_buf())],
    )));
    let scope = Scope {
        folder: None,
        since: Duration::from_secs(3600),
        runtimes: vec![],
        until: None,
    };
    let q = Query {
        text: "needle".to_string(),
        regex: false,
        include_thinking: false,
        limit: 100,
        budget,
    };
    r.search(&q, &scope).unwrap()
}

#[test]
fn a_spent_budget_stops_the_scan_and_says_how_far_it_got() {
    let (_d, root) = fixture();
    let got = search(&root, Some(Duration::ZERO));
    assert!(got.items.is_empty(), "no file should have been opened");
    assert!(got.coverage.truncated, "a cut-short scan must say so");
    let note = got.coverage.degraded.expect("the cause must be named");
    assert!(note.contains("time budget"), "{note}");
    assert!(note.contains("0 of 4"), "coverage of the file set: {note}");
}

#[test]
fn a_budget_that_is_not_spent_changes_nothing() {
    let (_d, root) = fixture();
    let free = search(&root, None);
    let roomy = search(&root, Some(Duration::from_secs(600)));
    assert_eq!(free.items.len(), 4);
    assert_eq!(roomy.items.len(), 4);
    assert!(!roomy.coverage.truncated);
    assert_eq!(roomy.coverage.degraded, None);
}

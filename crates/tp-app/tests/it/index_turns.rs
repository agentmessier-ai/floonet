//! `index::run` stores the kept turns: typed user text and assistant text,
//! nothing else, correctly under appends and re-reads. Transcripts are invented
//! and live in a temp directory handed to the Claude Code descriptor as its
//! root, so nothing here touches the machine's own sessions.

use std::path::{Path, PathBuf};
use tp_app::index::{run_with, IndexOptions};
use tp_db::Db;
use tp_ingest::adapter::decl::{DeclAdapter, DeclConfig};
use tp_ingest::adapter::Harness;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    db: Db,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("projects");
    std::fs::create_dir_all(root.join("-w-proj")).unwrap();
    let db = Db::open(&dir.path().join("teleport.db")).unwrap();
    db.ensure_self_machine("m1", "TestMac").unwrap();
    Fixture {
        _dir: dir,
        root,
        db,
    }
}

impl Fixture {
    fn transcript(&self) -> PathBuf {
        self.root
            .join("-w-proj/aaaaaaaa-0000-4000-8000-000000000001.jsonl")
    }

    fn index(&self) {
        self.index_stats();
    }

    fn index_stats(&self) -> tp_app::index::IndexStats {
        let mut cfg = DeclConfig::claude_code();
        cfg.root = Some(self.root.to_string_lossy().into_owned());
        let harness = Harness {
            id: cfg.id.clone(),
            name: "Claude Code".into(),
            root: self.root.clone(),
            capabilities: cfg.capabilities.clone(),
            adapter: Box::new(DeclAdapter::new(cfg)),
        };
        let opts = IndexOptions {
            check_missing: false,
            ..Default::default()
        };
        run_with(&self.db, "m1", &opts, vec![harness]).unwrap()
    }

    fn stored(&self) -> Vec<(i64, String, String)> {
        let mut stmt = self
            .db
            .conn()
            .prepare("SELECT seq, role, text FROM turn ORDER BY seq")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn texts(&self) -> Vec<String> {
        self.stored().into_iter().map(|(_, _, t)| t).collect()
    }

    fn session_counts(&self) -> (i64, i64, bool) {
        self.db
            .conn()
            .query_row(
                "SELECT turn_count, kept_turn_count, turns_truncated FROM session",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .unwrap()
    }
}

fn line(kind: &str, n: u32, sidechain: bool, message: &str) -> String {
    format!(
        "{{\"type\":\"{kind}\",\"uuid\":\"u{n}\",\"parentUuid\":null,\"isSidechain\":{sidechain},\
         \"sessionId\":\"aaaaaaaa-0000-4000-8000-000000000001\",\"cwd\":\"/w/proj\",\
         \"timestamp\":\"2026-01-01T00:00:{n:02}Z\",\"message\":{message}}}\n"
    )
}

fn user(n: u32, text: &str) -> String {
    line(
        "user",
        n,
        false,
        &format!("{{\"role\":\"user\",\"content\":\"{text}\"}}"),
    )
}

fn assistant(n: u32, text: &str) -> String {
    line(
        "assistant",
        n,
        false,
        &format!(
            "{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{text}\"}}]}}"
        ),
    )
}

fn append(path: &Path, body: &str) {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(body.as_bytes()).unwrap();
}

#[test]
fn only_typed_user_text_and_assistant_text_are_stored() {
    let fx = fixture();
    let mixed = line(
        "assistant",
        2,
        false,
        "{\"role\":\"assistant\",\"content\":[\
         {\"type\":\"thinking\",\"thinking\":\"private-reasoning-marker\"},\
         {\"type\":\"text\",\"text\":\"Use the quartz scheduler.\"},\
         {\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"ToolNameMarker\",\"input\":{\"command\":\"ls\"}}]}",
    );
    let tool_result = line(
        "user",
        3,
        false,
        "{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\
         \"content\":\"tool-output-marker\"}]}",
    );
    let injected = user(4, "<system-reminder>reminder-marker</system-reminder>");
    let sidechain = line(
        "assistant",
        5,
        true,
        "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"subagent-marker\"}]}",
    );
    append(
        &fx.transcript(),
        &[
            user(1, "how do I tune the zebrafish pipeline"),
            mixed,
            tool_result,
            injected,
            sidechain,
            assistant(6, "Then raise the batch size."),
        ]
        .concat(),
    );
    fx.index();

    assert_eq!(
        fx.stored(),
        vec![
            (
                0,
                "user".into(),
                "how do I tune the zebrafish pipeline".into()
            ),
            (1, "assistant".into(), "Use the quartz scheduler.".into()),
            (5, "assistant".into(), "Then raise the batch size.".into()),
        ]
    );
    let (thinking, tools, source): (Option<String>, Option<String>, String) = fx
        .db
        .conn()
        .query_row(
            "SELECT thinking, tool_calls, source FROM turn WHERE seq = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((thinking, tools, source.as_str()), (None, None, "scan"));
    // Six parsed, three kept.
    assert_eq!(fx.session_counts(), (6, 3, false));
}

#[test]
fn an_append_continues_the_sequence_and_a_repeated_input_is_stored_once() {
    let fx = fixture();
    append(
        &fx.transcript(),
        &[user(1, "first ask"), assistant(2, "first answer")].concat(),
    );
    fx.index();
    append(
        &fx.transcript(),
        &[
            user(3, "first ask"),
            assistant(4, "second answer"),
            user(5, "third ask"),
        ]
        .concat(),
    );
    fx.index();

    assert_eq!(
        fx.stored()
            .into_iter()
            .map(|(s, _, t)| (s, t))
            .collect::<Vec<_>>(),
        vec![
            (0, "first ask".into()),
            (1, "first answer".into()),
            (3, "second answer".into()),
            (4, "third ask".into()),
        ]
    );
    assert_eq!(fx.session_counts(), (5, 4, false));
}

#[test]
fn a_file_that_shrank_is_read_again_and_replaces_the_stored_turns() {
    let fx = fixture();
    append(
        &fx.transcript(),
        &[
            user(1, "an original question about parquet files"),
            assistant(2, "an original answer, long enough to make the file big"),
            user(3, "another question that fills the file"),
        ]
        .concat(),
    );
    fx.index();
    assert_eq!(fx.stored().len(), 3);

    std::fs::write(fx.transcript(), user(1, "a short rewrite")).unwrap();
    fx.index();

    assert_eq!(fx.texts(), vec!["a short rewrite".to_string()]);
    assert_eq!(fx.session_counts(), (1, 1, false));
    let fts: i64 = fx
        .db
        .conn()
        .query_row(
            "SELECT count(*) FROM turn_fts WHERE turn_fts MATCH '\"parquet\"'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts, 0, "a replaced turn is still searchable");
}

#[test]
fn a_session_over_the_cap_keeps_its_first_and_latest_turns_and_says_so() {
    let fx = fixture();
    let mut body = String::new();
    // 30 turns of 8 KiB each, 240 KiB against a 100 KiB cap. The marker leads
    // each turn so they differ.
    for n in 1..=30u32 {
        body.push_str(&user(n, &format!("turn-{n:02} {}", "z".repeat(8 * 1024))));
    }
    append(&fx.transcript(), &body);
    fx.index();

    let texts = fx.texts();
    assert!(texts[0].starts_with("turn-01 "), "the premise was dropped");
    assert!(texts.last().unwrap().starts_with("turn-30 "));
    let bytes: usize = texts.iter().map(|t| t.len()).sum();
    assert!(bytes <= 100 * 1024, "kept {bytes} bytes");
    assert!(texts.len() < 30);
    let (parsed, kept, truncated) = fx.session_counts();
    assert_eq!((parsed, kept as usize, truncated), (30, texts.len(), true));
}

/// An observer is skipped on its first pass and its position advanced. The
/// pass that finds it grown reads only the new bytes, which carry no `cwd`, so
/// the first-pass check cannot fire again; it must not become a session now.
#[test]
fn a_skipped_observer_does_not_appear_when_it_grows() {
    let fx = fixture();
    let frame = "[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT] observe this";
    append(&fx.transcript(), &user(1, frame));
    fx.index();
    append(
        &fx.transcript(),
        &assistant(2, "an observation worth nothing"),
    );
    fx.index();

    let sessions: i64 = fx
        .db
        .conn()
        .query_row("SELECT count(*) FROM session", [], |r| r.get(0))
        .unwrap();
    assert_eq!((sessions, fx.stored().len()), (0, 0));
}

fn topic_hits(fx: &Fixture, q: &str) -> usize {
    // The broadest of them.
    let exprs = tp_app::index::match_expressions(q).unwrap();
    tp_db::index::search(fx.db.conn(), exprs.last().unwrap(), 10)
        .unwrap()
        .len()
}

fn search_text(fx: &Fixture) -> Option<String> {
    fx.db
        .conn()
        .query_row("SELECT search_text FROM session", [], |r| r.get(0))
        .unwrap()
}

/// The measured failure: a topic of three words found nothing, with 27 turns
/// holding all three.
#[test]
fn the_words_of_a_topic_are_found_in_any_order_but_all_in_one_turn() {
    let fx = fixture();
    append(
        &fx.transcript(),
        &(user(1, "the inbox never saw a wake from codex")
            + &assistant(1, "looking at the parquet file")),
    );
    fx.index();
    assert_eq!(topic_hits(&fx, "codex inbox wake"), 1);
    assert_eq!(topic_hits(&fx, "codex inbox zebra"), 0, "every word counts");
    assert_eq!(topic_hits(&fx, "codex parquet"), 0, "in the same turn");
}

/// The measured failure: a topic raised after the first few turns was outside
/// the 2000-character excerpt.
#[test]
fn a_topic_discussed_late_in_a_long_session_is_found() {
    let fx = fixture();
    let mut body = String::new();
    for n in 1..=40u32 {
        body.push_str(&user(n, &format!("question number {n} about parquet")));
        let answer = if n == 35 {
            "The narwhal allocator is the culprit.".to_string()
        } else {
            format!("answer number {n}")
        };
        body.push_str(&assistant(n, &answer));
    }
    append(&fx.transcript(), &body);
    fx.index();

    assert_eq!(topic_hits(&fx, "narwhal"), 1);
    assert_eq!(topic_hits(&fx, "manatee"), 0);
}

/// The turns hold the text now, so the excerpt is not written. One written by
/// an earlier version is dropped when the transcript is read from the start
/// (the turns replace it) and kept when it is not.
#[test]
fn the_excerpt_is_not_written_and_a_reread_retires_an_old_one() {
    let fx = fixture();
    append(&fx.transcript(), &user(1, "a question about parquet files"));
    fx.index();
    assert_eq!(search_text(&fx), None);

    fx.db
        .conn()
        .execute("UPDATE session SET search_text = 'legacy excerpt'", [])
        .unwrap();
    append(&fx.transcript(), &assistant(2, "an answer, appended"));
    fx.index();
    assert_eq!(search_text(&fx).as_deref(), Some("legacy excerpt"));

    std::fs::write(fx.transcript(), user(1, "short")).unwrap();
    fx.index();
    assert_eq!(
        search_text(&fx),
        None,
        "the stored turns replace the excerpt"
    );
}

/// A session whose transcript is gone and was indexed before turns were kept
/// has nothing but its excerpt. It must stay findable.
#[test]
fn a_gone_session_keeps_a_legacy_excerpt_searchable() {
    let fx = fixture();
    append(&fx.transcript(), &user(1, "a question about parquet files"));
    fx.index();
    fx.db.conn().execute("DELETE FROM turn", []).unwrap();
    fx.db
        .conn()
        .execute(
            "UPDATE session SET search_text = 'discussed the heron cache'",
            [],
        )
        .unwrap();
    let id: String = fx
        .db
        .conn()
        .query_row("SELECT id FROM session", [], |r| r.get(0))
        .unwrap();
    tp_db::index::rebuild_fts(fx.db.conn(), &id).unwrap();
    std::fs::remove_file(fx.transcript()).unwrap();
    let opts = IndexOptions {
        check_missing: true,
        ..Default::default()
    };
    run_with(&fx.db, "m1", &opts, Vec::new()).unwrap();

    assert_eq!(topic_hits(&fx, "heron cache"), 1);
}

/// Mark a line the way Claude Code does: `entrypoint` is `cli` for a person at
/// a terminal and `sdk-cli` for `claude -p` and Agent SDK runs.
fn tag(line: &str, entrypoint: &str) -> String {
    line.replacen("{", &format!("{{\"entrypoint\":\"{entrypoint}\","), 1)
}

fn origin(fx: &Fixture) -> String {
    fx.db
        .conn()
        .query_row("SELECT origin FROM session", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_programmatic_session_keeps_its_row_and_stores_no_text() {
    let fx = fixture();
    append(
        &fx.transcript(),
        &[
            tag(&user(1, "grade this essay about herons"), "sdk-cli"),
            tag(&assistant(2, "the essay earns a pass"), "sdk-cli"),
        ]
        .concat(),
    );
    fx.index();

    assert_eq!(origin(&fx), "programmatic");
    assert!(fx.stored().is_empty(), "text of a programmatic run stored");
    let (title, premise, turns, kept): (Option<String>, Option<String>, i64, i64) = fx
        .db
        .conn()
        .query_row(
            "SELECT title, premise, turn_count, kept_turn_count FROM session",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(title.as_deref(), Some("grade this essay about herons"));
    assert_eq!(premise, None, "a program's ask is not kept");
    assert_eq!((turns, kept), (2, 0));
    assert_eq!(
        topic_hits(&fx, "essay about herons"),
        0,
        "a programmatic session is in the full-text index"
    );

    // A later chunk carries the marker too, but a runtime that states it once
    // (codex) does not: the stored verdict decides, not the chunk.
    append(&fx.transcript(), &assistant(3, "and a second thought"));
    fx.index();
    assert_eq!(origin(&fx), "programmatic");
    assert!(fx.stored().is_empty());
    assert_eq!(fx.session_counts().0, 3);
}

#[test]
fn an_interactive_session_is_stored_as_before() {
    let fx = fixture();
    append(
        &fx.transcript(),
        &[
            tag(&user(1, "how do I tune the zebrafish pipeline"), "cli"),
            tag(&assistant(2, "raise the batch size"), "cli"),
        ]
        .concat(),
    );
    fx.index();
    assert_eq!(origin(&fx), "interactive");
    assert_eq!(fx.stored().len(), 2);
}

/// What migration 0026 sets up: the session is already stored as interactive
/// with its text, the scan position is gone, and the next pass reads the file
/// and finds it was a program.
#[test]
fn reading_a_stored_session_again_drops_its_text_when_the_file_says_programmatic() {
    let fx = fixture();
    append(
        &fx.transcript(),
        &[
            tag(&user(1, "grade this essay about herons"), "sdk-cli"),
            tag(&assistant(2, "the essay earns a pass"), "sdk-cli"),
        ]
        .concat(),
    );
    fx.index();
    let id: String = fx
        .db
        .conn()
        .query_row("SELECT id FROM session", [], |r| r.get(0))
        .unwrap();
    fx.db
        .conn()
        .execute_batch(&format!(
            "DELETE FROM turn;
             UPDATE session SET origin = 'interactive', kept_turn_count = 1;
             INSERT INTO turn(session_id, seq, role, text, content_hash, source)
               VALUES ('{id}', 1, 'user', 'grade this essay about herons', 'h', 'scan');
             DELETE FROM scan_state;"
        ))
        .unwrap();
    assert_eq!(fx.stored().len(), 1);

    fx.index();
    assert_eq!(origin(&fx), "programmatic");
    assert!(
        fx.stored().is_empty(),
        "the stored text outlived the verdict"
    );
    // Nothing of it is searchable any more: not the words, not the title (the
    // ask), and its FTS row is gone.
    assert_eq!(
        topic_hits(&fx, "earns a pass"),
        0,
        "the text is still found"
    );
    assert_eq!(topic_hits(&fx, "essay about herons"), 0);
    assert_eq!(fx.session_counts().1, 0);
    let (fts_rowid, fts_rows): (Option<i64>, i64) = fx
        .db
        .conn()
        .query_row(
            "SELECT fts_rowid, (SELECT count(*) FROM session_fts) FROM session",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((fts_rowid, fts_rows), (None, 0));
}

#[test]
fn a_programmatic_session_keeps_at_most_eighty_characters_of_title() {
    let fx = fixture();
    let ask = format!("grade this essay {}", "about herons ".repeat(40));
    append(
        &fx.transcript(),
        &[
            tag(&user(1, &ask), "sdk-cli"),
            tag(&assistant(2, "a pass"), "sdk-cli"),
        ]
        .concat(),
    );
    fx.index();
    let n: i64 = fx
        .db
        .conn()
        .query_row("SELECT length(title) FROM session", [], |r| r.get(0))
        .unwrap();
    assert!(n > 0 && n <= 80, "title is {n} characters");
}

/// The title and the premise are cut from the first user message, which is
/// where a key gets pasted. They are stored and served like any turn, so they
/// pass the same scrub.
#[test]
fn a_secret_in_the_opening_message_is_not_stored_in_the_title_or_premise() {
    let fx = fixture();
    let secret = "whsec_AbCdEfGhIjKlMnOpQrStUvWx1234";
    append(
        &fx.transcript(),
        &[
            tag(
                &user(1, &format!("verify the hook with {secret} please")),
                "cli",
            ),
            tag(&assistant(2, "done"), "cli"),
        ]
        .concat(),
    );
    fx.index();
    let (title, premise): (Option<String>, Option<String>) = fx
        .db
        .conn()
        .query_row("SELECT title, premise FROM session", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let fts: String = fx
        .db
        .conn()
        .query_row("SELECT title FROM session_fts", [], |r| r.get(0))
        .unwrap();
    for (name, stored) in [
        ("title", title.unwrap()),
        ("premise", premise.unwrap()),
        ("session_fts", fts),
    ] {
        assert!(!stored.contains(secret), "{name} kept the secret: {stored}");
        assert!(stored.contains("[redacted:"), "{name}: {stored}");
    }
}

/// Rows stored before the title and premise were scrubbed are scrubbed in
/// place, once: a session whose transcript is gone cannot be read again, so
/// re-indexing would not reach it.
#[test]
fn text_stored_before_the_scrub_is_scrubbed_in_place_once() {
    let fx = fixture();
    append(&fx.transcript(), &user(1, "a question about parquet files"));
    fx.index();
    let secret = "whsec_AbCdEfGhIjKlMnOpQrStUvWx1234";
    let raw = format!("rotate {secret} today");
    fx.db
        .conn()
        .execute(
            "UPDATE session SET title = ?1, premise = ?1, search_text = ?1",
            [&raw],
        )
        .unwrap();
    let id: String = fx
        .db
        .conn()
        .query_row("SELECT id FROM session", [], |r| r.get(0))
        .unwrap();
    tp_db::index::rebuild_fts(fx.db.conn(), &id).unwrap();
    // As on an install that predates the scrub: the pass has not run.
    fx.db
        .conn()
        .execute("DELETE FROM schema_migration WHERE name LIKE 'data:%'", [])
        .unwrap();
    std::fs::remove_file(fx.transcript()).unwrap();

    run_with(&fx.db, "m1", &IndexOptions::default(), Vec::new()).unwrap();

    let stored: Vec<String> = fx
        .db
        .conn()
        .prepare(
            "SELECT title FROM session UNION ALL SELECT premise FROM session
             UNION ALL SELECT search_text FROM session
             UNION ALL SELECT title FROM session_fts
             UNION ALL SELECT search_text FROM session_fts",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(stored.len(), 5);
    for s in &stored {
        assert!(!s.contains(secret) && s.contains("[redacted:"), "{s}");
    }
    assert_eq!(topic_hits(&fx, "rotate"), 1, "still findable by its title");

    // Once: a later raw value is the indexer's to prevent, not this pass's to
    // hunt for on every cycle.
    fx.db
        .conn()
        .execute("UPDATE session SET premise = ?1", [&raw])
        .unwrap();
    run_with(&fx.db, "m1", &IndexOptions::default(), Vec::new()).unwrap();
    let premise: String = fx
        .db
        .conn()
        .query_row("SELECT premise FROM session", [], |r| r.get(0))
        .unwrap();
    assert_eq!(premise, raw);
}

/// A transcript with nothing conversational in it yet is read once, not once
/// per cycle: such files only accumulate, and re-reading all of them each
/// cycle ends with the cycle's whole budget spent on files that say nothing.
#[test]
fn a_file_with_no_turns_yet_is_not_read_again_until_it_changes() {
    let fx = fixture();
    let silent = "{\"type\":\"mode\",\"sessionId\":\"aaaaaaaa-0000-4000-8000-000000000001\"}\n";
    append(&fx.transcript(), silent);
    assert_eq!(fx.index_stats().files_parsed, 1);
    assert_eq!(fx.index_stats().files_parsed, 0, "read again unchanged");

    // It still becomes a session the moment it speaks.
    append(&fx.transcript(), &user(1, "where does the ibis cache live"));
    assert_eq!(fx.index_stats().files_parsed, 1);
    assert_eq!(fx.texts(), vec!["where does the ibis cache live"]);
}

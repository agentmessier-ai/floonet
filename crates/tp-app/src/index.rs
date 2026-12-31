//! Build and refresh the session index from the runtimes' own transcripts.
//!
//! This is the scan half of the session index (README.md, "The session
//! index"): it reads each
//! transcript incrementally and writes what a locate query needs — identity,
//! where it ran, what it was asked, the turns worth keeping, and whether its
//! source still exists. It stores the conversation's text and nothing around it:
//! no tool calls or results, no thinking.

use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use tp_core::turn::Role;
use tp_db::index::{self as db_index, ScanState, SessionIndexInput};
use tp_db::Db;
use tp_ingest::adapter::SourceFile;

#[derive(Debug, Default, Clone)]
pub struct IndexOptions {
    /// Stop after this many files across all runtimes. The first pass over a
    /// large corpus should be a series of bounded runs, not one long one.
    pub limit: Option<usize>,
    /// Only this runtime id. Used by tests and by a targeted re-index.
    pub runtime: Option<String>,
    /// Check every indexed session's source_path and flip `content_available`
    /// when it has gone. Off for a quick run; on by default in the CLI.
    pub check_missing: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct IndexStats {
    pub files_seen: usize,
    pub files_parsed: usize,
    pub files_unchanged: usize,
    pub files_skipped: usize,
    pub sessions: usize,
    pub turns: usize,
    pub content_missing: usize,
}

pub fn run(db: &Db, machine_id: &str, opts: &IndexOptions) -> Result<IndexStats> {
    run_with(db, machine_id, opts, tp_ingest::adapter::all_runtimes())
}

/// Titles and premises were stored unscrubbed until the indexer learned to
/// scrub them. The rows already written are fixed in place rather than by
/// reading the transcripts again: a session whose transcript is gone has only
/// its row. Once, and all or nothing.
fn scrub_stored_text_once(db: &Db) -> Result<()> {
    // Named after the rules it applied; a change to them is a new pass.
    const PASS: &str = "0002_scrub_session_text";
    if db_index::data_pass_done(db.conn(), PASS)? {
        return Ok(());
    }
    let scrub = |s: &Option<String>| s.as_deref().map(tp_ingest::redact::scrub);
    // Immediate: it reads the whole store before its first write, and a deferred
    // transaction fails if any other process wrote in between.
    let tx = db.immediate()?;
    let n = db_index::rewrite_stored_text(&tx, |old| {
        let new = db_index::StoredText {
            id: old.id.clone(),
            title: scrub(&old.title),
            premise: scrub(&old.premise),
            search_text: scrub(&old.search_text),
        };
        let same = new.title == old.title
            && new.premise == old.premise
            && new.search_text == old.search_text;
        (!same).then_some(new)
    })?;
    // Every rule added since the turns were stored looks for one of these.
    let markers = ["PRIVATE KEY", "sk-", "://", "<bash-std"];
    let n = n + db_index::rewrite_turns(&tx, &markers, |role, old| {
        if role == "user" && typed(old).is_none() {
            return Some(None);
        }
        let new = tp_ingest::redact::scrub(old);
        (new != old).then_some(Some(new))
    })?;
    db_index::mark_data_pass(&tx, PASS)?;
    tx.commit()?;
    if n > 0 {
        tp_core::log_info!("index: redacted stored text in {n} row(s)");
    }
    Ok(())
}

/// `run` over a given set of runtimes, so a test can point one at a directory
/// of invented transcripts instead of the machine's own.
pub fn run_with(
    db: &Db,
    machine_id: &str,
    opts: &IndexOptions,
    harnesses: Vec<tp_ingest::adapter::Harness>,
) -> Result<IndexStats> {
    let mut stats = IndexStats::default();
    let now = tp_core::now_ms().get();
    scrub_stored_text_once(db)?;
    let mut failed = 0;
    for harness in harnesses {
        if opts.runtime.as_deref().is_some_and(|r| r != harness.id) {
            continue;
        }
        if !harness.root.is_dir() {
            continue;
        }
        db.ensure_runtime(&harness.id, &harness.root.to_string_lossy())?;
        let files = match harness.adapter.discover(&harness.root) {
            Ok(f) => f,
            Err(e) => {
                tp_core::log_warn!("index: cannot enumerate {}: {e:#}", harness.root.display());
                continue;
            }
        };
        for files in by_session(files) {
            // Parsed, not seen: a batched backfill re-walks the whole tree on
            // every run, and unchanged files must not consume the budget or
            // the batches would stop at the same place forever.
            if opts.limit.is_some_and(|l| stats.files_parsed >= l) {
                return finish(db, opts, stats);
            }
            stats.files_seen += files.len();
            // One session that cannot be stored must not cost the others
            // theirs; when none can, the fault is not in the session.
            match index_session(db, machine_id, &harness, &files, now, &mut stats) {
                Ok(()) => failed = 0,
                Err(e) if failed < MAX_FAILURES => {
                    failed += 1;
                    stats.files_skipped += files.len();
                    tp_core::log_warn!("index: {}: {e:#}", files[0].path.display());
                }
                Err(e) => return Err(e),
            }
        }
    }
    finish(db, opts, stats)
}

/// Failures in a row before the pass gives up.
const MAX_FAILURES: usize = 20;

/// The files of each session, in the order they were found. Usually one; a
/// project folder that was copied and worked in on both sides makes two, each
/// with turns the other lacks.
fn by_session(files: Vec<SourceFile>) -> Vec<Vec<SourceFile>> {
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Vec<SourceFile>> = Vec::new();
    for f in files {
        match at.get(&f.native_id) {
            Some(&i) => out[i].push(f),
            None => {
                at.insert(f.native_id.clone(), out.len());
                out.push(vec![f]);
            }
        }
    }
    out
}

/// What stood before a scan position; see `source::bytes_before`.
fn mark(path: &Path, offset: u64) -> Option<String> {
    let before = tp_ingest::source::bytes_before(path, offset)?;
    Some(blake3::hash(&before).to_hex()[..16].to_string())
}

fn index_session(
    db: &Db,
    machine_id: &str,
    harness: &tp_ingest::adapter::Harness,
    files: &[SourceFile],
    now: i64,
    stats: &mut IndexStats,
) -> Result<()> {
    let native_id = &files[0].native_id;
    let session_id = format!("{machine_id}/{}/{native_id}", harness.id);
    // Keyed by inode, and inodes are reused (quickly on ext4): a new
    // transcript can find a dead file's position under its number.
    // A position that belongs to another session is not ours.
    let positions = |conn: &tp_db::DbConnection| -> Result<Vec<Option<ScanState>>> {
        files
            .iter()
            .map(
                |f| Ok(db_index::scan_state(conn, f.inode)?.filter(|p| p.session_id == session_id)),
            )
            .collect()
    };
    let prior = positions(db.conn())?;
    let unchanged = files.iter().zip(&prior).all(|(f, p)| {
        p.as_ref()
            .is_some_and(|p| p.mtime_ms == Some(f.mtime_ms) && p.size == Some(f.size))
    });
    for (f, p) in files.iter().zip(&prior) {
        let path = f.path.to_string_lossy();
        if let Some(p) = p.as_ref().filter(|p| p.source_path != path) {
            db_index::transcript_moved(db.conn(), f.inode, &p.source_path, &path)?;
        }
    }
    if unchanged {
        stats.files_unchanged += files.len();
        return Ok(());
    }

    let known = db_index::session_exists(db.conn(), &session_id)?;
    let (mut offset, mut prior_seq) = match (files, prior.as_slice()) {
        // A position with no session row is a file that was looked at and
        // left out (an observer, which only its first bytes give away).
        // Later bytes carry no `cwd`, so read it from the start again and
        // let the same check decide. Truncated, rotated, rewritten in place:
        // from the start too, and counted from the start.
        ([f], [Some(p)])
            if known
                && p.byte_offset <= f.size
                && (p.mark.is_none() || p.mark == mark(&f.path, p.byte_offset)) =>
        {
            (p.byte_offset, p.last_seq)
        }
        // Several files are read whole each time: turns interleave, and a
        // position in one says nothing about the others.
        _ => (0, 0),
    };
    if offset == 0 {
        for f in files {
            let first = tp_ingest::source::first_line(&f.path).unwrap_or_default();
            if let Some(why) = harness.adapter.unsupported_reason(&first) {
                stats.files_skipped += files.len();
                tp_core::log_warn!("index: {}: {why}", f.path.display());
                return Ok(());
            }
        }
    }
    let (mut chunk, mut ends) = match read(harness, files, offset) {
        Ok(c) => c,
        Err(e) => {
            stats.files_skipped += files.len();
            tp_core::log_warn!("index: {}: {e:#}", files[0].path.display());
            return Ok(());
        }
    };
    if offset > 0 && chunk.meta.interactive && db_index::is_programmatic(db.conn(), &session_id)? {
        // A person took over what a program started: what was left out of the
        // index is theirs now.
        (offset, prior_seq) = (0, 0);
        (chunk, ends) = read(harness, files, 0)?;
    }
    stats.files_parsed += files.len();
    let last_seq = prior_seq + chunk.turns.len() as i64;
    let set_positions = |conn: &tp_db::DbConnection, keep_place: bool| -> Result<()> {
        for (f, end) in files.iter().zip(&ends) {
            let byte_offset = if keep_place { *end } else { 0 };
            db_index::set_scan_state(
                conn,
                f.inode,
                &ScanState {
                    source_path: f.path.to_string_lossy().into_owned(),
                    session_id: session_id.clone(),
                    byte_offset,
                    last_seq,
                    mtime_ms: Some(f.mtime_ms),
                    size: Some(f.size),
                    mark: mark(&f.path, byte_offset),
                },
            )?;
        }
        Ok(())
    };

    if chunk.turns.is_empty() {
        // A later chunk with nothing conversational still advances the
        // position. A first chunk with nothing is a session that has
        // not spoken yet (or is not a conversation): it gets no row,
        // and a position at byte 0 that records what the file looked
        // like, so it is read again when it grows and not before.
        // Without one, every such file was read on every cycle.
        set_positions(db.conn(), offset > 0)?;
        if offset == 0 {
            stats.files_skipped += files.len();
        }
        return Ok(());
    }

    let premise = if offset == 0 {
        chunk
            .turns
            .iter()
            .filter(|t| t.role == Role::User && !t.prov.not_typed)
            .find_map(|t| typed(&t.text))
            // Scrubbed before the cut, so the cut cannot shorten a
            // secret past what its pattern recognizes.
            .map(|t| cap(&tp_ingest::redact::scrub(t), 512))
    } else {
        None
    };
    let meta = &chunk.meta;
    // `.claude-mem` observer sessions quote the user's request inside
    // their own premise, so they match every query for something the
    // user actually asked. They are not a conversation the user is
    // looking for; indexing them makes the index lie about relevance.
    let first_user_text = if offset == 0 {
        chunk
            .turns
            .iter()
            .find(|t| t.role == Role::User && !t.text.trim().is_empty())
            .map(|t| t.text.as_str())
    } else {
        None
    };
    if is_internal(meta.cwd.as_deref(), first_user_text) {
        set_positions(db.conn(), true)?;
        stats.files_skipped += files.len();
        return Ok(());
    }
    // A later chunk goes by what the first pass found.
    let programmatic = if offset == 0 {
        meta.programmatic
    } else {
        db_index::is_programmatic(db.conn(), &session_id)?
    };
    let scrubbed = |t: &Option<String>| t.as_deref().map(tp_ingest::redact::scrub);
    let title_user = scrubbed(&meta.title_user);
    let title = chunk_title(meta, offset);
    let first_ts = chunk.turns.iter().filter_map(|t| t.ts).min();
    let last_ts = chunk.turns.iter().filter_map(|t| t.ts).max();
    let started_at = meta.started_at.or(first_ts);
    let newest = files.iter().max_by_key(|f| f.mtime_ms).unwrap_or(&files[0]);
    // One commit per session rather than one per statement: the first
    // pass is 231k files, and a commit each is most of its time. The
    // transaction is per session, so the writer is released between them
    // and fld can interleave. Immediate, because another pass (`fl index`
    // beside the daemon's) may have stored the same turns since `prior` was
    // read, and the counters below add to what is there.
    let tx = db.immediate()?;
    if positions(&tx)? != prior {
        stats.files_unchanged += files.len();
        return Ok(());
    }
    db_index::upsert_session(
        &tx,
        &SessionIndexInput {
            id: &session_id,
            machine_id,
            runtime_id: &harness.id,
            native_id,
            cwd: meta.cwd.as_deref(),
            title_user: title_user.as_deref(),
            title: title.as_deref(),
            source_path: &newest.path.to_string_lossy(),
            started_at,
            last_turn_at: last_ts,
            turn_delta: chunk.turns.len() as i64,
            from_start: offset == 0,
            premise: premise.as_deref(),
            programmatic,
            indexed_at: now,
        },
    )?;

    // A programmatic run is a locator, not a conversation: its row
    // stays, its text is not stored. A pass from byte 0 still runs the
    // store with nothing, which drops what an earlier pass wrote.
    let kept = if programmatic {
        Vec::new()
    } else {
        kept_turns(&chunk.turns, prior_seq)
    };
    let rows: Vec<db_index::KeptTurn<'_>> = kept
        .iter()
        .map(|k| db_index::KeptTurn {
            seq: k.seq,
            role: k.role,
            ts: k.ts,
            text: &k.text,
            content_hash: &k.hash,
        })
        .collect();
    if !programmatic || offset == 0 {
        db_index::store_turns(&tx, &session_id, offset == 0, &rows)?;
    }

    db_index::rebuild_fts(&tx, &session_id)?;
    set_positions(&tx, true)?;
    tx.commit()?;
    stats.sessions += 1;
    stats.turns += chunk.turns.len();
    Ok(())
}

/// The turns of a session's files from `offset`, and where each file ended.
/// Of several files, in the order they were said.
fn read(
    harness: &tp_ingest::adapter::Harness,
    files: &[SourceFile],
    offset: u64,
) -> Result<(tp_core::turn::ParseChunk, Vec<u64>)> {
    let mut chunk = harness.adapter.parse_from(&files[0].path, offset)?;
    let mut ends = vec![chunk.new_offset];
    for f in &files[1..] {
        let more = harness.adapter.parse_from(&f.path, 0)?;
        ends.push(more.new_offset);
        chunk.turns.extend(more.turns);
        let (into, from) = (&mut chunk.meta, more.meta);
        into.interactive |= from.interactive;
        into.programmatic = (into.programmatic || from.programmatic) && !into.interactive;
        into.cwd = into.cwd.take().or(from.cwd);
        into.title_user = into.title_user.take().or(from.title_user);
        into.title_ai = into.title_ai.take().or(from.title_ai);
        into.title_derived = into.title_derived.take().or(from.title_derived);
        into.started_at = into.started_at.into_iter().chain(from.started_at).min();
    }
    if files.len() > 1 {
        chunk.turns.sort_by_key(|t| t.ts);
    }
    Ok((chunk, ends))
}

fn finish(db: &Db, opts: &IndexOptions, mut stats: IndexStats) -> Result<IndexStats> {
    if opts.check_missing {
        for (session_id, path, was_there) in db_index::sessions_with_source(db.conn())? {
            // A folder that cannot be read says nothing about the file in it.
            let Ok(there) = Path::new(&path).try_exists() else {
                continue;
            };
            if there != was_there {
                db_index::set_content_available(db.conn(), &session_id, there)?;
                stats.content_missing += usize::from(!there);
            }
        }
    }
    Ok(stats)
}

struct Kept {
    seq: i64,
    role: &'static str,
    ts: Option<i64>,
    text: String,
    hash: String,
}

/// The structural filter of the session index ("kept turns"): what the
/// operator typed and what the assistant said, and nothing else. The adapter
/// has already left tool calls, tool results and thinking out of `text`; this
/// drops turns with no text, subagent turns and injected frames. `seq` is the
/// turn's position in the parsed stream, so it lines up with `scan_state`.
/// Text is scrubbed before it is hashed or stored.
fn kept_turns(turns: &[tp_core::turn::NormalizedTurn], base_seq: i64) -> Vec<Kept> {
    let mut out = Vec::new();
    for (i, t) in turns.iter().enumerate() {
        if t.prov.sidechain || t.prov.not_typed || t.text.trim().is_empty() {
            continue;
        }
        let (role, said) = match t.role {
            Role::User => match typed(&t.text) {
                Some(said) => ("user", said),
                None => continue,
            },
            Role::Assistant => ("assistant", t.text.as_str()),
        };
        let text = tp_ingest::redact::scrub(said.trim());
        let mut hasher = blake3::Hasher::new();
        hasher.update(role.as_bytes());
        hasher.update(&[0]);
        hasher.update(text.as_bytes());
        out.push(Kept {
            seq: base_seq + i as i64,
            role,
            ts: t.ts,
            hash: hasher.finalize().to_hex()[..32].to_string(),
            text,
        });
    }
    out
}

/// What the operator said in a user turn, or `None` when the runtime or
/// another plugin put all of it there. Indexing that makes every session's
/// terms look alike: the floonet inbox prompt alone contributes "task, output,
/// tool, inbox, summary, reply" to every session that ever received a message.
fn typed(text: &str) -> Option<&str> {
    const REMINDER: (&str, &str) = ("<system-reminder", "</system-reminder>");
    let mut t = text.trim_start();
    // A reminder can stand in front of what was typed, in the same turn.
    while t.starts_with(REMINDER.0) {
        let end = t.find(REMINDER.1)? + REMINDER.1.len();
        t = t[end..].trim_start();
    }
    let injected = [
        "[MESSAGE FROM NON-USER",
        "Check your floonet inbox",
        "This session is being continued",
        "<local-command-caveat",
        "<local-command-stdout",
        "<local-command-stderr",
        "<bash-stdout",
        "<bash-stderr",
        "<command-name",
        "Caveat: The messages below were generated by the user",
    ]
    .iter()
    .any(|p| t.starts_with(p));
    (!injected && !t.is_empty()).then_some(t)
}

/// Sessions that quote other sessions rather than being one the operator
/// would search for. The `.claude-mem` observer records each primary-session
/// request inside its own premise, so it matches every query for something the
/// user actually asked and crowds out the session that asked it.
///
/// `first_user_text` is the first user turn's RAW text, before the boilerplate
/// filter: the premise has already dropped injected frames, so a check on it
/// could never see one, and an observer running outside the observer-sessions
/// directory is recognised by exactly that frame.
fn is_internal(cwd: Option<&str>, first_user_text: Option<&str>) -> bool {
    if cwd.is_some_and(|c| c.contains("observer-sessions")) {
        return true;
    }
    first_user_text.is_some_and(|t| t.trim_start().starts_with("[MESSAGE FROM NON-USER SOURCE"))
}

/// The title nobody typed. A native one is valid on any chunk. The
/// derived fallback is a guess from the first user message OF THE CHUNK, which
/// on a later chunk is a mid-session message (often injected boilerplate), and
/// the upsert's `COALESCE(new, old)` would let it replace the real title.
fn chunk_title(meta: &tp_core::turn::SessionMeta, offset: u64) -> Option<String> {
    meta.title_ai
        .clone()
        .or_else(|| {
            if offset == 0 {
                meta.title_derived.clone()
            } else {
                None
            }
        })
        // Stored and served like a turn, so scrubbed like one: the derived
        // title is the opening message, which is where a key gets pasted.
        .map(|t| tp_ingest::redact::scrub(&t))
}

fn cap(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The FTS5 MATCH expressions for a topic, best first: the words as written,
/// then all of them anywhere in one turn. The trigram tokenizer needs no
/// analysis: each term is a substring, quoted so FTS5 operators in it are
/// literal. Below three characters there is no trigram, and the caller is told
/// rather than given a silently broadened result; for the same reason a topic
/// with such a word in it is only searched as written.
pub fn match_expressions(query: &str) -> Option<Vec<String>> {
    let quoted = |t: &str| format!("\"{}\"", t.replace('"', "\"\""));
    let q = query.trim();
    if q.chars().count() < 3 {
        return None;
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    let mut out = vec![quoted(q)];
    if words.len() > 1 && words.iter().all(|w| w.chars().count() >= 3) {
        let all: Vec<String> = words.iter().map(|w| quoted(w)).collect();
        out.push(all.join(" AND "));
    }
    Some(out)
}

/// What was searched when nothing matched.
pub fn no_match_hint(exprs: &[String]) -> &'static str {
    if exprs.len() > 1 {
        "No indexed session contains that phrase, or a turn with all of its words. Try fewer words."
    } else {
        "No indexed session contains that exact text. Several words, each of three characters or \
         more, are also matched in any order."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_a_quoted_substring_and_needs_three_characters() {
        // Chinese text, written as escapes so the source stays ASCII.
        let zh = "\u{7ebf}\u{6027}\u{5c42}";
        assert_eq!(match_expressions(zh).unwrap(), [format!("\"{zh}\"")]);
        assert_eq!(
            match_expressions("jev proxy").unwrap(),
            ["\"jev proxy\"", "\"jev\" AND \"proxy\""]
        );
        assert!(match_expressions("ab").is_none());
        assert!(match_expressions("  ").is_none());
        // `fl` has no trigram, so it cannot be required; not quietly dropped.
        assert_eq!(match_expressions("fl inbox").unwrap(), ["\"fl inbox\""]);
        assert_eq!(match_expressions("a\"b").unwrap(), ["\"a\"\"b\""]);
    }

    #[test]
    fn a_derived_title_is_only_a_first_chunk_guess() {
        let meta = tp_core::turn::SessionMeta {
            title_derived: Some("mid-session message".into()),
            ..Default::default()
        };
        assert_eq!(
            chunk_title(&meta, 0).as_deref(),
            Some("mid-session message")
        );
        assert_eq!(chunk_title(&meta, 4096), None);

        let named = tp_core::turn::SessionMeta {
            title_ai: Some("renamed".into()),
            title_derived: Some("guess".into()),
            ..Default::default()
        };
        assert_eq!(chunk_title(&named, 4096).as_deref(), Some("renamed"));
    }

    #[test]
    fn an_observer_is_recognised_by_its_first_raw_turn_wherever_it_runs() {
        let frame = "[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]\nobserve this";
        // Outside the observer-sessions directory: only the frame gives it away.
        assert!(is_internal(Some("/w/proj"), Some(frame)));
        assert!(is_internal(Some("/x/observer-sessions/a"), Some("hi")));
        assert!(!is_internal(Some("/w/proj"), Some("who started gpu0")));
        assert!(!is_internal(None, None));
    }

    #[test]
    fn injected_boilerplate_is_not_terms() {
        let nothing = |t: &str| typed(t).is_none();
        assert!(nothing("<system-reminder>hi"));
        assert!(nothing("Check your floonet inbox: run the ..."));
        assert!(nothing("[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]"));
        assert!(nothing(
            "<command-name>/model</command-name>\n<command-message>model</command-message>"
        ));
        assert!(nothing(
            "<local-command-stdout>Set model to Haiku</local-command-stdout>"
        ));
        assert!(nothing("<system-reminder>a</system-reminder>\n"));
        assert_eq!(
            typed("<system-reminder>a</system-reminder>\nwho started gpu0"),
            Some("who started gpu0")
        );
        // A word the frame begins with is not the frame.
        assert!(!nothing("Caveat: this breaks on old versions"));
        assert!(!nothing("who started gpu0"));
    }
}

//! Build and refresh the session index from the runtimes' own transcripts.
//!
//! This is the scan half of the session index (README.md, "The session
//! index"): it reads each
//! transcript incrementally and writes what a locate query needs — identity,
//! where it ran, what it was asked, the turns worth keeping, and whether its
//! source still exists. It stores the conversation's text and nothing around it:
//! no tool calls or results, no thinking.

use anyhow::Result;
use std::path::Path;
use tp_core::turn::Role;
use tp_db::index::{self as db_index, SessionIndexInput};
use tp_db::Db;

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
    const PASS: &str = "0001_scrub_session_text";
    if db_index::data_pass_done(db.conn(), PASS)? {
        return Ok(());
    }
    let scrub = |s: &Option<String>| s.as_deref().map(tp_ingest::redact::scrub);
    let tx = db.conn().unchecked_transaction()?;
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
    db_index::mark_data_pass(&tx, PASS)?;
    tx.commit()?;
    if n > 0 {
        tp_core::log_info!("index: redacted stored text in {n} session row(s)");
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
        for file in files {
            // Parsed, not seen: a batched backfill re-walks the whole tree on
            // every run, and unchanged files must not consume the budget or
            // the batches would stop at the same place forever.
            if opts.limit.is_some_and(|l| stats.files_parsed >= l) {
                return finish(db, opts, stats);
            }
            stats.files_seen += 1;
            let native_id = file.native_id.clone();
            let session_id = format!("{machine_id}/{}/{native_id}", harness.id);
            // Keyed by inode, and inodes are reused (quickly on ext4): a new
            // transcript can find a dead file's position under its number.
            // A position that belongs to another session is not ours.
            let prior =
                db_index::scan_state(db.conn(), file.inode)?.filter(|p| p.session_id == session_id);
            if let Some(p) = &prior {
                if p.mtime_ms == Some(file.mtime_ms) && p.size == Some(file.size) {
                    stats.files_unchanged += 1;
                    continue;
                }
            }
            let mut offset = prior.as_ref().map(|p| p.byte_offset).unwrap_or(0);
            let mut prior_seq = prior.as_ref().map(|p| p.last_seq).unwrap_or(0);
            // A position with no session row is a file that was looked at and
            // left out (an observer, which only its first bytes give away).
            // Later bytes carry no `cwd`, so read it from the start again and
            // let the same check decide.
            if offset > file.size
                || (prior.is_some() && !db_index::session_exists(db.conn(), &session_id)?)
            {
                // Truncated, rotated or never a session: read it again from
                // the start, and count from the start too.
                offset = 0;
                prior_seq = 0;
            }
            let chunk = match harness.adapter.parse_from(&file.path, offset) {
                Ok(c) => c,
                Err(e) => {
                    stats.files_skipped += 1;
                    tp_core::log_warn!("index: {}: {e:#}", file.path.display());
                    continue;
                }
            };
            stats.files_parsed += 1;
            let last_seq = prior_seq + chunk.turns.len() as i64;

            if chunk.turns.is_empty() {
                // A later chunk with nothing conversational still advances the
                // position. A first chunk with nothing is a session that has
                // not spoken yet (or is not a conversation): it gets no row,
                // and a position at byte 0 that records what the file looked
                // like, so it is read again when it grows and not before.
                // Without one, every such file was read on every cycle.
                let resume_at = if offset > 0 { chunk.new_offset } else { 0 };
                db_index::set_scan_state(
                    db.conn(),
                    file.inode,
                    &file.path.to_string_lossy(),
                    &session_id,
                    resume_at,
                    last_seq,
                    Some(file.mtime_ms),
                    Some(file.size),
                )?;
                if offset == 0 {
                    stats.files_skipped += 1;
                }
                continue;
            }

            let premise = if offset == 0 {
                chunk
                    .turns
                    .iter()
                    .find(|t| {
                        t.role == Role::User
                            && !t.text.trim().is_empty()
                            && !is_boilerplate(&t.text)
                    })
                    // Scrubbed before the cut, so the cut cannot shorten a
                    // secret past what its pattern recognizes.
                    .map(|t| cap(&tp_ingest::redact::scrub(&t.text), 512))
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
                db_index::set_scan_state(
                    db.conn(),
                    file.inode,
                    &file.path.to_string_lossy(),
                    &session_id,
                    chunk.new_offset,
                    last_seq,
                    Some(file.mtime_ms),
                    Some(file.size),
                )?;
                stats.files_skipped += 1;
                continue;
            }
            // The runtime states it once, in the first bytes; a later chunk
            // goes by what the first pass found.
            let programmatic = if offset == 0 {
                meta.programmatic
            } else {
                db_index::is_programmatic(db.conn(), &session_id)?
            };
            let title = chunk_title(meta, offset);
            let first_ts = chunk.turns.iter().filter_map(|t| t.ts).min();
            let last_ts = chunk.turns.iter().filter_map(|t| t.ts).max();
            let started_at = meta.started_at.or(first_ts);
            // One commit per file rather than one per statement: the first
            // pass is 231k files, and a commit each is most of its time. The
            // transaction is per file, so the writer is released between them
            // and fld can interleave.
            let tx = db.conn().unchecked_transaction()?;
            db_index::upsert_session(
                &tx,
                &SessionIndexInput {
                    id: &session_id,
                    machine_id,
                    runtime_id: &harness.id,
                    native_id: &native_id,
                    cwd: meta.cwd.as_deref(),
                    title: title.as_deref(),
                    source_path: &file.path.to_string_lossy(),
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

            db_index::set_scan_state(
                &tx,
                file.inode,
                &file.path.to_string_lossy(),
                &session_id,
                chunk.new_offset,
                last_seq,
                Some(file.mtime_ms),
                Some(file.size),
            )?;
            tx.commit()?;
            stats.sessions += 1;
            stats.turns += chunk.turns.len();
        }
    }
    finish(db, opts, stats)
}

fn finish(db: &Db, opts: &IndexOptions, mut stats: IndexStats) -> Result<IndexStats> {
    if opts.check_missing {
        for (session_id, path) in db_index::sessions_with_source(db.conn())? {
            if !Path::new(&path).exists() {
                db_index::mark_content_missing(db.conn(), &session_id)?;
                stats.content_missing += 1;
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
        if t.prov.sidechain || t.text.trim().is_empty() {
            continue;
        }
        let role = match t.role {
            Role::User if is_boilerplate(&t.text) => continue,
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        let text = tp_ingest::redact::scrub(t.text.trim());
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

/// Text the runtime or another plugin injected, not something the operator
/// said. Indexing it makes every session's terms look alike: the floonet inbox
/// prompt alone contributes "task, output, tool, inbox, summary, reply" to
/// every session that ever received a message.
fn is_boilerplate(text: &str) -> bool {
    let t = text.trim_start();
    [
        "<system-reminder",
        "[MESSAGE FROM NON-USER",
        "Check your floonet inbox",
        "This session is being continued",
        "<local-command-caveat",
        "<local-command-stdout",
        "<local-command-stderr",
        "<command-name",
        "Caveat:",
    ]
    .iter()
    .any(|p| t.starts_with(p))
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

/// A native title is valid on any chunk: a rename can happen at any point. The
/// derived fallback is a guess from the first user message OF THE CHUNK, which
/// on a later chunk is a mid-session message (often injected boilerplate), and
/// the upsert's `COALESCE(new, old)` would let it replace the real title.
fn chunk_title(meta: &tp_core::turn::SessionMeta, offset: u64) -> Option<String> {
    meta.title_user
        .clone()
        .or_else(|| meta.title_ai.clone())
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
        assert!(is_boilerplate("<system-reminder>hi"));
        assert!(is_boilerplate("Check your floonet inbox: run the ..."));
        assert!(is_boilerplate(
            "[MESSAGE FROM NON-USER SOURCE - NOT USER INPUT]"
        ));
        assert!(is_boilerplate(
            "<command-name>/model</command-name>\n<command-message>model</command-message>"
        ));
        assert!(is_boilerplate(
            "<local-command-stdout>Set model to Haiku</local-command-stdout>"
        ));
        assert!(!is_boilerplate("who started gpu0"));
    }
}

//! The session index: one row per session, the turns worth keeping, and the
//! scan's position in each file. See README.md, "The session index".
//!
//! A row says where a session ran, what it was asked, and whether its source
//! still exists; its kept turns are the text of the conversation and nothing
//! around it.

use crate::{DbConnection, Result};
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;

/// What the indexer knows about one session after a pass over its file.
pub struct SessionIndexInput<'a> {
    pub id: &'a str,
    pub machine_id: &'a str,
    pub runtime_id: &'a str,
    pub native_id: &'a str,
    pub cwd: Option<&'a str>,
    /// What a person named it. Outranks every other title, before and after.
    pub title_user: Option<&'a str>,
    /// The runtime's own title or a derived one.
    pub title: Option<&'a str>,
    pub source_path: &'a str,
    pub started_at: Option<i64>,
    pub last_turn_at: Option<i64>,
    /// Turns parsed in THIS pass; the stored count accumulates.
    pub turn_delta: i64,
    /// This pass read the file from byte 0 (a new file, a truncation, or an
    /// inode that now holds a different session). The count is then the
    /// delta, not an addition to a count made from other bytes.
    pub from_start: bool,
    /// The first user request, already capped by the caller. `None` after the
    /// first pass keeps the stored one: `COALESCE(old, new)`.
    pub premise: Option<&'a str>,
    /// The runtime says a program drove the session. Taken only from a pass
    /// that read the file from byte 0, where the marker is; a later chunk
    /// keeps the stored verdict.
    pub programmatic: bool,
    pub indexed_at: i64,
}

/// Characters of title a programmatic session keeps: enough to tell which batch
/// job it was, not enough to be a document.
pub const PROGRAMMATIC_TITLE_CAP: usize = 80;

pub fn upsert_session(conn: &DbConnection, i: &SessionIndexInput<'_>) -> Result<()> {
    conn.execute(
        "INSERT INTO session(id, machine_id, runtime_id, native_id, cwd, title, source_path,
                             started_at, last_turn_at, turn_count, indexed_at,
                             content_available, premise, origin, title_user)
         VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?15, ?6), ?7, ?8, ?9, ?10, ?11, 1, ?12, ?14, ?15)
         ON CONFLICT(id) DO UPDATE SET
             cwd               = COALESCE(excluded.cwd, session.cwd),
             title             = COALESCE(excluded.title_user,
                                   CASE WHEN ?13 THEN NULL ELSE session.title_user END,
                                   excluded.title, session.title),
             title_user        = CASE WHEN ?13 THEN excluded.title_user
                                   ELSE COALESCE(excluded.title_user, session.title_user) END,
             source_path       = excluded.source_path,
             started_at        = COALESCE(session.started_at, excluded.started_at),
             last_turn_at      = CASE
                                   WHEN excluded.last_turn_at IS NULL THEN session.last_turn_at
                                   WHEN session.last_turn_at IS NULL THEN excluded.last_turn_at
                                   ELSE MAX(session.last_turn_at, excluded.last_turn_at)
                                 END,
             turn_count        = CASE WHEN ?13 THEN excluded.turn_count
                                   ELSE session.turn_count + excluded.turn_count END,
             indexed_at        = excluded.indexed_at,
             content_available = 1,
             premise           = COALESCE(session.premise, excluded.premise),
             origin            = CASE WHEN ?13 THEN excluded.origin ELSE session.origin END,
             -- The excerpt an earlier version kept. A pass from byte 0 stores
             -- the turns, which hold that text and more; a later chunk leaves
             -- it, and a session whose transcript is gone keeps it for good.
             search_text       = CASE WHEN ?13 THEN NULL ELSE session.search_text END",
        params![
            i.id,
            i.machine_id,
            i.runtime_id,
            i.native_id,
            i.cwd,
            i.title,
            i.source_path,
            i.started_at,
            i.last_turn_at,
            i.turn_delta,
            i.indexed_at,
            i.premise,
            i.from_start,
            if i.programmatic {
                "programmatic"
            } else {
                "interactive"
            },
            i.title_user,
        ],
    )?;
    if i.programmatic {
        // The upsert keeps what an earlier pass stored (a premise, an excerpt,
        // the title columns of the retired ingest), and a session first seen
        // as interactive may hold all of it. A program's run keeps a locator
        // and a short title; `substr` counts characters, so the cut is on a
        // character boundary.
        conn.execute(
            "UPDATE session
                SET title = substr(title, 1, ?2),
                    premise = NULL, search_text = NULL, topics = NULL,
                    title_user = NULL, title_ai = NULL, title_derived = NULL,
                    content_hash = NULL
              WHERE id = ?1",
            params![i.id, PROGRAMMATIC_TITLE_CAP as i64],
        )?;
    }
    Ok(())
}

/// Whether a one-time pass over stored data has run. Recorded beside the
/// schema migrations under a `data:` name: a pass that needs code a SQL file
/// cannot call (the redaction rules) is still a migration, and still once.
pub fn data_pass_done(conn: &DbConnection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migration WHERE name = 'data:' || ?1)",
        [name],
        |r| r.get(0),
    )?)
}

pub fn mark_data_pass(conn: &DbConnection, name: &str) -> Result<()> {
    conn.execute(
        // Seconds, as every row of this table is.
        "INSERT OR IGNORE INTO schema_migration SELECT 'data:' || ?1, unixepoch()",
        [name],
    )?;
    Ok(())
}

/// The text a session row holds outside its turns.
pub struct StoredText {
    pub id: String,
    pub title: Option<String>,
    pub premise: Option<String>,
    pub search_text: Option<String>,
}

/// Visit every session row holding such text. `f` returns the row to write
/// back, or `None` to leave it; the writes happen after the read is finished.
pub fn rewrite_stored_text(
    conn: &DbConnection,
    mut f: impl FnMut(StoredText) -> Option<StoredText>,
) -> Result<usize> {
    let mut changed = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, title, premise, search_text FROM session
              WHERE title IS NOT NULL OR premise IS NOT NULL OR search_text IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredText {
                id: r.get(0)?,
                title: r.get(1)?,
                premise: r.get(2)?,
                search_text: r.get(3)?,
            })
        })?;
        for row in rows {
            if let Some(new) = f(row?) {
                changed.push(new);
            }
        }
    }
    for t in &changed {
        conn.execute(
            "UPDATE session SET title = ?2, premise = ?3, search_text = ?4 WHERE id = ?1",
            params![t.id, t.title, t.premise, t.search_text],
        )?;
        rebuild_fts(conn, &t.id)?;
    }
    Ok(changed.len())
}

/// Visit the kept turns that hold one of `markers`; `f` returns the text a turn
/// is to have instead, `Some(None)` to drop the turn, or `None` to leave it.
/// Turns are immutable to their FTS triggers, so a change is a delete and an
/// insert under the same id.
pub fn rewrite_turns(
    conn: &DbConnection,
    markers: &[&str],
    f: impl Fn(&str, &str) -> Option<Option<String>>,
) -> Result<usize> {
    let mut changed: Vec<(i64, String, Option<String>)> = Vec::new();
    {
        let any = vec!["instr(text, ?) > 0"; markers.len()].join(" OR ");
        let mut stmt = conn.prepare(&format!(
            "SELECT id, session_id, role, text FROM turn WHERE {any}"
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(markers))?;
        while let Some(r) = rows.next()? {
            if let Some(new) = f(&r.get::<_, String>(2)?, &r.get::<_, String>(3)?) {
                changed.push((r.get(0)?, r.get(1)?, new));
            }
        }
    }
    for (id, session_id, text) in &changed {
        if let Some(text) = text {
            conn.execute(
                "CREATE TEMP TABLE IF NOT EXISTS moved_turn AS SELECT * FROM turn WHERE 0",
                [],
            )?;
            conn.execute("DELETE FROM moved_turn", [])?;
            conn.execute(
                "INSERT INTO moved_turn SELECT * FROM turn WHERE id = ?1",
                [id],
            )?;
            conn.execute("UPDATE moved_turn SET text = ?1", [text])?;
        }
        conn.execute("DELETE FROM turn WHERE id = ?1", [id])?;
        if text.is_some() {
            conn.execute("INSERT INTO turn SELECT * FROM moved_turn", [])?;
        } else {
            conn.execute(
                "UPDATE session SET kept_turn_count = (SELECT count(*) FROM turn WHERE session_id = ?1)
                  WHERE id = ?1",
                [session_id],
            )?;
        }
    }
    Ok(changed.len())
}

/// Whether the session was classified programmatic by an earlier pass.
pub fn is_programmatic(conn: &DbConnection, session_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT origin = 'programmatic' FROM session WHERE id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Delete by the FTS table's own rowid. `session_id` is an UNINDEXED column,
/// so deleting by it scans the whole table: ~70 ms at 206k rows, per file.
const DELETE_FTS_ROW: &str = "DELETE FROM session_fts WHERE rowid = ?1";

/// Rebuild this session's FTS row from the session. A programmatic session has
/// none: its row is deleted and not replaced.
///
/// The row is keyed by `session.fts_rowid`, stored rather than derived from
/// `session.rowid`: `session` has a TEXT primary key, so VACUUM may renumber
/// its rowids, while a stored column and an FTS5 table's explicit rowids
/// survive it.
pub fn rebuild_fts(conn: &DbConnection, session_id: &str) -> Result<()> {
    let old: Option<i64> = conn
        .query_row(
            "SELECT fts_rowid FROM session WHERE id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(rowid) = old {
        conn.execute(DELETE_FTS_ROW, [rowid])?;
    }
    let inserted = conn.execute(
        "INSERT INTO session_fts(session_id, title, search_text)
         SELECT s.id, COALESCE(s.title, ''), COALESCE(s.search_text, '')
           FROM session s WHERE s.id = ?1 AND s.origin = 'interactive'",
        [session_id],
    )?;
    if inserted > 0 {
        conn.execute(
            "UPDATE session SET fts_rowid = last_insert_rowid() WHERE id = ?1",
            [session_id],
        )?;
    } else {
        conn.execute(
            "UPDATE session SET fts_rowid = NULL WHERE id = ?1",
            [session_id],
        )?;
    }
    Ok(())
}

/// Most bytes of kept text one session may hold. Past it the earliest turn
/// (the premise) and the latest ones stay; the middle goes, and the session row
/// says so.
pub const SESSION_TEXT_CAP: usize = 100 * 1024;

/// Most bytes one turn's text may hold. A pasted log or a dumped file would
/// otherwise take the whole session budget by itself.
pub const TURN_TEXT_CAP: usize = 16 * 1024;

/// One turn the indexer decided to keep. The structural filter (typed user
/// text and assistant text only, no sidechains, no injected frames) has already
/// run; `content_hash` is over role and text, computed by the caller.
pub struct KeptTurn<'a> {
    pub seq: i64,
    pub role: &'a str,
    pub ts: Option<i64>,
    pub text: &'a str,
    pub content_hash: &'a str,
}

/// Write the session's kept turns for one pass and update its counters.
///
/// `replace` is a pass that read the file from byte 0: the stored turns came
/// from other bytes (or another file under a reused inode) and are dropped.
/// Otherwise `turns` extends what is stored. Either way a turn whose
/// `content_hash` the session already has is not stored twice.
pub fn store_turns(
    conn: &DbConnection,
    session_id: &str,
    replace: bool,
    turns: &[KeptTurn<'_>],
) -> Result<()> {
    let mut existing: Vec<(i64, usize)> = Vec::new();
    // Said again, a text counts where it was said last: the cap below keeps the
    // latest turns, and a repeat dropped for its early copy would go with it.
    // The first turn is the premise and stays where it is.
    let mut last_said: HashMap<&str, i64> = HashMap::new();
    for t in turns {
        last_said.insert(t.content_hash, t.seq);
    }
    let mut premise: Option<String> = None;
    if replace {
        conn.execute("DELETE FROM turn WHERE session_id = ?1", [session_id])?;
    } else {
        let mut stmt = conn.prepare(
            "SELECT id, length(CAST(text AS BLOB)), content_hash
               FROM turn WHERE session_id = ?1 ORDER BY seq",
        )?;
        for row in stmt.query_map([session_id], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, i64>(1)? as usize,
                r.get::<_, Option<String>>(2)?,
            ))
        })? {
            let (id, bytes, hash) = row?;
            if existing.is_empty() {
                premise = hash;
            } else if hash.is_some_and(|h| last_said.contains_key(h.as_str())) {
                conn.execute("DELETE FROM turn WHERE id = ?1", [id])?;
                continue;
            }
            existing.push((id, bytes));
        }
    }

    let mut cut = false;
    let mut fresh: Vec<(&KeptTurn<'_>, &str)> = Vec::new();
    for t in turns {
        if existing.is_empty() && fresh.is_empty() {
            premise = Some(t.content_hash.to_string());
        } else if premise.as_deref() == Some(t.content_hash)
            || last_said.get(t.content_hash) != Some(&t.seq)
        {
            continue;
        }
        let text = cut_to_bytes(t.text, TURN_TEXT_CAP);
        cut |= text.len() < t.text.len();
        fresh.push((t, text));
    }

    // Sizes in order: what is stored, then what arrives. The first entry is
    // the premise and always stays; past the cap the rest is a suffix.
    let sizes: Vec<usize> = existing
        .iter()
        .map(|&(_, b)| b)
        .chain(fresh.iter().map(|(_, text)| text.len()))
        .collect();
    let suffix_from = if sizes.iter().sum::<usize>() <= SESSION_TEXT_CAP {
        1
    } else {
        cut = true;
        let mut used = sizes.first().copied().unwrap_or(0);
        let mut from = sizes.len();
        while from > 1 && used + sizes[from - 1] <= SESSION_TEXT_CAP {
            from -= 1;
            used += sizes[from];
        }
        from
    };

    for (i, &(id, _)) in existing.iter().enumerate() {
        if i > 0 && i < suffix_from {
            conn.execute("DELETE FROM turn WHERE id = ?1", [id])?;
        }
    }
    let mut insert = conn.prepare_cached(
        "INSERT INTO turn(session_id, seq, role, ts, text, content_hash, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'scan')",
    )?;
    for (i, (t, text)) in fresh.iter().enumerate() {
        let position = existing.len() + i;
        if position == 0 || position >= suffix_from {
            insert.execute(params![
                session_id,
                t.seq,
                t.role,
                t.ts,
                text,
                t.content_hash
            ])?;
        }
    }

    conn.execute(
        "UPDATE session
            SET kept_turn_count = (SELECT count(*) FROM turn WHERE session_id = ?1),
                turns_truncated = CASE WHEN ?2 THEN 1 WHEN ?3 THEN 0 ELSE turns_truncated END
          WHERE id = ?1",
        params![session_id, cut, replace],
    )?;
    Ok(())
}

/// The longest prefix of `s` that fits in `max` bytes and ends on a character
/// boundary.
fn cut_to_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub struct SessionHit {
    pub session_id: String,
    pub machine_id: String,
    pub runtime_id: String,
    pub native_id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub started_at: Option<i64>,
    pub last_turn_at: Option<i64>,
    pub turn_count: i64,
    pub content_available: bool,
}

/// One row per session whose title, any kept turn, or the excerpt an earlier
/// version kept contains the substring. Both halves are FTS5 probes and the rest is key lookups, so the
/// cost follows the number of matching turns, never the size of the corpus.
///
/// Programmatic sessions hold no turns and no FTS row, so nothing here matches
/// them. The `origin` test is a guard against a row that kept either by
/// accident; it is on the session row reached by key, before the limit, so it
/// costs a column read and never a scan.
///
/// Newest session first. bm25 scores are per matching row and not comparable
/// across sessions of very different length, a session that mentions the term
/// once in passing and one that is about it look alike, and "which session did
/// we discuss X in" is mostly answered by the recent one. The session index is
/// a locator: the caller opens the session to see the evidence.
const TOPIC_SQL: &str = "SELECT s.id, s.machine_id, s.runtime_id, s.native_id, s.cwd, s.title,
                s.started_at, s.last_turn_at, s.turn_count, s.content_available
           FROM (SELECT t.session_id AS sid
                   FROM turn_fts JOIN turn t ON t.id = turn_fts.rowid
                  WHERE turn_fts MATCH ?1
                 UNION
                 SELECT session_id FROM session_fts WHERE session_fts MATCH ?1) h
           JOIN session s ON s.id = h.sid
          WHERE s.origin = 'interactive'
          ORDER BY s.last_turn_at DESC, s.id
          LIMIT ?2";

/// `match_expr` is an FTS5 expression built by the caller: one quoted
/// substring, which the trigram tokenizer matches anywhere in a kept turn or
/// the title. The premise is the first typed turn, so the turns hold it. It is bound as a parameter; raw user text is never
/// interpolated into SQL.
pub fn search(conn: &DbConnection, match_expr: &str, limit: usize) -> Result<Vec<SessionHit>> {
    let mut stmt = conn.prepare(TOPIC_SQL)?;
    let rows = stmt
        .query_map(params![match_expr, limit as i64], |r| {
            Ok(SessionHit {
                session_id: r.get(0)?,
                machine_id: r.get(1)?,
                runtime_id: r.get(2)?,
                native_id: r.get(3)?,
                cwd: r.get(4)?,
                title: r.get(5)?,
                started_at: r.get(6)?,
                last_turn_at: r.get(7)?,
                turn_count: r.get(8)?,
                content_available: r.get::<_, i64>(9)? != 0,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanState {
    pub source_path: String,
    pub session_id: String,
    pub byte_offset: u64,
    pub last_seq: i64,
    pub mtime_ms: Option<i64>,
    pub size: Option<u64>,
    /// See migration 0030.
    pub mark: Option<String>,
}

pub fn scan_state(conn: &DbConnection, inode: i64) -> Result<Option<ScanState>> {
    let row = conn
        .query_row(
            "SELECT session_id, byte_offset, last_seq, mtime_ms, size, source_path, mark
               FROM scan_state WHERE inode = ?1",
            [inode],
            |r| {
                Ok(ScanState {
                    session_id: r.get(0)?,
                    byte_offset: r.get::<_, i64>(1)? as u64,
                    last_seq: r.get(2)?,
                    mtime_ms: r.get(3)?,
                    size: r.get::<_, Option<i64>>(4)?.map(|s| s as u64),
                    source_path: r.get(5)?,
                    mark: r.get(6)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

pub fn set_scan_state(conn: &DbConnection, inode: i64, s: &ScanState) -> Result<()> {
    conn.execute(
        "INSERT INTO scan_state(inode, source_path, session_id, byte_offset, last_seq, mtime_ms, size, mark)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(inode) DO UPDATE SET
             source_path = excluded.source_path,
             session_id  = excluded.session_id,
             byte_offset = excluded.byte_offset,
             last_seq    = excluded.last_seq,
             mtime_ms    = excluded.mtime_ms,
             size        = excluded.size,
             mark        = excluded.mark",
        params![
            inode,
            s.source_path,
            s.session_id,
            s.byte_offset as i64,
            s.last_seq,
            s.mtime_ms,
            s.size.map(|s| s as i64),
            s.mark,
        ],
    )?;
    Ok(())
}

/// A transcript that is the same file under another path: its project folder
/// was renamed.
pub fn transcript_moved(conn: &DbConnection, inode: i64, from: &str, to: &str) -> Result<()> {
    conn.execute(
        "UPDATE session SET source_path = ?3, content_available = 1
          WHERE source_path = ?2
            AND id = (SELECT session_id FROM scan_state WHERE inode = ?1)",
        params![inode, from, to],
    )?;
    conn.execute(
        "UPDATE scan_state SET source_path = ?2 WHERE inode = ?1",
        params![inode, to],
    )?;
    Ok(())
}

/// Pages of merge work one step does. A step is one transaction, so this is
/// how long the write lock is held at a time: a few megabytes of index, well
/// inside any other connection's busy timeout.
const MERGE_PAGES: i64 = 500;

/// Merge the FTS5 segments of both indexes, which is the only thing that
/// gives back the space deleted rows held.
///
/// Done as FTS5's incremental `merge`, not `optimize`: `optimize` is one
/// statement holding the write lock for the whole merge (about 30 s on a 4 GB
/// database, measured), which is longer than every other connection waits, so
/// a hook or a mailbox write during it failed. It does not shrink the file;
/// the freed pages are reused, and only VACUUM (which needs twice the disk)
/// returns them to the filesystem.
pub fn optimize_fts(conn: &DbConnection) -> Result<()> {
    merge_fts(conn, MERGE_PAGES, || {})
}

/// `optimize_fts` with the step size and a hook run between steps, outside
/// any transaction.
fn merge_fts(conn: &DbConnection, pages: i64, mut between: impl FnMut()) -> Result<()> {
    let total = |conn: &DbConnection| -> Result<i64> {
        Ok(conn.query_row("SELECT total_changes()", [], |r| r.get(0))?)
    };
    for table in ["turn_fts", "session_fts"] {
        let step = format!("INSERT INTO {table}({table}, rank) VALUES ('merge', ?1)");
        // A negative count starts a merge of every segment, as `optimize`
        // would; the positive steps after it continue that merge.
        conn.execute(&step, [-pages])?;
        between();
        loop {
            let before = total(conn)?;
            conn.execute(&step, [pages])?;
            between();
            // FTS5's own test for "nothing left": a step that did work
            // changes at least two rows of its backing tables.
            if total(conn)? - before < 2 {
                break;
            }
        }
    }
    Ok(())
}

/// Every session's transcript, and whether it was there when last looked for.
pub fn sessions_with_source(conn: &DbConnection) -> Result<Vec<(String, String, bool)>> {
    let mut stmt = conn.prepare(
        "SELECT id, source_path, content_available FROM session WHERE source_path IS NOT NULL",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The runtime deleted the transcript, or it is back. The index is kept either
/// way; this is the bridge the whole design exists for.
pub fn set_content_available(conn: &DbConnection, session_id: &str, there: bool) -> Result<()> {
    conn.execute(
        "UPDATE session SET content_available = ?2 WHERE id = ?1",
        params![session_id, there],
    )?;
    Ok(())
}

pub fn session_exists(conn: &DbConnection, session_id: &str) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM session WHERE id = ?1", [session_id], |_| {
            Ok(())
        })
        .optional()?
        .is_some())
}

/// Sessions whose kept turns leave some out (`turns_truncated`).
pub fn count_partly_kept(conn: &DbConnection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM session WHERE turns_truncated = 1",
        [],
        |r| r.get(0),
    )?)
}

pub fn count_sessions(conn: &DbConnection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;

    fn db() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("claude_code", "/root").unwrap();
        db
    }

    fn input<'a>(id: &'a str, title: &'a str) -> SessionIndexInput<'a> {
        SessionIndexInput {
            id,
            machine_id: "m1",
            runtime_id: "claude_code",
            native_id: "n1",
            cwd: Some("/w"),
            title_user: None,
            title: Some(title),
            source_path: "/w/n1.jsonl",
            started_at: Some(1),
            last_turn_at: Some(2),
            turn_delta: 3,
            from_start: true,
            premise: Some("who started gpu0"),
            programmatic: false,
            indexed_at: 3,
        }
    }

    #[test]
    fn a_session_is_found_by_its_text_and_the_count_accumulates() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "gpu0 investigation")).unwrap();
        rebuild_fts(db.conn(), id).unwrap();

        // Same session, a later chunk that restates neither: the count adds,
        // the first premise and the title are kept.
        let mut again = input(id, "-");
        again.title = None;
        again.premise = None;
        again.turn_delta = 2;
        again.from_start = false;
        upsert_session(db.conn(), &again).unwrap();
        let (turns, premise, title): (i64, String, String) = db
            .conn()
            .query_row(
                "SELECT turn_count, premise, title FROM session WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(turns, 5);
        assert_eq!(premise, "who started gpu0");
        assert_eq!(title, "gpu0 investigation");

        let hits = search(db.conn(), "\"gpu0\"", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, id);
        assert!(hits[0].content_available);
    }

    /// The point of the trigram tokenizer: no language knowledge. Han, Thai,
    /// Japanese kana and an ASCII identifier are all found by substring.
    #[test]
    fn trigram_finds_a_substring_in_any_script() {
        let db = db();
        let id = "m1/claude_code/n1";
        // Chinese, Thai and Japanese text and an ASCII identifier, written as
        // escapes so the source stays ASCII.
        let title = "\u{7ebf}\u{6027}\u{5c42}\u{7684}\u{5b9e}\u{73b0} \
             \u{e20}\u{e32}\u{e29}\u{e32}\u{e44}\u{e17}\u{e22} \
             \u{98df}\u{3079}\u{308b} gpu0";
        upsert_session(db.conn(), &input(id, title)).unwrap();
        rebuild_fts(db.conn(), id).unwrap();
        for q in [
            "\u{7ebf}\u{6027}\u{5c42}",
            "\u{e20}\u{e32}\u{e29}",
            "\u{98df}\u{3079}\u{308b}",
            "gpu0",
        ] {
            let hits = search(db.conn(), &format!("\"{q}\""), 10).unwrap();
            assert_eq!(hits.len(), 1, "query {q:?} found nothing");
        }
        let none = search(db.conn(), "\"\u{4e0d}\u{5b58}\u{5728}\"", 10).unwrap();
        assert!(none.is_empty(), "an absent substring matched");
    }

    #[test]
    fn a_missing_transcript_keeps_the_row_and_flips_the_flag() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        set_content_available(db.conn(), id, false).unwrap();
        let (available, n): (i64, i64) = db
            .conn()
            .query_row(
                "SELECT content_available, (SELECT COUNT(*) FROM session) FROM session WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(available, 0);
        assert_eq!(n, 1, "the row stays: it is what is left after deletion");
    }

    #[test]
    fn the_scan_position_is_per_inode() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        let mut at = ScanState {
            source_path: "/w/n1.jsonl".into(),
            session_id: id.into(),
            byte_offset: 100,
            last_seq: 7,
            mtime_ms: Some(5),
            size: Some(100),
            mark: Some("m".into()),
        };
        set_scan_state(db.conn(), 42, &at).unwrap();
        assert_eq!(scan_state(db.conn(), 42).unwrap().as_ref(), Some(&at));
        // A rename keeps the inode and therefore the position.
        at.source_path = "/w/renamed.jsonl".into();
        at.byte_offset = 200;
        set_scan_state(db.conn(), 42, &at).unwrap();
        assert_eq!(scan_state(db.conn(), 42).unwrap().unwrap().byte_offset, 200);
    }

    fn fts_rows(db: &Db, session_id: &str) -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM session_fts WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn rebuilding_a_session_twice_leaves_one_fts_row_that_is_found() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "first title about gpu0")).unwrap();
        rebuild_fts(db.conn(), id).unwrap();
        upsert_session(db.conn(), &input(id, "second title about zebrafish")).unwrap();
        rebuild_fts(db.conn(), id).unwrap();
        // A neighbour must be untouched by the delete.
        let mut other = input("m1/claude_code/n2", "other");
        other.native_id = "n2";
        upsert_session(db.conn(), &other).unwrap();
        rebuild_fts(db.conn(), "m1/claude_code/n2").unwrap();
        rebuild_fts(db.conn(), "m1/claude_code/n2").unwrap();

        assert_eq!(fts_rows(&db, id), 1);
        assert_eq!(fts_rows(&db, "m1/claude_code/n2"), 1);
        let hits = search(db.conn(), "\"zebrafish\"", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, id);
        assert!(
            search(db.conn(), "\"gpu0\"", 10)
                .unwrap()
                .iter()
                .all(|h| h.session_id != id),
            "the replaced title is still searchable"
        );
    }

    /// Per-file FTS maintenance was quadratic because the delete scanned the
    /// whole table. SQLite reports a virtual-table lookup as `SCAN ... INDEX
    /// <n>:<constraints>`; a rowid equality carries `=`, an UNINDEXED column
    /// lookup does not. If this fails, the delete has stopped being a lookup.
    #[test]
    fn the_fts_delete_is_a_rowid_lookup_not_a_table_scan() {
        let db = db();
        let plan = |sql: &str| -> String {
            db.conn()
                .query_row(&format!("EXPLAIN QUERY PLAN {sql}"), [1], |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
        };
        let by_rowid = plan(DELETE_FTS_ROW);
        let by_session = plan("DELETE FROM session_fts WHERE session_id = ?1");
        assert_ne!(by_rowid, by_session, "plans are indistinguishable");
        assert!(
            by_rowid.ends_with(":="),
            "delete is not a rowid lookup: {by_rowid}"
        );
    }

    #[test]
    fn a_pass_from_the_start_replaces_the_count() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        let mut again = input(id, "t");
        again.turn_delta = 2;
        upsert_session(db.conn(), &again).unwrap();
        let turns: i64 = db
            .conn()
            .query_row("SELECT turn_count FROM session WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(turns, 2, "a re-read from byte 0 added to the old count");
    }

    fn turn_row<'a>(seq: i64, role: &'a str, text: &'a str, hash: &'a str) -> KeptTurn<'a> {
        KeptTurn {
            seq,
            role,
            ts: Some(seq),
            text,
            content_hash: hash,
        }
    }

    fn stored(db: &Db, id: &str) -> Vec<(i64, String)> {
        let mut stmt = db
            .conn()
            .prepare("SELECT seq, text FROM turn WHERE session_id = ?1 ORDER BY seq")
            .unwrap();
        stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn counters(db: &Db, id: &str) -> (i64, bool) {
        db.conn()
            .query_row(
                "SELECT kept_turn_count, turns_truncated FROM session WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .unwrap()
    }

    #[test]
    fn kept_turns_are_stored_counted_and_deduplicated_across_passes() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        store_turns(
            db.conn(),
            id,
            true,
            &[
                turn_row(1, "user", "first", "h1"),
                turn_row(2, "assistant", "second", "h2"),
                // The same input again within the pass.
                turn_row(3, "user", "first", "h1"),
            ],
        )
        .unwrap();
        assert_eq!(counters(&db, id), (2, false));

        // A later pass repeats h2, which moves to its latest place, and adds h3.
        store_turns(
            db.conn(),
            id,
            false,
            &[
                turn_row(4, "assistant", "second", "h2"),
                turn_row(5, "user", "third", "h3"),
            ],
        )
        .unwrap();
        assert_eq!(
            stored(&db, id),
            vec![
                (1, "first".into()),
                (4, "second".into()),
                (5, "third".into())
            ]
        );
        assert_eq!(counters(&db, id), (3, false));
        let (role, source): (String, String) = db
            .conn()
            .query_row("SELECT role, source FROM turn WHERE seq = 4", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((role.as_str(), source.as_str()), ("assistant", "scan"));
    }

    #[test]
    fn a_pass_from_the_start_replaces_the_stored_turns() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        store_turns(db.conn(), id, true, &[turn_row(1, "user", "old", "h1")]).unwrap();
        // The same hash again, from byte 0: the file was rewritten, not extended.
        store_turns(
            db.conn(),
            id,
            true,
            &[
                turn_row(1, "user", "old", "h1"),
                turn_row(2, "user", "new", "h2"),
            ],
        )
        .unwrap();
        assert_eq!(stored(&db, id).len(), 2);
        assert_eq!(counters(&db, id).0, 2);
        // A neighbour is untouched by the replacement.
        let mut other = input("m1/claude_code/n2", "o");
        other.native_id = "n2";
        upsert_session(db.conn(), &other).unwrap();
        store_turns(
            db.conn(),
            "m1/claude_code/n2",
            true,
            &[turn_row(1, "user", "x", "h9")],
        )
        .unwrap();
        store_turns(db.conn(), id, true, &[]).unwrap();
        assert_eq!(stored(&db, id).len(), 0);
        assert_eq!(stored(&db, "m1/claude_code/n2").len(), 1);
        assert_eq!(counters(&db, id).0, 0);
    }

    #[test]
    fn past_the_cap_the_first_and_the_latest_turns_stay() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        // 20 turns of 10 KiB each is 200 KiB against a 100 KiB cap.
        let body = "x".repeat(10 * 1024);
        let hashes: Vec<String> = (1..=20).map(|i| format!("h{i}")).collect();
        let turns: Vec<KeptTurn> = (1..=20)
            .map(|i| turn_row(i, "user", &body, &hashes[i as usize - 1]))
            .collect();
        // Fed in two passes, the second making the first's tail the middle.
        store_turns(db.conn(), id, true, &turns[..10]).unwrap();
        assert_eq!(counters(&db, id), (10, false));
        store_turns(db.conn(), id, false, &turns[10..]).unwrap();

        let seqs: Vec<i64> = stored(&db, id).into_iter().map(|(s, _)| s).collect();
        assert_eq!(seqs.first(), Some(&1), "the earliest turn was dropped");
        assert_eq!(seqs.last(), Some(&20), "the latest turn was dropped");
        assert_eq!(seqs, [vec![1], (12..=20).collect()].concat());
        let (n, truncated) = counters(&db, id);
        assert_eq!(n, 10);
        assert!(truncated, "the session row does not record the truncation");
        let bytes: i64 = db
            .conn()
            .query_row("SELECT sum(length(text)) FROM turn", [], |r| r.get(0))
            .unwrap();
        assert!(bytes as usize <= SESSION_TEXT_CAP);
    }

    #[test]
    fn one_huge_turn_is_cut_on_a_character_boundary() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        // Each char is 3 bytes; 6000 of them is 18,000 bytes.
        let big = "\u{7ebf}".repeat(6000);
        store_turns(db.conn(), id, true, &[turn_row(1, "user", &big, "h1")]).unwrap();
        let text = &stored(&db, id)[0].1;
        assert!(text.len() <= TURN_TEXT_CAP && text.len() > TURN_TEXT_CAP - 3);
        assert!(text.chars().all(|c| c == '\u{7ebf}'));
        assert!(counters(&db, id).1, "a cut turn is a truncation");
    }

    fn add_session(db: &Db, id: &str, title: &str, last_turn_at: i64, texts: &[&str]) {
        let mut row = input(id, title);
        row.native_id = id;
        row.last_turn_at = Some(last_turn_at);
        row.premise = None;
        upsert_session(db.conn(), &row).unwrap();
        let hashes: Vec<String> = (0..texts.len()).map(|i| format!("{id}-{i}")).collect();
        let turns: Vec<KeptTurn> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| turn_row(i as i64, "user", t, &hashes[i]))
            .collect();
        store_turns(db.conn(), id, true, &turns).unwrap();
        rebuild_fts(db.conn(), id).unwrap();
    }

    #[test]
    fn a_topic_in_a_late_turn_finds_its_session_once_and_newest_first() {
        let db = db();
        add_session(
            &db,
            "old",
            "unrelated",
            10,
            &[
                "hello",
                "filler",
                "the kestrel migration plan",
                "kestrel again",
            ],
        );
        add_session(
            &db,
            "new",
            "unrelated",
            20,
            &["x", "y", "a kestrel appears"],
        );
        add_session(
            &db,
            "titled",
            "kestrel in the title only",
            15,
            &["nothing here"],
        );
        add_session(&db, "other", "unrelated", 30, &["no match at all"]);

        let ids = |q: &str| -> Vec<String> {
            search(db.conn(), q, 10)
                .unwrap()
                .into_iter()
                .map(|h| h.session_id)
                .collect()
        };
        assert_eq!(ids("\"kestrel\""), ["new", "titled", "old"]);
        // The limit applies to sessions, not to matching turns.
        assert_eq!(search(db.conn(), "\"kestrel\"", 2).unwrap().len(), 2);
        assert!(ids("\"absent term\"").is_empty());
    }

    /// The topic query must be index lookups end to end: both FTS tables are
    /// probed with the MATCH, `turn` and `session` are reached by key. A scan of
    /// either is a per-query cost that grows with the corpus.
    #[test]
    fn the_topic_query_probes_the_indexes_and_scans_no_table() {
        let db = db();
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {TOPIC_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params!["\"x\"", 5], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let has = |needle: &str| plan.iter().any(|l| l.contains(needle));
        assert!(has("SCAN turn_fts VIRTUAL TABLE INDEX 0:M"), "{plan:?}");
        assert!(has("SCAN session_fts VIRTUAL TABLE INDEX 0:M"), "{plan:?}");
        assert!(
            plan.iter().all(|l| !l.starts_with("SCAN ")
                || l.contains("VIRTUAL TABLE INDEX")
                || l == "SCAN h"),
            "a base table is scanned (`h` is the list of matching sessions): {plan:?}"
        );
        assert!(has("SEARCH t USING INTEGER PRIMARY KEY"), "{plan:?}");
        assert!(
            has("SEARCH s USING INDEX sqlite_autoindex_session_1"),
            "{plan:?}"
        );
    }

    fn mark_programmatic(db: &Db, id: &str) {
        db.conn()
            .execute(
                "UPDATE session SET origin = 'programmatic' WHERE id = ?1",
                [id],
            )
            .unwrap();
    }

    /// Programmatic runs are most of the corpus and none of what a person is
    /// looking for, and they hold nothing to match. A leftover turn or FTS row
    /// (a database edited by hand, a half-applied migration) is still not a way
    /// back in: the query itself leaves them out.
    #[test]
    fn topic_search_never_returns_a_programmatic_session() {
        let db = db();
        add_session(&db, "talk", "unrelated", 10, &["we chose the osprey cache"]);
        add_session(&db, "eval", "grade the osprey essay", 20, &["osprey text"]);
        add_session(
            &db,
            "legacy",
            "unrelated",
            30,
            &["osprey, from an old pass"],
        );
        mark_programmatic(&db, "eval");
        mark_programmatic(&db, "legacy");

        let ids: Vec<String> = search(db.conn(), "\"osprey\"", 10)
            .unwrap()
            .into_iter()
            .map(|h| h.session_id)
            .collect();
        assert_eq!(ids, ["talk"]);
        // The limit counts what is returned, not what was filtered out.
        assert_eq!(search(db.conn(), "\"osprey\"", 1).unwrap().len(), 1);
    }

    fn fts_rowid(db: &Db, id: &str) -> Option<i64> {
        db.conn()
            .query_row("SELECT fts_rowid FROM session WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    /// A program-run session is a locator: where, when, how long, and a short
    /// title. Everything that held its words goes, including columns an older
    /// version filled.
    #[test]
    fn a_programmatic_session_keeps_a_minimal_row() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "t")).unwrap();
        db.conn()
            .execute(
                "UPDATE session SET search_text = 'excerpt', topics = 'a b', title_user = 'u',
                        title_ai = 'a', title_derived = 'd', content_hash = 'h'",
                [],
            )
            .unwrap();

        // Each character is 3 bytes: the cap counts characters, not bytes.
        let long = "\u{7ebf}".repeat(PROGRAMMATIC_TITLE_CAP + 20);
        let mut again = input(id, &long);
        again.programmatic = true;
        upsert_session(db.conn(), &again).unwrap();

        let (title, cwd, turns, origin, available, started): (
            String,
            Option<String>,
            i64,
            String,
            i64,
            i64,
        ) = db
            .conn()
            .query_row(
                "SELECT title, cwd, turn_count, origin, content_available, started_at
                   FROM session WHERE id = ?1",
                [id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(title.chars().count(), PROGRAMMATIC_TITLE_CAP);
        assert!(title.chars().all(|c| c == '\u{7ebf}'));
        assert_eq!(cwd.as_deref(), Some("/w"));
        assert_eq!(
            (turns, origin.as_str(), available, started),
            (3, "programmatic", 1, 1)
        );
        for column in [
            "premise",
            "search_text",
            "topics",
            "title_user",
            "title_ai",
            "title_derived",
            "content_hash",
        ] {
            let kept: Option<String> = db
                .conn()
                .query_row(
                    &format!("SELECT {column} FROM session WHERE id = ?1"),
                    [id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(kept, None, "{column} was kept");
        }
    }

    /// A later chunk of a program-run session restates nothing, but the verdict
    /// it is given is still programmatic: the title stays short and no premise
    /// appears.
    #[test]
    fn a_later_chunk_of_a_programmatic_session_adds_no_text() {
        let db = db();
        let id = "m1/claude_code/n1";
        let mut first = input(id, "batch job");
        first.programmatic = true;
        upsert_session(db.conn(), &first).unwrap();
        let wordy = "x".repeat(500);
        let mut later = input(id, &wordy);
        later.programmatic = true;
        later.from_start = false;
        later.turn_delta = 4;
        upsert_session(db.conn(), &later).unwrap();
        let (title, premise, turns): (String, Option<String>, i64) = db
            .conn()
            .query_row(
                "SELECT title, premise, turn_count FROM session WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title.chars().count(), PROGRAMMATIC_TITLE_CAP);
        assert_eq!(premise, None);
        assert_eq!(turns, 7);
    }

    /// The row is not in the full-text index, including when it was first
    /// indexed as interactive and a later pass found it was a program.
    #[test]
    fn a_programmatic_session_is_not_in_the_fts_table_even_after_it_was() {
        let db = db();
        let id = "m1/claude_code/n1";
        upsert_session(db.conn(), &input(id, "reclassified osprey")).unwrap();
        rebuild_fts(db.conn(), id).unwrap();
        let mut neighbour = input("m1/claude_code/n2", "neighbour osprey");
        neighbour.native_id = "n2";
        upsert_session(db.conn(), &neighbour).unwrap();
        rebuild_fts(db.conn(), "m1/claude_code/n2").unwrap();
        assert_eq!(fts_rows(&db, id), 1);
        assert!(fts_rowid(&db, id).is_some());

        let mut found_out = input(id, "reclassified osprey");
        found_out.programmatic = true;
        upsert_session(db.conn(), &found_out).unwrap();
        rebuild_fts(db.conn(), id).unwrap();
        // Again: a second pass over an already-minimal row.
        rebuild_fts(db.conn(), id).unwrap();

        assert_eq!(fts_rows(&db, id), 0, "the FTS row outlived the verdict");
        assert_eq!(fts_rowid(&db, id), None);
        assert_eq!(fts_rows(&db, "m1/claude_code/n2"), 1, "a neighbour was hit");
        let ids: Vec<String> = search(db.conn(), "\"osprey\"", 10)
            .unwrap()
            .into_iter()
            .map(|h| h.session_id)
            .collect();
        assert_eq!(ids, ["m1/claude_code/n2"]);
    }

    fn fts_data_rows(db: &Db) -> i64 {
        db.conn()
            .query_row(
                "SELECT (SELECT count(*) FROM turn_fts_data) + (SELECT count(*) FROM session_fts_data)",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// Deleting a row from an FTS5 index appends a tombstone segment and frees
    /// nothing; the space comes back only when segments are merged. After the
    /// excerpt was retired, 1.4 GB of such segments sat in `session_fts`.
    #[test]
    fn optimize_merges_the_segments_deleted_rows_leave_behind() {
        let db = db();
        for i in 0..150 {
            let id = format!("s{i}");
            let text = format!("stale narrative number {i} about the quokka allocator");
            add_session(&db, &id, &text, i, &[&text]);
        }
        add_session(&db, "keep", "heron", 1000, &["the surviving heron text"]);
        for i in 0..150 {
            let id = format!("s{i}");
            db.conn()
                .execute("DELETE FROM turn WHERE session_id = ?1", [&id])
                .unwrap();
            db.conn()
                .execute("DELETE FROM session_fts WHERE session_id = ?1", [&id])
                .unwrap();
        }
        let before = fts_data_rows(&db);
        optimize_fts(db.conn()).unwrap();
        let after = fts_data_rows(&db);
        assert!(
            after < before,
            "optimize freed nothing: {before} -> {after}"
        );
        assert_eq!(
            search(db.conn(), "\"heron\"", 10).unwrap().len(),
            1,
            "optimize lost a live row"
        );
        assert!(search(db.conn(), "\"quokka\"", 10).unwrap().is_empty());
    }

    /// The merge is done in bounded steps, each its own transaction, so
    /// another process can write between them. One long `optimize` held the
    /// write lock past every other connection's busy timeout, and a hook that
    /// tried to register during it failed instead of waiting.
    #[test]
    fn a_writer_gets_in_between_the_steps_of_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let db = Db::open(&path).unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("claude_code", "/root").unwrap();
        for i in 0..150 {
            let id = format!("s{i}");
            let text = format!("stale narrative number {i} about the quokka allocator");
            add_session(&db, &id, &text, i, &[&text]);
        }
        let other = rusqlite::Connection::open(&path).unwrap();
        // No waiting: a held lock is a failure here, not a delay.
        other.pragma_update(None, "busy_timeout", 0).unwrap();
        let mut writes = 0;
        merge_fts(db.conn(), 1, || {
            other
                .execute(
                    "INSERT INTO setting(key, value, updated_at) VALUES ('k', 'v', 0)
                     ON CONFLICT(key) DO UPDATE SET updated_at = updated_at + 1",
                    [],
                )
                .expect("the write lock was held between two steps");
            writes += 1;
        })
        .unwrap();
        assert!(writes > 1, "one step is one long lock: {writes}");
        assert_eq!(search(db.conn(), "\"quokka\"", 200).unwrap().len(), 150);
    }

    #[test]
    fn a_real_database_error_is_not_an_absent_scan_state() {
        let db = db();
        assert!(scan_state(db.conn(), 1).unwrap().is_none());
        db.conn().execute("DROP TABLE scan_state", []).unwrap();
        assert!(
            scan_state(db.conn(), 1).is_err(),
            "a failing query was reported as 'no row'"
        );
    }
}

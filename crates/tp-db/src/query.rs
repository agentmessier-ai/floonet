//! Read paths. Search returns coordinates and a snippet, never a full
//! conversation: the caller decides whether a hit is worth spending context on.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub runtime_id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub last_turn_at: Option<i64>,
    pub turn_count: i64,
}

#[derive(Debug, Clone)]
pub struct TurnRow {
    pub seq: i64,
    pub role: String,
    pub ts: Option<i64>,
    pub text: String,
    /// `None` unless the caller explicitly asked for it: thinking is opt-in at
    /// read time even when it has been indexed.
    pub thinking: Option<String>,
    /// Reasoning happened and is unreadable (`thinking_state = 'opaque'`).
    /// Selected unconditionally, unlike `thinking`: the fact that a turn
    /// reasoned is one flag, and an index read must not assert "no reasoning"
    /// where a scan of the same file says otherwise.
    pub thinking_opaque: bool,
    /// Whether this turn is still live context (`turn.surface`). Selected
    /// unconditionally for the same reason as `thinking_opaque`: an index read
    /// and a scan of the same file must agree.
    pub surface: tp_core::turn::Surface,
    /// Names of the tools this turn invoked. Always selected, so an index read
    /// carries what a scan does.
    pub tool_calls: Vec<tp_core::turn::ToolCallDigest>,
    /// Source identity/lineage/cost. Round-tripped so an index read carries
    /// what a scan does.
    pub prov: tp_core::turn::Provenance,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub session_id: String,
    pub machine_id: String,
    pub seq: i64,
    pub ts: Option<i64>,
    pub uuid: Option<String>,
    pub role: String,
    pub snippet: String,
    pub rank: f64,
    pub sidechain: bool,
    pub surface: tp_core::turn::Surface,
}

/// What narrows a search, as one value. A struct cannot be partially passed,
/// so a filter cannot be forgotten one call site at a time.
///
/// Deliberately not `tp_core::Scope`: that type carries a `since: Duration`
/// resolved against a clock, and this layer wants the resolved bounds. Taking
/// `Scope` here would put the clock in tp-db.
#[derive(Debug, Clone, Copy, Default)]
pub struct SearchFilters<'a> {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub cwd: Option<&'a str>,
    /// Empty means "every runtime", matching `Scope::runtimes`.
    pub runtimes: &'a [String],
}

// ── Federation / pairing ─────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct MachineRow {
    pub id: String,
    pub name: String,
    pub trust: String,
    pub pubkey: Option<Vec<u8>>,
    pub addr: Option<String>,
    pub last_seen_at: Option<tp_core::Millis>,
}

/// Every session in the window that claims a transcript on disk, with how many
/// turns it holds: the input to "how much of this window can a scan see".
///
/// Returns the claim, not the answer: whether each path still exists is a
/// filesystem question, and the caller stats them, so storage never reaches
/// into the filesystem and the cost is visible where it is paid.
pub fn sessions_claiming_a_file(
    conn: &Connection,
    since_ms: i64,
    until_ms: Option<i64>,
) -> Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT source_path, turn_count FROM session
          WHERE source_path IS NOT NULL
            AND last_turn_at IS NOT NULL
            AND last_turn_at >= ?1
            AND (?2 IS NULL OR last_turn_at < ?2)",
    )?;
    let rows = stmt
        .query_map(params![since_ms, until_ms], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The other half of the same question: sessions in the window that never had a
/// transcript at all. Push-ingested runtimes write no file, so there is nothing
/// to stat and nothing for a scan to find. Counted rather than listed because
/// the caller has no filesystem work to do on them.
pub fn sessions_without_a_file(
    conn: &Connection,
    since_ms: i64,
    until_ms: Option<i64>,
) -> Result<(usize, i64)> {
    let (n, turns): (i64, Option<i64>) = conn.query_row(
        "SELECT COUNT(*), SUM(turn_count) FROM session
          WHERE source_path IS NULL
            AND last_turn_at IS NOT NULL
            AND last_turn_at >= ?1
            AND (?2 IS NULL OR last_turn_at < ?2)",
        params![since_ms, until_ms],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((n as usize, turns.unwrap_or(0)))
}

/// What the resident daemon published about itself when it started.
///
/// `None` means no daemon has recorded a start, not that none is running; a
/// caller must not report the second.
#[derive(Debug, Clone)]
pub struct DaemonStatus {
    pub version: String,
    pub pid: i64,
    pub started_at: tp_core::Millis,
}

pub fn daemon_status(conn: &Connection) -> Result<Option<DaemonStatus>> {
    conn.query_row(
        "SELECT version, pid, started_at FROM daemon_status WHERE id = 1",
        [],
        |r| {
            Ok(DaemonStatus {
                version: r.get(0)?,
                pid: r.get(1)?,
                started_at: tp_core::Millis::new(r.get(2)?),
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// The last backup, if one was ever taken.
#[derive(Debug, Clone)]
pub struct BackupStatus {
    pub taken_at: tp_core::Millis,
    pub dest: String,
    pub turn_count: i64,
    pub bytes: i64,
}

/// `None` means no backup has ever been recorded, which for an index holding
/// the only copy of many turns is the state that needs action; the caller must
/// not render it as "0 days ago".
pub fn backup_status(conn: &Connection) -> Result<Option<BackupStatus>> {
    conn.query_row(
        "SELECT taken_at, dest, turn_count, bytes FROM backup_status WHERE id = 1",
        [],
        |r| {
            Ok(BackupStatus {
                taken_at: tp_core::Millis::new(r.get(0)?),
                dest: r.get(1)?,
                turn_count: r.get(2)?,
                bytes: r.get(3)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn machine(conn: &Connection, id: &str) -> Result<Option<MachineRow>> {
    conn.query_row(
        "SELECT id, name, trust, pubkey, addr, last_seen_at FROM machine WHERE id = ?1",
        [id],
        |r| {
            Ok(MachineRow {
                id: r.get(0)?,
                name: r.get(1)?,
                trust: r.get(2)?,
                pubkey: r.get(3)?,
                addr: r.get(4)?,
                last_seen_at: r.get::<_, Option<i64>>(5)?.map(tp_core::Millis::new),
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Record where a peer was last reached. Discovery is not trust: this only
/// updates a machine we already have a relationship with, and never inserts.
/// Otherwise anyone broadcasting on the network could write rows into every
/// listener's `machine` table.
pub fn touch_peer(conn: &Connection, device_id: &str, addr: &str) -> Result<bool> {
    let now = tp_core::now_ms().get();
    let n = conn.execute(
        "UPDATE machine SET addr = ?1, last_seen_at = ?2 WHERE id = ?3 AND is_self = 0",
        params![addr, now, device_id],
    )?;
    Ok(n > 0)
}

/// A human name for a working directory; the panel shows it instead of a long
/// path. The accessors live here so the schema has one owner.
pub fn terminal_alias(conn: &Connection, cwd: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT alias FROM terminal_alias WHERE cwd = ?1",
            [cwd],
            |r| r.get(0),
        )
        .optional()?)
}
/// One setting, or `None` when the user has never chosen. Absent resolves to
/// the default, and a caller must be able to tell that apart from an explicit
/// choice of the same value.
pub fn setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn set_setting(conn: &Connection, key: &str, value: &str, now: tp_core::Millis) -> Result<()> {
    conn.execute(
        "INSERT INTO setting(key, value, updated_at) VALUES(?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        rusqlite::params![key, value, now.get()],
    )?;
    Ok(())
}

pub fn set_terminal_alias(
    conn: &Connection,
    cwd: &str,
    alias: &str,
    now: tp_core::Millis,
) -> Result<()> {
    conn.execute(
        "INSERT INTO terminal_alias(cwd, alias, updated_at) VALUES(?1, ?2, ?3)
         ON CONFLICT(cwd) DO UPDATE SET alias = excluded.alias, updated_at = excluded.updated_at",
        rusqlite::params![cwd, alias, now.get()],
    )?;
    Ok(())
}

/// Every machine we have a relationship with, in any trust state.
/// `trusted_peers` is the query-time subset.
pub fn all_peers(conn: &Connection) -> Result<Vec<MachineRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, trust, pubkey, addr, last_seen_at FROM machine
         WHERE is_self = 0 ORDER BY trust, name",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(MachineRow {
                id: r.get(0)?,
                name: r.get(1)?,
                trust: r.get(2)?,
                pubkey: r.get(3)?,
                addr: r.get(4)?,
                last_seen_at: r.get::<_, Option<i64>>(5)?.map(tp_core::Millis::new),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Peers we can query (trusted). Never includes self.
pub fn trusted_peers(conn: &Connection) -> Result<Vec<MachineRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, trust, pubkey, addr, last_seen_at FROM machine
         WHERE trust = 'trusted' AND is_self = 0",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(MachineRow {
                id: r.get(0)?,
                name: r.get(1)?,
                trust: r.get(2)?,
                pubkey: r.get(3)?,
                addr: r.get(4)?,
                last_seen_at: r.get::<_, Option<i64>>(5)?.map(tp_core::Millis::new),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Every session that holds stored turns, with the path it claims and how many
/// turns it holds. A session with none is not here: nothing would be lost
/// with it.
///
/// Returns the claim, not the judgement: whether a path still resolves is a
/// filesystem question, so the caller stats them and storage never reaches into
/// the filesystem.
pub fn sessions_with_source_paths(conn: &Connection) -> Result<Vec<(String, Option<String>, i64)>> {
    let mut stmt = conn.prepare("SELECT s.id, s.source_path, (SELECT count(*) FROM turn t WHERE t.session_id = s.id) AS stored
           FROM session s
          WHERE EXISTS (SELECT 1 FROM turn t WHERE t.session_id = s.id)",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// SQLite's own verdict plus the three structural counts SQLite cannot check,
/// which are floonet's invariants rather than the engine's.
pub struct VerifyCounts {
    pub pragma: String,
    pub pragma_result: String,
    pub miscounted: i64,
    pub orphans: i64,
    pub unindexed: i64,
}

/// `full` selects `integrity_check` over `quick_check`: the page-by-page pass is
/// for a result being doubted rather than sampled.
pub fn verify_counts(conn: &Connection, full: bool) -> Result<VerifyCounts> {
    let pragma = if full {
        "integrity_check"
    } else {
        "quick_check"
    };
    let pragma_result: String = conn.query_row(&format!("PRAGMA {pragma}"), [], |r| r.get(0))?;
    let count = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
    Ok(VerifyCounts {
        pragma: pragma.to_string(),
        pragma_result,
        miscounted: count(
            "SELECT count(*) FROM session s
              WHERE EXISTS (SELECT 1 FROM turn t WHERE t.session_id = s.id)
                AND s.kept_turn_count != (SELECT count(*) FROM turn t WHERE t.session_id = s.id)",
        )?,
        orphans: count(
            "SELECT count(*) FROM turn t
              WHERE NOT EXISTS (SELECT 1 FROM session s WHERE s.id = t.session_id)",
        )?,
        unindexed: count("SELECT count(*) FROM turn")? - count("SELECT count(*) FROM turn_fts")?,
    })
}

/// How much text the index holds, and how much of it was SAID recently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextVolume {
    pub turns: i64,
    pub text_bytes: i64,
    pub recent_turns: i64,
    pub recent_text_bytes: i64,
}

/// Stored turns and their text bytes, in total and for turns whose `ts` (when
/// the words were said) is at or after `since`. Keyed on `ts`, never on when a
/// row was written: an import of old transcripts writes a lot in one day and
/// says nothing about the rate at which people talk. A turn with no `ts` is
/// never recent. One pass over `turn`.
pub fn text_volume(conn: &Connection, since: tp_core::Millis) -> Result<TextVolume> {
    Ok(conn.query_row(
        "SELECT count(*),
                coalesce(sum(length(CAST(text AS BLOB))), 0),
                coalesce(sum(ts >= ?1), 0),
                coalesce(sum(CASE WHEN ts >= ?1 THEN length(CAST(text AS BLOB)) END), 0)
           FROM turn",
        [since.get()],
        |r| {
            Ok(TextVolume {
                turns: r.get(0)?,
                text_bytes: r.get(1)?,
                recent_turns: r.get(2)?,
                recent_text_bytes: r.get(3)?,
            })
        },
    )?)
}

/// One origin's sessions: how many, how many started recently, and the bytes the
/// database spends on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionVolume {
    pub sessions: i64,
    pub recent_sessions: i64,
    pub storage_bytes: i64,
}

/// What `fl verify`'s growth estimate is made of: stored text and what it costs,
/// and each origin's session rows and what they cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageVolume {
    pub text: TextVolume,
    pub text_storage_bytes: i64,
    pub interactive: SessionVolume,
    pub programmatic: SessionVolume,
}

/// Columns of `session` that hold variable-length data, for weighing one row
/// against another.
const SESSION_PAYLOAD_COLUMNS: [&str; 14] = [
    "id",
    "machine_id",
    "runtime_id",
    "native_id",
    "cwd",
    "title",
    "source_path",
    "premise",
    "search_text",
    "topics",
    "title_user",
    "title_ai",
    "title_derived",
    "content_hash",
];

/// Bytes of the file each side of the index takes, measured from its pages
/// (`dbstat`), not modelled.
///
/// Text is `turn` with its indexes and `turn_fts`, so a byte of text is billed
/// what it really costs to store and search. Session rows are `session` and
/// `scan_state` (one row per transcript) with their indexes, which cannot be
/// told apart by origin from the pages alone, so they are split by each origin's
/// share of the rows' payload bytes (every variable-length column, plus a fixed
/// 48 bytes for the integers and the row header). The full-text table is billed
/// to interactive sessions: a programmatic row has no entry in it.
///
/// `since` bounds "recent" for turns by their `ts` and for sessions by when
/// they started (the last turn when no start was recorded). Nothing here is
/// keyed on when a row was written: an import writes a hundred days in an
/// afternoon.
///
/// One pass over every page of the file, like `quick_check`.
pub fn storage_volume(conn: &Connection, since: tp_core::Millis) -> Result<StorageVolume> {
    let text = text_volume(conn, since)?;

    let mut by_table: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT m.tbl_name, sum(d.pgsize) FROM dbstat d JOIN sqlite_master m ON m.name = d.name
          WHERE d.aggregate = TRUE GROUP BY m.tbl_name",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (table, bytes) = row?;
        by_table.insert(table, bytes);
    }
    let sum = |keep: &dyn Fn(&str) -> bool| -> i64 {
        by_table
            .iter()
            .filter(|(t, _)| keep(t))
            .map(|(_, b)| b)
            .sum()
    };
    let text_storage_bytes = sum(&|t| t == "turn" || t.starts_with("turn_fts"));
    let session_rows_bytes = sum(&|t| t == "session" || t == "scan_state");
    let fts_bytes = sum(&|t| t.starts_with("session_fts"));

    let payload = SESSION_PAYLOAD_COLUMNS
        .iter()
        .map(|c| format!("coalesce(length(CAST({c} AS BLOB)), 0)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let mut stmt = conn.prepare(&format!(
        "SELECT origin, count(*), coalesce(sum(coalesce(started_at, last_turn_at) >= ?1), 0),
                coalesce(sum(48 + {payload}), 0)
           FROM session GROUP BY origin"
    ))?;
    // (sessions, recent, payload) per origin.
    let mut seen = std::collections::HashMap::new();
    for row in stmt.query_map([since.get()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            (
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ),
        ))
    })? {
        let (origin, counts) = row?;
        seen.insert(origin, counts);
    }
    let total_payload: i64 = seen.values().map(|c| c.2).sum();
    let class = |origin: &str, extra: i64| -> SessionVolume {
        let (sessions, recent_sessions, payload) = seen.get(origin).copied().unwrap_or_default();
        let share = if total_payload > 0 {
            session_rows_bytes as f64 * payload as f64 / total_payload as f64
        } else {
            0.0
        };
        SessionVolume {
            sessions,
            recent_sessions,
            storage_bytes: share.round() as i64 + extra,
        }
    };
    Ok(StorageVolume {
        text,
        text_storage_bytes,
        interactive: class("interactive", fts_bytes),
        programmatic: class("programmatic", 0),
    })
}

/// The earliest moment anything in the index happened: a turn's `ts`, or a
/// session's start (its last turn when no start was recorded). `None` when
/// nothing carries a usable timestamp.
pub fn oldest_activity_ms(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT min(ts) FROM (
            SELECT ts FROM turn WHERE ts > 0
            UNION ALL
            SELECT coalesce(started_at, last_turn_at) FROM session
             WHERE coalesce(started_at, last_turn_at) > 0)",
        [],
        |r| r.get(0),
    )?)
}

pub fn turn_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT count(*) FROM turn", [], |r| r.get(0))?)
}

#[cfg(test)]
mod turn_columns_tests {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;

    /// A session row that cannot be read is not a session with no file. The
    /// caller stats what it is handed and reports the rest as unscannable, so
    /// a dropped row becomes a claim that the window was fully covered.
    #[test]
    fn a_row_that_cannot_be_read_is_an_error_not_a_short_list() {
        let db = Db::open_in_memory().unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("codex", "/tmp").unwrap();
        let conn = db.conn();
        let session = |id: &str, path_sql: &str| {
            conn.execute(
                &format!(
                    "INSERT INTO session(id, machine_id, runtime_id, native_id, source_path,
                                         last_turn_at, turn_count)
                     VALUES ('{id}', 'm1', 'codex', '{id}', {path_sql}, 10, 3)"
                ),
                [],
            )
            .unwrap();
        };
        session("good", "'/tmp/good.jsonl'");
        // Text that is not UTF-8: storable, unreadable as a Rust `String`.
        session("bad", "CAST(X'FF' AS TEXT)");

        assert!(
            sessions_claiming_a_file(conn, 0, None).is_err(),
            "an unreadable claim must be reported, not dropped from the answer"
        );
    }

    /// The rate is turns said recently, by their `ts`; a day on which a backlog
    /// of old transcripts was imported adds nothing to it. Bytes are the stored
    /// text's, in UTF-8, not characters.
    #[test]
    fn text_volume_counts_when_it_was_said_not_when_it_was_written() {
        let db = Db::open_in_memory().unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("codex", "/tmp").unwrap();
        let conn = db.conn();
        conn.execute(
            "INSERT INTO session(id, machine_id, runtime_id, native_id) VALUES ('s', 'm1', 'codex', 's')",
            [],
        )
        .unwrap();
        let day = 86_400_000i64;
        let now = 1_800_000_000_000i64;
        let turn = |seq: i64, ts: Option<i64>, text: &str| {
            conn.execute(
                "INSERT INTO turn(session_id, seq, role, ts, text) VALUES ('s', ?1, 'user', ?2, ?3)",
                rusqlite::params![seq, ts, text],
            )
            .unwrap();
        };
        // Three turns said 100 days ago, all written just now (an import).
        for seq in 0..3 {
            turn(seq, Some(now - 100 * day), &"x".repeat(1000));
        }
        turn(3, Some(now - day), &"y".repeat(500));
        // Three bytes per character.
        turn(4, Some(now - day), &"\u{7ebf}".repeat(100));
        turn(5, None, &"z".repeat(200));

        let v = text_volume(conn, tp_core::Millis::new(now - 30 * day)).unwrap();
        assert_eq!(
            v,
            TextVolume {
                turns: 6,
                text_bytes: 3000 + 500 + 300 + 200,
                recent_turns: 2,
                recent_text_bytes: 800,
            }
        );
    }

    /// `turn_count` is turns PARSED; the stored turns are the filtered subset
    /// (text only, no duplicates, capped), so the two differ for every session.
    /// The count verify can hold a session to is the one the indexer keeps of
    /// what it stored, `kept_turn_count`.
    #[test]
    fn verify_compares_stored_turns_with_the_kept_count_not_the_parsed_count() {
        let db = Db::open_in_memory().unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("codex", "/tmp").unwrap();
        let conn = db.conn();
        let session = |id: &str, parsed: i64, kept: i64| {
            conn.execute(
                "INSERT INTO session(id, machine_id, runtime_id, native_id, turn_count, kept_turn_count)
                 VALUES (?1, 'm1', 'codex', ?1, ?2, ?3)",
                rusqlite::params![id, parsed, kept],
            )
            .unwrap();
        };
        let turn = |id: &str, seq: i64| {
            conn.execute(
                "INSERT INTO turn(session_id, seq, role, text) VALUES (?1, ?2, 'user', 'x')",
                rusqlite::params![id, seq],
            )
            .unwrap();
        };
        // No stored turns: nothing to disagree with.
        session("index-only", 500, 0);
        // 500 parsed, 2 kept and 2 stored: healthy.
        session("stored-ok", 500, 2);
        turn("stored-ok", 1);
        turn("stored-ok", 2);
        assert_eq!(verify_counts(conn, false).unwrap().miscounted, 0);

        // The indexer says 9 were kept and only 1 is there.
        session("stored-bad", 9, 9);
        turn("stored-bad", 1);
        assert_eq!(verify_counts(conn, false).unwrap().miscounted, 1);
    }

    fn storage_db() -> crate::Db {
        let db = Db::open_in_memory().unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("codex", "/tmp").unwrap();
        db
    }

    fn session_row(
        conn: &Connection,
        id: &str,
        origin: &str,
        started_at: Option<i64>,
        premise: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO session(id, machine_id, runtime_id, native_id, cwd, title, source_path,
                                 started_at, last_turn_at, origin, premise)
             VALUES (?1, 'm1', 'codex', ?1, '/w/proj', 'a title', '/w/proj/x.jsonl', ?2, ?2, ?3, ?4)",
            rusqlite::params![id, started_at, origin, premise],
        )
        .unwrap();
    }

    /// Sessions are counted by when they STARTED. An import writes a hundred
    /// days of them in one afternoon and says nothing about how many a day a
    /// machine makes.
    #[test]
    fn sessions_are_recent_by_their_start_not_by_when_they_were_written() {
        let db = storage_db();
        let conn = db.conn();
        let day = 86_400_000i64;
        let now = 1_800_000_000_000i64;
        for i in 0..3 {
            session_row(
                conn,
                &format!("old-p{i}"),
                "programmatic",
                Some(now - 100 * day),
                None,
            );
        }
        for i in 0..2 {
            session_row(
                conn,
                &format!("new-p{i}"),
                "programmatic",
                Some(now - day),
                None,
            );
        }
        session_row(
            conn,
            "new-i",
            "interactive",
            Some(now - day),
            Some("an ask"),
        );
        // No start recorded: the last turn stands in; neither: never recent.
        conn.execute(
            "INSERT INTO session(id, machine_id, runtime_id, native_id, last_turn_at, origin)
             VALUES ('no-start', 'm1', 'codex', 'no-start', ?1, 'programmatic')",
            [now - day],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session(id, machine_id, runtime_id, native_id, origin)
             VALUES ('no-time', 'm1', 'codex', 'no-time', 'programmatic')",
            [],
        )
        .unwrap();

        let v = storage_volume(conn, tp_core::Millis::new(now - 30 * day)).unwrap();
        assert_eq!(
            (v.programmatic.sessions, v.programmatic.recent_sessions),
            (7, 3)
        );
        assert_eq!(
            (v.interactive.sessions, v.interactive.recent_sessions),
            (1, 1)
        );
    }

    /// Bytes are measured from the file's own pages, split by what the rows
    /// hold: text is billed what `turn` and its index take, per byte of text;
    /// session rows what `session` (with its indexes) and the FTS table take.
    /// The parts cannot add up to more than the database uses.
    #[test]
    fn storage_is_measured_per_origin_and_for_text() {
        let db = storage_db();
        let conn = db.conn();
        let now = 1_800_000_000_000i64;
        let ask = "a long ask about herons ".repeat(20);
        for i in 0..200 {
            session_row(conn, &format!("p{i}"), "programmatic", Some(now), None);
        }
        for i in 0..20 {
            let id = format!("i{i}");
            session_row(conn, &id, "interactive", Some(now), Some(&ask));
            conn.execute(
                "INSERT INTO turn(session_id, seq, role, ts, text) VALUES (?1, 1, 'user', ?2, ?3)",
                rusqlite::params![id, now, ask],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_fts(session_id, title, search_text) VALUES (?1, 'a title', ?2)",
                rusqlite::params![id, ask],
            )
            .unwrap();
        }

        let v = storage_volume(conn, tp_core::Millis::new(0)).unwrap();
        assert!(v.text_storage_bytes > 0, "{v:?}");
        assert!(v.programmatic.storage_bytes > 0, "{v:?}");
        assert!(
            v.interactive.storage_bytes / v.interactive.sessions
                > v.programmatic.storage_bytes / v.programmatic.sessions,
            "an interactive row (premise, FTS row) costs no more than a locator: {v:?}"
        );
        let pragma = |p: &str| -> i64 {
            conn.query_row(&format!("PRAGMA {p}"), [], |r| r.get(0))
                .unwrap()
        };
        let live = (pragma("page_count") - pragma("freelist_count")) * pragma("page_size");
        let parts =
            v.text_storage_bytes + v.interactive.storage_bytes + v.programmatic.storage_bytes;
        assert!(parts <= live, "{v:?}");
        assert!(
            parts * 2 > live,
            "most of the file is unaccounted for: {v:?}"
        );
    }

    #[test]
    fn the_oldest_activity_is_the_earliest_turn_or_session_start() {
        let db = storage_db();
        let conn = db.conn();
        assert_eq!(oldest_activity_ms(conn).unwrap(), None);
        // A session with no turns still dates the history.
        session_row(conn, "s1", "programmatic", Some(500), None);
        assert_eq!(oldest_activity_ms(conn).unwrap(), Some(500));
        conn.execute(
            "INSERT INTO turn(session_id, seq, role, ts, text) VALUES ('s1', 1, 'user', 300, 'x')",
            [],
        )
        .unwrap();
        assert_eq!(oldest_activity_ms(conn).unwrap(), Some(300));
        // Turns with no usable ts do not count; nor does a start of zero.
        conn.execute("UPDATE turn SET ts = 0", []).unwrap();
        conn.execute(
            "UPDATE session SET started_at = NULL, last_turn_at = 700",
            [],
        )
        .unwrap();
        assert_eq!(oldest_activity_ms(conn).unwrap(), Some(700));
    }
}

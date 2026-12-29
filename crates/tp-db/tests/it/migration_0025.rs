//! Migration 0025: kept turns, a trigram `turn_fts`, and a re-read of every
//! transcript so the turns get written.

use rusqlite::Connection;
use tp_db::Db;

fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn seed_session(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO session(id, machine_id, runtime_id, native_id) VALUES (?1, 'm1', 'claude_code', ?1)",
        [id],
    )
    .unwrap();
}

/// Three Han characters, written as escapes so the source stays ASCII.
const HAN: &str = "\u{7ebf}\u{6027}\u{5c42}";

fn fts_hits(conn: &Connection, q: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM turn_fts WHERE turn_fts MATCH ?1",
        [format!("\"{q}\"")],
        |r| r.get(0),
    )
    .unwrap()
}

/// The reason for the migration: unicode61 makes a run of Han one token, so a
/// three-character query never matched inside a sentence.
#[test]
fn turn_text_is_found_by_substring_in_any_script_and_forgotten_on_delete() {
    let db = Db::open_in_memory().unwrap();
    db.ensure_self_machine("m1", "TestMac").unwrap();
    db.ensure_runtime("claude_code", "/root").unwrap();
    let conn = db.conn();
    seed_session(conn, "s1");
    conn.execute(
        "INSERT INTO turn(session_id, seq, role, text)
         VALUES ('s1', 1, 'user', ?1), ('s1', 2, 'assistant', 'the vllm server on gpu0')",
        [format!("{HAN}\u{7684}\u{5b9e}\u{73b0}")],
    )
    .unwrap();
    assert_eq!(fts_hits(conn, HAN), 1, "a Han substring found nothing");
    assert_eq!(
        fts_hits(conn, "llm serv"),
        1,
        "an ASCII substring found nothing"
    );
    conn.execute("DELETE FROM turn WHERE seq = 1", []).unwrap();
    assert_eq!(fts_hits(conn, HAN), 0, "a deleted turn is still searchable");
}

/// An existing install has sessions and scan positions but no stored turns.
/// The positions must go, or every unchanged transcript is skipped forever and
/// its turns are never written; turns that are already there must be searchable
/// and counted.
#[test]
fn upgrade_forgets_scan_positions_and_counts_existing_turns() {
    let conn = Connection::open_in_memory().unwrap();
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    let before: Vec<_> = files
        .iter()
        .filter(|p| p.file_name().unwrap().to_string_lossy().as_ref() < "0025")
        .collect();
    for f in before {
        conn.execute_batch(&std::fs::read_to_string(f).unwrap())
            .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO machine(id, name, is_self, trust, created_at) VALUES ('m1', 'T', 1, 'self', 0);
         INSERT INTO runtime(id, root) VALUES ('claude_code', '/root');",
    )
    .unwrap();
    seed_session(&conn, "indexed");
    seed_session(&conn, "stored");
    conn.execute(
        "INSERT INTO turn(session_id, seq, role, text) VALUES
           ('stored', 1, 'user', ?1), ('stored', 2, 'assistant', 'b'), ('stored', 3, 'user', 'c')",
        [HAN],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO scan_state(inode, source_path, session_id, byte_offset, last_seq, mtime_ms, size)
         VALUES (1, '/a', 'indexed', 10, 4, 5, 10), (2, '/b', 'stored', 20, 3, 6, 20);",
    )
    .unwrap();

    let new = std::fs::read_to_string(
        files
            .iter()
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("0025"))
            .expect("migration 0025 exists"),
    )
    .unwrap();
    conn.execute_batch(&new).unwrap();

    assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM scan_state"), 0);
    assert_eq!(
        one::<i64>(
            &conn,
            "SELECT kept_turn_count FROM session WHERE id = 'stored'"
        ),
        3
    );
    assert_eq!(
        one::<i64>(
            &conn,
            "SELECT kept_turn_count FROM session WHERE id = 'indexed'"
        ),
        0
    );
    assert_eq!(
        fts_hits(&conn, HAN),
        1,
        "existing turns were not re-indexed"
    );
}

//! Migration 0026: `session.origin`, and a re-read of every transcript so each
//! session is classified from its own file.

use rusqlite::Connection;
use tp_db::Db;

fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn seed(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO session(id, machine_id, runtime_id, native_id) VALUES (?1, 'm1', 'claude_code', ?1)",
        [id],
    )
    .unwrap();
}

/// An install from before the column has sessions and scan positions and no
/// way to tell which sessions a program wrote. The positions must go, or every
/// unchanged transcript is skipped and never classified; the sessions already
/// there are interactive until their file says otherwise.
#[test]
fn upgrade_defaults_to_interactive_and_forgets_scan_positions() {
    let conn = Connection::open_in_memory().unwrap();
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    for f in files
        .iter()
        .filter(|p| p.file_name().unwrap().to_string_lossy().as_ref() < "0026")
    {
        conn.execute_batch(&std::fs::read_to_string(f).unwrap())
            .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO machine(id, name, is_self, trust, created_at) VALUES ('m1', 'T', 1, 'self', 0);
         INSERT INTO runtime(id, root) VALUES ('claude_code', '/root');",
    )
    .unwrap();
    seed(&conn, "old");
    conn.execute_batch(
        "INSERT INTO scan_state(inode, source_path, session_id, byte_offset, last_seq, mtime_ms, size)
         VALUES (1, '/a', 'old', 10, 4, 5, 10);",
    )
    .unwrap();

    let new = std::fs::read_to_string(
        files
            .iter()
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("0026"))
            .expect("migration 0026 exists"),
    )
    .unwrap();
    conn.execute_batch(&new).unwrap();

    assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM scan_state"), 0);
    assert_eq!(
        one::<String>(&conn, "SELECT origin FROM session WHERE id = 'old'"),
        "interactive"
    );
}

#[test]
fn origin_is_a_closed_set() {
    let db = Db::open_in_memory().unwrap();
    db.ensure_self_machine("m1", "TestMac").unwrap();
    db.ensure_runtime("claude_code", "/root").unwrap();
    let conn = db.conn();
    seed(conn, "s1");
    conn.execute("UPDATE session SET origin = 'programmatic'", [])
        .unwrap();
    assert!(
        conn.execute("UPDATE session SET origin = 'robot'", [])
            .is_err(),
        "a value outside the set was accepted"
    );
}

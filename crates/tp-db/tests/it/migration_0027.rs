//! Migration 0027: programmatic sessions shrink to a locator row.

use rusqlite::Connection;

fn one<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn migrations() -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files
}

/// A database as 0026 left it, with one fat programmatic row (everything an
/// earlier version stored) and one interactive row, each in the FTS table.
fn before() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    for f in migrations()
        .iter()
        .filter(|p| p.file_name().unwrap().to_string_lossy().as_ref() < "0027")
    {
        conn.execute_batch(&std::fs::read_to_string(f).unwrap())
            .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO machine(id, name, is_self, trust, created_at) VALUES ('m1', 'T', 1, 'self', 0);
         INSERT INTO runtime(id, root) VALUES ('claude_code', '/root');",
    )
    .unwrap();
    let long_title = "\u{7ebf}".repeat(200);
    conn.execute(
        "INSERT INTO session(id, machine_id, runtime_id, native_id, cwd, title, source_path,
                             started_at, last_turn_at, turn_count, content_available, origin,
                             premise, search_text, topics, title_user, title_ai, title_derived,
                             content_hash)
         VALUES ('batch', 'm1', 'claude_code', 'batch', '/w/b', ?1, '/w/b.jsonl', 5, 9, 7, 1,
                 'programmatic', 'p', 'excerpt', 'a b', 'u', 'a', 'd', 'h')",
        [&long_title],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO session(id, machine_id, runtime_id, native_id, title, origin, premise)
         VALUES ('talk', 'm1', 'claude_code', 'talk', 'osprey cache', 'interactive', 'premise');
         INSERT INTO session_fts(rowid, session_id, title, search_text)
           VALUES (1, 'batch', 'batch title', 'excerpt'), (2, 'talk', 'osprey cache', '');
         UPDATE session SET fts_rowid = 1 WHERE id = 'batch';
         UPDATE session SET fts_rowid = 2 WHERE id = 'talk';
         INSERT INTO scan_state(inode, source_path, session_id, byte_offset, last_seq)
           VALUES (1, '/w/b.jsonl', 'batch', 10, 2);",
    )
    .unwrap();
    conn
}

fn apply(conn: &Connection) {
    let file = migrations()
        .into_iter()
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("0027"))
        .expect("migration 0027 exists");
    conn.execute_batch(&std::fs::read_to_string(file).unwrap())
        .unwrap();
}

#[test]
fn a_programmatic_row_shrinks_to_a_locator_and_leaves_the_fts_table() {
    let conn = before();
    apply(&conn);

    let title: String = one(&conn, "SELECT title FROM session WHERE id = 'batch'");
    assert_eq!(title.chars().count(), 80);
    assert!(title.chars().all(|c| c == '\u{7ebf}'));
    for column in [
        "premise",
        "search_text",
        "topics",
        "title_user",
        "title_ai",
        "title_derived",
        "content_hash",
        "fts_rowid",
    ] {
        let kept: Option<String> = one(
            &conn,
            &format!("SELECT CAST({column} AS TEXT) FROM session WHERE id = 'batch'"),
        );
        assert_eq!(kept, None, "{column} was kept");
    }
    let (cwd, source, started, last, turns, available, origin): (
        String,
        String,
        i64,
        i64,
        i64,
        i64,
        String,
    ) = conn
        .query_row(
            "SELECT cwd, source_path, started_at, last_turn_at, turn_count,
                    content_available, origin FROM session WHERE id = 'batch'",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        (
            cwd.as_str(),
            source.as_str(),
            started,
            last,
            turns,
            available,
            origin.as_str()
        ),
        ("/w/b", "/w/b.jsonl", 5, 9, 7, 1, "programmatic")
    );
    assert_eq!(
        one::<i64>(
            &conn,
            "SELECT count(*) FROM session_fts WHERE session_id = 'batch'"
        ),
        0
    );
    // Classification is done: no file needs reading again.
    assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM scan_state"), 1);
}

#[test]
fn an_interactive_row_and_its_fts_row_are_untouched() {
    let conn = before();
    apply(&conn);
    assert_eq!(
        one::<String>(&conn, "SELECT premise FROM session WHERE id = 'talk'"),
        "premise"
    );
    assert_eq!(
        one::<i64>(&conn, "SELECT fts_rowid FROM session WHERE id = 'talk'"),
        2
    );
    assert_eq!(
        one::<i64>(
            &conn,
            "SELECT count(*) FROM session_fts WHERE session_fts MATCH '\"osprey\"'"
        ),
        1
    );
    assert_eq!(one::<i64>(&conn, "SELECT count(*) FROM session_fts"), 1);
}

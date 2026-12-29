//! The irreplaceable count decides whether losing the database file is an
//! inconvenience or a loss, so a row the reader cannot decode must stop the
//! count rather than shrink it: a smaller number reads as better news.

use tp_app::App;

fn insert_session(db: &tp_db::Db, id: &str, native: &str, turn_count: &str) {
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO session (id, machine_id, runtime_id, native_id, turn_count)
             VALUES ('{id}', 'm1', 'claude_code', '{native}', {turn_count})"
        ))
        .unwrap();
}

#[test]
fn a_session_row_that_cannot_be_read_fails_the_count() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("teleport.db");
    {
        let db = tp_db::Db::open(&db_path).unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("claude_code", "/root").unwrap();
        insert_session(&db, "good", "n1", "3");
    }
    {
        let db = tp_db::Db::open(&db_path).unwrap();
        // Text that is not UTF-8: storable, unreadable as a Rust `String`.
        insert_session(&db, "bad", "n2", "3");
        insert_turn(&db, "bad", 1);
        db.conn()
            .execute_batch("UPDATE session SET source_path = CAST(X'FF' AS TEXT) WHERE id = 'bad'")
            .unwrap();
    }

    let app = App::open(&db_path, &dir.path().join("key")).unwrap();
    let counted = app.irreplaceable();
    assert!(
        counted.is_err(),
        "a row that could not be read was dropped and the rest handed back as the whole answer: {counted:?}"
    );
}

fn insert_turn(db: &tp_db::Db, session: &str, seq: i64) {
    db.conn()
        .execute_batch(&format!(
            "INSERT INTO turn (session_id, seq, role, text) VALUES ('{session}', {seq}, 'user', 'x')"
        ))
        .unwrap();
}

/// An index row's `turn_count` is turns seen, not turns stored; losing the
/// database loses nothing for it, however old its transcript is.
#[test]
fn only_stored_turns_are_irreplaceable() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("teleport.db");
    {
        let db = tp_db::Db::open(&db_path).unwrap();
        db.ensure_self_machine("m1", "TestMac").unwrap();
        db.ensure_runtime("claude_code", "/root").unwrap();
        // Index-only: a big count, a transcript that is gone, no stored turns.
        insert_session(&db, "indexed", "n1", "9000");
        // Stored: two turns, transcript gone.
        insert_session(&db, "kept", "n2", "2");
        insert_turn(&db, "kept", 1);
        insert_turn(&db, "kept", 2);
    }
    let app = App::open(&db_path, &dir.path().join("key")).unwrap();
    assert_eq!(app.irreplaceable().unwrap(), (1, 2));
}

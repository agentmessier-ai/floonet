-- The session index: locate everything, keep a little. See README.md,
-- "The session index".
--
-- `session` already carries the columns a locate query needs (cwd, title,
-- source_path, started_at, last_turn_at, turn_count); it was empty only
-- because nothing wrote it. These four columns make the row honest about
-- whether its transcript still exists and what the session was asked.
ALTER TABLE session ADD COLUMN indexed_at INTEGER;
ALTER TABLE session ADD COLUMN content_hash TEXT;
ALTER TABLE session ADD COLUMN content_available INTEGER NOT NULL DEFAULT 1;
ALTER TABLE session ADD COLUMN premise TEXT;

-- One row per term, so a term can be weighted and aged. Terms are mechanical:
-- words, identifiers and CJK n-grams from the request, the title, the last
-- conclusion and the paths touched. No model call, and nothing from tool
-- output.
CREATE TABLE session_topic (
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  term       TEXT NOT NULL,
  weight     REAL NOT NULL,
  PRIMARY KEY (session_id, term)
) STRICT;
CREATE INDEX session_topic_term ON session_topic(term);

-- Standalone FTS: one row per session, rebuilt when a session's terms change.
CREATE VIRTUAL TABLE session_fts USING fts5(
  session_id UNINDEXED, title, premise, topics, tokenize='unicode61'
);

-- Where the scan stopped in a file. Keyed by inode, as the old ingest state
-- was: a rename must not become a re-read.
CREATE TABLE scan_state (
  inode       INTEGER PRIMARY KEY,
  source_path TEXT NOT NULL,
  session_id  TEXT NOT NULL,
  byte_offset INTEGER NOT NULL,
  last_seq    INTEGER NOT NULL,
  mtime_ms    INTEGER,
  size        INTEGER
) STRICT;
CREATE INDEX scan_state_session ON scan_state(session_id);

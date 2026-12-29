-- Kept turns: the text of a session, stored on every index pass.
-- See README.md, "The session index".
--
-- The indexer used to keep a 2000-character excerpt and search that. A topic
-- discussed after the first few turns was invisible. It now stores the
-- structurally filtered turns (typed user text and assistant text; no tool
-- calls, results, thinking or sidechains), and search reads them.

-- Provenance. `content_hash` dedups a session's repeated inputs; `source` says
-- which writer produced the row (scan | curator | backfill). `labeler` waits
-- for phase 2, which is the first thing that would write it.
ALTER TABLE turn ADD COLUMN content_hash TEXT;
ALTER TABLE turn ADD COLUMN source       TEXT;

-- What the indexer stored for the session, and whether it had to leave turns
-- out to stay inside the per-session cap. `turn_count` stays "turns parsed":
-- the stored set is a filtered subset, so verify compares against this one.
ALTER TABLE session ADD COLUMN kept_turn_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE session ADD COLUMN turns_truncated INTEGER NOT NULL DEFAULT 0;

-- Turns that were stored before this migration (none on an install that only
-- ever ran the scan indexer) still have to agree with the count.
UPDATE session SET kept_turn_count = t.n
  FROM (SELECT session_id, count(*) AS n FROM turn GROUP BY session_id) AS t
 WHERE session.id = t.session_id;

-- `turn_fts` was unicode61 over text, thinking and tool_calls, which makes a
-- run of Han, Kana or Thai a single token. Trigram over `text` is the same
-- language-agnostic substring search `session_fts` already uses. It stays
-- external-content, so the text is stored once, in `turn`.
DROP TRIGGER turn_ai;
DROP TRIGGER turn_ad;
DROP TABLE turn_fts;
CREATE VIRTUAL TABLE turn_fts USING fts5(
  text,
  content='turn', content_rowid='id',
  tokenize='trigram'
);
-- Turns are immutable: only insert and delete need to stay in sync.
CREATE TRIGGER turn_ai AFTER INSERT ON turn BEGIN
  INSERT INTO turn_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER turn_ad AFTER DELETE ON turn BEGIN
  INSERT INTO turn_fts(turn_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
INSERT INTO turn_fts(turn_fts) VALUES ('rebuild');

-- Every transcript is read again once, so the turns of sessions indexed before
-- this migration get written. Without this, `scan_state` says the file is
-- unchanged and the pass skips it until the runtime next appends to it.
-- Sessions whose transcript is already gone have no scan position to lose.
DELETE FROM scan_state;

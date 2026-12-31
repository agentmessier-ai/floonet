-- Key the FTS row by a stored rowid so a per-file rebuild is a lookup.
--
-- `session_fts.session_id` is an UNINDEXED column, so `DELETE ... WHERE
-- session_id = ?` scans the whole FTS table: ~70 ms at 206k rows, paid once per
-- file, which made indexing quadratic (20 s per 2k files grew to 1,040 s per
-- 15k). FTS5 rowids are explicit and cheap to look up.
--
-- The rowid is stored on `session`, not derived from `session.rowid`: the
-- table has a TEXT primary key, so VACUUM may renumber its rowids, whereas
-- this column and the FTS table's own rowids survive it.
ALTER TABLE session ADD COLUMN fts_rowid INTEGER;

-- Rebuild linearly, once, with rowids we control.
DELETE FROM session_fts;
INSERT INTO session_fts(rowid, session_id, title, search_text)
SELECT rowid, id, COALESCE(title, ''), COALESCE(search_text, '') FROM session;
UPDATE session SET fts_rowid = rowid;

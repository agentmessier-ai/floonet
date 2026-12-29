-- A programmatic session keeps a locator row and nothing that held its words.
-- See README.md, "The session index".
--
-- Measured after a full reindex: 7 MB of kept text, 205,869 programmatic rows,
-- and a 0.92 GB database. The `session` table (394 MB) and `session_fts`
-- (about 254 MB) were mostly the title, premise and legacy excerpt of runs a
-- program started, and that machine starts about 200,000 of them a month. They
-- are what grows the file, not text. Nothing searches them (topic search leaves
-- them out), so they keep what a "which batch jobs ran that day" question
-- needs: where, when, how long, and a title cut to 80 characters.
--
-- Classification is already done (0026 re-read every transcript), so no scan
-- position is reset.

-- Out of the FTS table: rebuilt from the interactive rows, under the rowids
-- they already have, so `session.fts_rowid` stays valid for them. Programmatic
-- rows were 205,869 of 206,313, so deleting them one rowid at a time would
-- tombstone nearly the whole index to keep 0.2% of it. Measured on 40,000
-- synthetic rows (release build): 8.6 s for the deletes plus 1.8 s for an FTS5
-- 'optimize' and a file 33 MB larger afterwards, against 0.4 s for this and no
-- growth, which matters on a disk that is nearly full. The old pages go to the
-- freelist; only VACUUM returns them to the filesystem.
DROP TABLE session_fts;
CREATE VIRTUAL TABLE session_fts USING fts5(
  session_id UNINDEXED, title, search_text, tokenize='trigram'
);
INSERT INTO session_fts(rowid, session_id, title, search_text)
SELECT fts_rowid, id, COALESCE(title, ''), COALESCE(search_text, '')
  FROM session
 WHERE origin = 'interactive' AND fts_rowid IS NOT NULL;

-- Columns the indexer no longer writes for a programmatic row, and the ones an
-- earlier version filled: premise (the ask), search_text (the retired excerpt),
-- topics, the three title_* columns of the retired ingest, content_hash. The
-- title is cut by characters (`substr`), which is a character boundary.
UPDATE session
   SET title = substr(title, 1, 80),
       premise = NULL, search_text = NULL, topics = NULL,
       title_user = NULL, title_ai = NULL, title_derived = NULL,
       content_hash = NULL, fts_rowid = NULL
 WHERE origin = 'programmatic';

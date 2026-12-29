-- Who started the session: a person at a terminal, or a program (`claude -p`,
-- the Agent SDK, `codex exec`). See README.md, "The session index".
--
-- Measured after a full import, about 95% of the stored text came from
-- programmatic runs, not from anyone typing, and their evaluation prompts
-- crowded the top of every topic search. The indexer now classifies each
-- session from its own transcript (the runtime states it) and stores no turns
-- for a programmatic one; the session row stays, as a locator.
--
-- A closed text set rather than a boolean: it reads in a query and in a row
-- dump, and a third origin would not need another column. Unknown is
-- 'interactive' (a runtime that states nothing is never guessed at), which is
-- also what every existing row is until its file is read again.
ALTER TABLE session ADD COLUMN origin TEXT NOT NULL DEFAULT 'interactive'
  CHECK (origin IN ('interactive', 'programmatic'));

-- Nothing here can classify without reading the transcript, so every
-- transcript is read again once; `scan_state` would otherwise say each
-- unchanged file needs nothing. The pass from byte 0 sets `origin` and, for a
-- programmatic session, deletes the turns the earlier pass stored. A session
-- whose transcript is already gone has no position to lose and keeps what it
-- has: it can no longer be classified.
DELETE FROM scan_state;

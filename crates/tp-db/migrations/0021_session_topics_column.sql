-- The per-term table was the wrong shape at this corpus size.
--
-- Measured after the first full backfill: 229,847 sessions (the automated
-- pipelines create one per run), 26.6 M session_topic rows, 3.9 GB. The
-- session id — 100+ characters — repeats on every row, and most of those terms
-- are never searched. The index must stay small enough to be worth having.
--
-- Keep the 20 heaviest terms per session as one space-joined string, and let
-- `session_fts` be the only search structure. The premise is capped at 512
-- characters for the same reason: 2 KB times 230k sessions is most of the
-- 675 MB the session table had grown to.
ALTER TABLE session ADD COLUMN topics TEXT;

UPDATE session SET topics = (
  SELECT group_concat(term, ' ') FROM (
    SELECT term FROM session_topic
     WHERE session_id = session.id
     ORDER BY weight DESC, term
     LIMIT 20
  )
);

UPDATE session SET premise = substr(premise, 1, 512) WHERE length(premise) > 512;

DROP TABLE session_topic;

-- Rebuild from the compact column; the old rows carried every term.
DELETE FROM session_fts;
INSERT INTO session_fts(session_id, title, premise, topics)
SELECT id, COALESCE(title, ''), COALESCE(premise, ''), COALESCE(topics, '') FROM session;

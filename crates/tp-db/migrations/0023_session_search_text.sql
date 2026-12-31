-- Standard search over a bounded excerpt, replacing hand-picked terms.
--
-- The trigram tokenizer (0022) removed the need for a tokenizer, but the FTS
-- row was still built from our own term list, so "which words survive" was
-- still our decision — the reason a term mentioned mid-session could vanish.
-- Instead, each session keeps a bounded slice of its own text (user turns plus
-- evenly sampled assistant turns, capped by the indexer) and that text is what
-- the trigram index covers. No tokenization, no per-language rules, no term
-- selection. The cost is size, and the excerpt is capped for the same reason.
ALTER TABLE session ADD COLUMN search_text TEXT;

-- Existing rows keep what was stored before: the premise and the term list.
-- A re-index replaces this with a real excerpt.
UPDATE session SET search_text = trim(COALESCE(premise, '') || ' ' || COALESCE(topics, ''));

DROP TABLE session_fts;
CREATE VIRTUAL TABLE session_fts USING fts5(
  session_id UNINDEXED, title, search_text, tokenize='trigram'
);
INSERT INTO session_fts(session_id, title, search_text)
SELECT id, COALESCE(title, ''), COALESCE(search_text, '') FROM session;

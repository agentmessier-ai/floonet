-- Standard search: let SQLite tokenize. See README.md, "The session index".
--
-- The unicode61 tokenizer splits on non-alphanumeric characters, which makes a
-- whole run of Chinese, Japanese or Thai one token — findable only as that
-- exact run. Our answer was a hand-written n-gram extractor with per-script
-- rules; the standard answer is the trigram tokenizer, which indexes every
-- three-character substring and needs no language knowledge at all.
--
-- Cost: a larger index and substring semantics (a query matches anywhere the
-- three characters appear). Queries shorter than three characters have no
-- trigram and are refused, not silently broadened.
DROP TABLE session_fts;
CREATE VIRTUAL TABLE session_fts USING fts5(
  session_id UNINDEXED, title, premise, topics, tokenize='trigram'
);
INSERT INTO session_fts(session_id, title, premise, topics)
SELECT id, COALESCE(title, ''), COALESCE(premise, ''), COALESCE(topics, '')
  FROM session;

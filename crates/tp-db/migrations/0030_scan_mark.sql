-- What stood just before `byte_offset`, hashed. A transcript rewritten in place
-- and grown looks like an append by its size alone, and resuming in it kept the
-- old turns and lost the new ones. NULL is a position from before this column
-- and is taken as it is.
ALTER TABLE scan_state ADD COLUMN mark TEXT;

-- pi's tool output was stored as something the user said. Its transcripts are
-- read again once.
DELETE FROM scan_state WHERE session_id LIKE '%/pi/%';

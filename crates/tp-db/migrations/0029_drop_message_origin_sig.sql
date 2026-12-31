-- 0028 added a column for fld's signature over messages accepted through
-- MCP-over-HTTP, for a verifier that was then never built. Nothing reads or
-- writes it, so it goes rather than staying behind as a column nobody owns.
ALTER TABLE message DROP COLUMN origin_sig;

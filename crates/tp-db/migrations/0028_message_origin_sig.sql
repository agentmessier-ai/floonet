-- fld's signature over a message it accepted through the MCP-over-HTTP
-- endpoint: hex ed25519 over the canonical origin payload (see
-- tp_app::origin). NULL for every other message.
--
-- The sender column says who a message claims to be from, and anything that
-- can write this file can write it. The signature is made with a key only
-- fld can read (the macOS Keychain), so a verifier that pins fld's public key
-- can tell a message that really came from a phone's bearer token from a row
-- an agent inserted.
ALTER TABLE message ADD COLUMN origin_sig TEXT;

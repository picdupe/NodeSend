-- Remove the legacy disk relay cache schema; transfer chunks now flow through
-- the bounded in-memory receive queue into the destination staging area.
DROP TABLE IF EXISTS task_relay;
DROP TABLE IF EXISTS transfer_cache_digest;
DROP TABLE IF EXISTS transfer_chunk_hash;
DROP INDEX IF EXISTS transfer_active_receive;
ALTER TABLE task_entries DROP COLUMN cache_name;

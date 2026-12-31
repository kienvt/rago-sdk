-- Which run produced each message (#132), and lookups by session (#147)
ALTER TABLE messages ADD COLUMN IF NOT EXISTS run_id TEXT;
CREATE INDEX IF NOT EXISTS idx_pg_messages_run ON messages (tenant_id, run_id);
CREATE INDEX IF NOT EXISTS idx_pg_checkpoints_session ON run_checkpoints (tenant_id, session_id);

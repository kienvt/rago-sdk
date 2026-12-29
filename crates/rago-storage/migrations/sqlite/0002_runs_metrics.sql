-- Add observability and billing metrics columns to `runs` table (Issue #1 #5)
ALTER TABLE runs ADD COLUMN model_id TEXT NOT NULL DEFAULT '';
ALTER TABLE runs ADD COLUMN prompt_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN completion_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN total_tokens INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN cost_usd REAL NOT NULL DEFAULT 0.0;
ALTER TABLE runs ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN tools_used_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE runs ADD COLUMN finish_reason TEXT;
ALTER TABLE runs ADD COLUMN error_message TEXT;

CREATE INDEX IF NOT EXISTS idx_runs_tenant_created ON runs(tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_runs_tenant_session ON runs(tenant_id, session_id, created_at DESC);

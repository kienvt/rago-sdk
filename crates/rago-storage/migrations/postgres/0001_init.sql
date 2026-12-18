-- Rago SDK Storage Schema (PostgreSQL — Multi-Tenant AI Platform)
-- 4 table groups: sessions/messages, runs/run_checkpoints, memories, audit_logs

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    subject_id TEXT,
    data_classification SMALLINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_pg_sessions_tenant_subject ON sessions (tenant_id, subject_id);

CREATE TABLE IF NOT EXISTS messages (
    id BIGSERIAL PRIMARY KEY,
    session_id TEXT NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    subject_id TEXT,
    role TEXT NOT NULL,
    content_json JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_pg_messages_session ON messages (session_id, id);
CREATE INDEX IF NOT EXISTS idx_pg_messages_subject ON messages (tenant_id, subject_id);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    subject_id TEXT,
    agent_id TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_pg_runs_tenant_session ON runs (tenant_id, session_id);

CREATE TABLE IF NOT EXISTS run_checkpoints (
    checkpoint_id TEXT PRIMARY KEY NOT NULL,
    run_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    subject_id TEXT,
    agent_id TEXT NOT NULL,
    state_json JSONB NOT NULL,
    taint SMALLINT NOT NULL DEFAULT 0,
    data_classification SMALLINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_pg_checkpoints_run ON run_checkpoints (run_id);
CREATE INDEX IF NOT EXISTS idx_pg_checkpoints_subject ON run_checkpoints (tenant_id, subject_id);

CREATE TABLE IF NOT EXISTS memories (
    memory_id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    subject_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value_json JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_pg_memories_subject ON memories (tenant_id, subject_id);

CREATE TABLE IF NOT EXISTS audit_logs (
    seq_no BIGSERIAL PRIMARY KEY,
    event_id TEXT NOT NULL UNIQUE,
    timestamp TIMESTAMPTZ NOT NULL,
    tenant_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    outcome TEXT NOT NULL,
    details_json JSONB NOT NULL,
    prev_hash TEXT,
    entry_hash TEXT
);

CREATE INDEX IF NOT EXISTS idx_pg_audit_tenant_run ON audit_logs (tenant_id, run_id);
CREATE INDEX IF NOT EXISTS idx_pg_audit_tenant_seq ON audit_logs (tenant_id, seq_no);

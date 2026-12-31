-- Encrypted per-session PII vaults (#75)
CREATE TABLE IF NOT EXISTS session_vaults (
    tenant_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    subject_key TEXT NOT NULL DEFAULT '',
    encrypted_blob BYTEA NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, session_id, subject_key)
);

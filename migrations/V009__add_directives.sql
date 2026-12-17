-- V009: Add quota/coordination directives table
--
-- Supports stand-down/wind-down/wait/switch-pool/stand-up directives pushed by
-- a coordinator or external quota monitor (matching ai_memory/quota/status.json).

CREATE TABLE directives (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    target TEXT NOT NULL DEFAULT '*',
    pool TEXT NOT NULL DEFAULT '*',
    action TEXT NOT NULL,
    reason TEXT,
    until TEXT,
    switch_to TEXT,
    active INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX idx_directives_active ON directives(active, id);
CREATE INDEX idx_directives_target_pool ON directives(target, pool) WHERE active = 1;

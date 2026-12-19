-- V022: Canonical machine registry, project registry, and tree metadata on worktrees.

CREATE TABLE machines (
    name TEXT PRIMARY KEY,
    aliases TEXT NOT NULL DEFAULT '[]',
    retired INTEGER NOT NULL DEFAULT 0,
    note TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE projects (
    key TEXT PRIMARY KEY,
    coordinator TEXT,
    note TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

ALTER TABLE worktrees ADD COLUMN branch TEXT;
ALTER TABLE worktrees ADD COLUMN builds_in TEXT;
ALTER TABLE worktrees ADD COLUMN can_push INTEGER;
ALTER TABLE worktrees ADD COLUMN note TEXT;
ALTER TABLE worktrees ADD COLUMN retired INTEGER NOT NULL DEFAULT 0;

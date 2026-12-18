-- V010: Worktree designations, atomic hot-hot AI handoffs, and persisted worker lifecycle events

CREATE TABLE worktrees (
    id TEXT PRIMARY KEY,
    machine TEXT NOT NULL,
    path TEXT NOT NULL,
    project TEXT,
    active_worker_id TEXT REFERENCES workers(id) ON DELETE SET NULL,
    pending_worker_id TEXT REFERENCES workers(id) ON DELETE SET NULL,
    lease_state TEXT NOT NULL DEFAULT 'idle',
    lease_epoch INTEGER NOT NULL DEFAULT 1,
    handoff_reason TEXT,
    handoff_requested_at INTEGER,
    handoff_timeout_s INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE(machine, path)
);

CREATE INDEX idx_worktrees_active_worker ON worktrees(active_worker_id);
CREATE INDEX idx_worktrees_pending_worker ON worktrees(pending_worker_id);

ALTER TABLE workers ADD COLUMN worktree_id TEXT REFERENCES worktrees(id) ON DELETE SET NULL;
ALTER TABLE workers ADD COLUMN pool TEXT;
ALTER TABLE workers ADD COLUMN model_kind TEXT;

CREATE INDEX idx_workers_worktree ON workers(worktree_id);

ALTER TABLE tasks ADD COLUMN worktree_id TEXT REFERENCES worktrees(id) ON DELETE SET NULL;
CREATE INDEX idx_tasks_worktree ON tasks(worktree_id) WHERE worktree_id IS NOT NULL;

CREATE TABLE worktree_handoffs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    worktree_id TEXT NOT NULL REFERENCES worktrees(id) ON DELETE CASCADE,
    lease_epoch INTEGER NOT NULL,
    from_worker_id TEXT,
    to_worker_id TEXT NOT NULL,
    task_ids TEXT NOT NULL DEFAULT '[]',
    status TEXT NOT NULL,
    unclean INTEGER NOT NULL DEFAULT 0,
    note TEXT,
    head_commit TEXT,
    dirty_files TEXT,
    next_step TEXT,
    reason TEXT,
    requested_at INTEGER NOT NULL,
    ready_at INTEGER,
    assumed_at INTEGER
);

CREATE INDEX idx_worktree_handoffs_to_worker ON worktree_handoffs(to_worker_id, status);
CREATE INDEX idx_worktree_handoffs_worktree ON worktree_handoffs(worktree_id, status);

CREATE TABLE worker_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    worker_id TEXT NOT NULL,
    peer_worker_id TEXT,
    worktree_id TEXT,
    event_type TEXT NOT NULL,
    details TEXT,
    timestamp INTEGER NOT NULL
);

CREATE INDEX idx_worker_events_worker ON worker_events(worker_id, id);

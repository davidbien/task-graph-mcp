-- V012: A seat's note to its own next context ( self-handoff ). One pending note per seat; a newer one replaces it.
-- worker_id is not a foreign key: a seat's worker row may be evicted between the clear and the reconnect.

CREATE TABLE self_handoffs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    worker_id TEXT NOT NULL,
    note TEXT NOT NULL,
    session_id TEXT,
    cwd TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    created_at INTEGER NOT NULL,
    taken_at INTEGER
);

CREATE INDEX idx_self_handoffs_worker ON self_handoffs(worker_id, status);

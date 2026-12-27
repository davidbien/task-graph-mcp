-- V031: What each task took of its pool's week, and how long ( David, 2026-12-26 ). One row for each time a task was
-- `working`. Kept apart from `workers`, whose row goes when the seat does, and its model and effort with it.
CREATE TABLE task_runs (
    -- The task_sequence row of the `working` stretch.
    id INTEGER PRIMARY KEY,
    task_id TEXT NOT NULL,
    title TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    pool TEXT,
    model TEXT,
    effort TEXT,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    -- What was left of the pool's week, in percent.
    begin_pct REAL,
    end_pct REAL,
    -- The other sessions seen at work on the pool meanwhile: a JSON array of names.
    shared_with TEXT NOT NULL DEFAULT '[]',
    -- 1 once it has ended and its cost has been looked up.
    settled INTEGER NOT NULL DEFAULT 0,
    -- Why it is in no average; NULL when it is in them.
    left_out TEXT
);
CREATE INDEX idx_task_runs_started ON task_runs(started_at);
CREATE INDEX idx_task_runs_settled ON task_runs(settled);

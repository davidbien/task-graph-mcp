-- V032: What each Claude session spent, five minutes by five, so that a task's cost is known with others on the same pool
-- ( David, 2026-12-28 ). The quota poller sends it from every machine. Kept 30 days.
CREATE TABLE token_use (
    session TEXT NOT NULL,
    -- 1: by Fable, which has a weekly limit of its own; 0: by any other model.
    fable INTEGER NOT NULL,
    -- The start of the five minutes, ms.
    at INTEGER NOT NULL,
    -- The session's title: its seat.
    name TEXT NOT NULL,
    -- Millions of tokens, weighed as their prices are.
    mtok REAL NOT NULL,
    PRIMARY KEY (session, fable, at)
) WITHOUT ROWID;
CREATE INDEX idx_token_use_name ON token_use (name, at);

-- What the run's seat spent, and by it the percent of Claude's week and of Fable's own weekly limit: estimates.
ALTER TABLE task_runs ADD COLUMN mtok REAL;
ALTER TABLE task_runs ADD COLUMN week_pct REAL;
ALTER TABLE task_runs ADD COLUMN fable_pct REAL;

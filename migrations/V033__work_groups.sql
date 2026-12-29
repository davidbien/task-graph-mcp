-- V033: Groups of seats which work on something together and talk to each other directly ( David, 2026-12-29 ): two or more
-- on a reading, a design, a repair with someone to ask. A coordinator makes the group and says who does what; every
-- message is kept.
CREATE TABLE work_groups (
    id TEXT PRIMARY KEY,
    -- In the coordinator's words: "collaborative reading", "doer and adviser", ...
    kind TEXT,
    -- What all of them are told.
    brief TEXT NOT NULL,
    created_by TEXT NOT NULL,
    -- The coordinator hears after every so many messages; NULL: never.
    report_every INTEGER,
    -- The last message it heard of so.
    reported INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    ended_at INTEGER,
    end_reason TEXT
);
CREATE TABLE work_group_members (
    group_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    -- What this one does, and what it may do.
    part TEXT,
    joined_at INTEGER NOT NULL,
    left_at INTEGER,
    -- new: not connected yet; here; gone.
    state TEXT NOT NULL DEFAULT 'new',
    -- When it was last seen at work, the last time the coordinator was told that it does not answer.
    told_at INTEGER,
    PRIMARY KEY (group_id, worker_id)
);
CREATE INDEX idx_work_group_members_worker ON work_group_members (worker_id);
CREATE TABLE work_group_tasks (
    group_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    PRIMARY KEY (group_id, task_id)
);
CREATE INDEX idx_work_group_tasks_task ON work_group_tasks (task_id);
CREATE TABLE work_group_messages (
    group_id TEXT NOT NULL,
    -- 1, 2, 3 ... in each group.
    n INTEGER NOT NULL,
    from_id TEXT NOT NULL,
    -- JSON array of those it went to.
    to_json TEXT NOT NULL,
    text TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (group_id, n)
);

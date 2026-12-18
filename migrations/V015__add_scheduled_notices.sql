-- V015: Scheduled notices ( N1, David 2026-12-18 ). A notice with a time: the server keeps it and posts it at
-- `due_at` as an ordinary notice ( POST /api/notices ), so a session waiting on task-graph is woken at that hour
-- ( e.g. a coordinator told at 03:00 to start the night's sanitizer run ). `repeat = 'daily'` posts it again each
-- day at the same local time. A one-shot notice ends `sent`; either kind can be cancelled. Rows are kept.

CREATE TABLE scheduled_notices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    to_json TEXT NOT NULL,
    except_json TEXT NOT NULL DEFAULT '[]',
    from_id TEXT NOT NULL,
    text TEXT NOT NULL,
    hold INTEGER NOT NULL DEFAULT 0,
    due_at INTEGER NOT NULL,
    repeat TEXT,
    created_at INTEGER NOT NULL,
    sent_at INTEGER,
    last_sent_at INTEGER,
    sent_count INTEGER NOT NULL DEFAULT 0,
    last_sent_to TEXT,
    cancelled_at INTEGER
);

CREATE INDEX idx_scheduled_notices_due ON scheduled_notices(sent_at, cancelled_at, due_at);

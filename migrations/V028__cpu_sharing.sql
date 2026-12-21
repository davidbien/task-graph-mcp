-- V028: CPUs reserved but measured idle are shared, and a background job may use whatever is idle ( David, 2026-12-21 ).

-- The table is made anew only because its CHECK on `kind` gains `background`.
CREATE TABLE cpu_reservations_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    machine TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    task_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('any', 'p', 'timing', 'background')),
    -- any, background: CPUs. p, timing: whole cores.
    min_count INTEGER NOT NULL,
    max_count INTEGER NOT NULL,
    note TEXT,
    status TEXT NOT NULL CHECK (status IN ('waiting', 'held', 'ended')),
    -- Empty for a background job: it holds nothing.
    cpus TEXT NOT NULL DEFAULT '[]',
    end_reason TEXT,
    created_at INTEGER NOT NULL,
    granted_at INTEGER,
    ended_at INTEGER,
    -- The last word from the tg-cpus that holds or waits; too long silent, it is taken for dead.
    seen_at INTEGER NOT NULL,
    -- Since when the command has used under a tenth of what it holds, and when its seat was asked about it.
    idle_since INTEGER,
    asked_at INTEGER,
    job INTEGER NOT NULL DEFAULT 0,
    -- 1: granted CPUs that another held but left idle.
    shared INTEGER NOT NULL DEFAULT 0,
    -- What the command used of late, in CPUs: [[time, CPUs], ...]
    recent_use TEXT NOT NULL DEFAULT '[]'
);
INSERT INTO cpu_reservations_new
    (id, machine, worker_id, task_id, kind, min_count, max_count, note, status, cpus, end_reason, created_at,
     granted_at, ended_at, seen_at, idle_since, asked_at, job)
SELECT id, machine, worker_id, task_id, kind, min_count, max_count, note, status, cpus, end_reason, created_at,
       granted_at, ended_at, seen_at, idle_since, asked_at, job
FROM cpu_reservations;
DROP TABLE cpu_reservations;
ALTER TABLE cpu_reservations_new RENAME TO cpu_reservations;
CREATE INDEX idx_cpu_reservations_open ON cpu_reservations(machine, status, id);

-- How busy the whole machine was of late, in percent: [[time, percent], ...]
ALTER TABLE machine_stats ADD COLUMN recent_cpu TEXT NOT NULL DEFAULT '[]';

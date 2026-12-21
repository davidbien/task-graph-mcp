-- V025: CPU reservations ( task-CPU-RESERVE, David 2026-12-21 ). A seat reserves processors on a machine right
-- before a heavy step and gives them back right after.

CREATE TABLE cpu_layouts (
    machine TEXT PRIMARY KEY,
    -- The performance cores, each a list of its CPU ( thread ) numbers: [[0,1],[2,3]]
    p_cores TEXT NOT NULL DEFAULT '[]',
    -- The efficiency CPUs: [16,17]
    e_cpus TEXT NOT NULL DEFAULT '[]',
    -- 1: a process can be pinned to CPUs there. 0 ( a Mac ): the count alone means something.
    can_pin INTEGER NOT NULL DEFAULT 1,
    updated_at INTEGER NOT NULL
);

CREATE TABLE cpu_reservations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    machine TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    task_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('any', 'p', 'timing')),
    -- any: CPUs. p, timing: whole cores.
    min_count INTEGER NOT NULL,
    max_count INTEGER NOT NULL,
    note TEXT,
    status TEXT NOT NULL CHECK (status IN ('waiting', 'held', 'ended')),
    cpus TEXT NOT NULL DEFAULT '[]',
    end_reason TEXT,
    created_at INTEGER NOT NULL,
    granted_at INTEGER,
    ended_at INTEGER,
    -- The last word from the tg-cpus that holds or waits; too long silent, it is taken for dead.
    seen_at INTEGER NOT NULL,
    -- Since when the command has used under a tenth of what it holds, and when its seat was asked about it.
    idle_since INTEGER,
    asked_at INTEGER
);

CREATE INDEX idx_cpu_reservations_open ON cpu_reservations(machine, status, id);

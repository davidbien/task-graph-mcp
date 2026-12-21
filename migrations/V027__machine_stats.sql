-- V027: what each machine last said of itself - load, memory, free disk space ( David, 2026-12-21 ) - for the
-- dashboard's Machines page. Only the latest is kept.
CREATE TABLE machine_stats (
    machine TEXT PRIMARY KEY,
    -- A JSON object, as `tg-cpus` gathers it ( machine_stats() there ).
    stats TEXT NOT NULL,
    at INTEGER NOT NULL
);

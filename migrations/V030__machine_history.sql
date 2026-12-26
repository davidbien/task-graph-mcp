-- V030: Each machine's temperature, minute by minute, for the Machines page ( David, 2026-12-26 ). Kept 30 days.
CREATE TABLE machine_history (
    machine TEXT NOT NULL,
    -- The minute's start, ms.
    at INTEGER NOT NULL,
    -- The highest in the minute, degrees C.
    temp_c REAL,
    -- The last in the minute.
    cpu_percent REAL,
    -- How long the processor was slowed for heat.
    slowed_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (machine, at)
) WITHOUT ROWID;

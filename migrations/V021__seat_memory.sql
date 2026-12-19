-- V021: A seat the server dropped for want of a heartbeat is remembered: its tags, workflow, overlays, pool, model and
-- effort. A wait still running under its name registers it again from here ( David, 2026-12-19 ): a seat that was the
-- coordinator stays the coordinator. A disconnect forgets it.
CREATE TABLE seat_memory (
    id TEXT PRIMARY KEY,
    tags TEXT,
    max_claims INTEGER NOT NULL DEFAULT 1,
    workflow TEXT,
    overlays TEXT,
    pool TEXT,
    model_kind TEXT,
    effort TEXT,
    remote_url TEXT,
    last_heartbeat INTEGER NOT NULL,
    dropped_at INTEGER NOT NULL
);

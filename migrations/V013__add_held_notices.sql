-- V013: Notices held until the seat is idle ( H1, David 2026-12-18 ). POST /api/notices with hold=true stores a notice
-- here for each addressee that holds a task ( working or assigned ); it is delivered once, as a normal `notice`
-- worker event, when that seat next holds none: on the update that ends its last task, or on its connect.
-- worker_id is not a foreign key: the seat's row may be evicted and re-registered while its notice waits.

CREATE TABLE held_notices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    worker_id TEXT NOT NULL,
    from_id TEXT NOT NULL,
    text TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    delivered_at INTEGER
);

CREATE INDEX idx_held_notices_pending ON held_notices(worker_id, delivered_at);

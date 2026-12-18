-- V016: Pinned grade fields ( F1, David 2026-12-18 ). A field David sets on the findings dashboard is pinned on its
-- own ( class, set, effort, sanitizer ): a session's `grade` or `create(grade=...)` leaves pinned fields alone until
-- David releases the pin from the dashboard.

CREATE TABLE task_grade_pins (
    task_id TEXT NOT NULL,
    field TEXT NOT NULL CHECK (field IN ('class', 'set', 'effort', 'sanitizer')),
    pinned_by TEXT NOT NULL,
    pinned_at INTEGER NOT NULL,
    PRIMARY KEY (task_id, field)
);

CREATE INDEX idx_task_grade_pins_task ON task_grade_pins(task_id);

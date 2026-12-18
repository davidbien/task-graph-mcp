-- V014: Findings and their grades ( G1, David 2026-12-18 ). A task with a grade is a finding in the project's issue
-- database: a reader files it graded, the coordinator regrades it. Each grade or regrade is a new row, so the grading
-- history stays whole; a task's grade is its newest row. Nothing here is ever deleted, and a graded task cannot be
-- deleted ( closed findings stay, to gauge and reopen regressions ).
--   project:   the seat-name suffix ( task, invalid, pente; a sub-project ends the name: pente-ui )
--   class:     release | soon | nit | later
--   grade_set: opus/neon ( medium-end ) | fable/carbon ( high-end )
--   effort:    low | medium | high | xhigh | max - the level that set runs it at
--   sanitizer: the sanitizer run needed after it lands ( e.g. none, asan, ubsan, asan+ubsan ), free text
--   waits_on:  what it waits on besides its blocking tasks ( e.g. David ), free text

CREATE TABLE task_grades (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    project TEXT,
    class TEXT,
    grade_set TEXT,
    effort TEXT,
    estimate_ms INTEGER,
    sanitizer TEXT,
    waits_on TEXT,
    graded_by TEXT NOT NULL,
    reason TEXT,
    graded_at INTEGER NOT NULL
);

CREATE INDEX idx_task_grades_task ON task_grades(task_id, id);
CREATE INDEX idx_task_grades_project ON task_grades(project, class);

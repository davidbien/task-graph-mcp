-- V017: Project parts join with an underscore, never a dash ( F2, David 2026-12-18 ). Rewrite existing dashed
-- project names in task_grades ( current and history rows ) so sub-projects match `<project>_*` cleanly.

UPDATE task_grades
SET project = REPLACE(project, '-', '_')
WHERE project LIKE '%-%';

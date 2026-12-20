-- V024: Which release a finding is for ( David, 2026-12-19 ): v1, v1.0.x, v1.x, ... Free text, kept per grade row
-- like the other grade fields; NULL for none.
ALTER TABLE task_grades ADD COLUMN version TEXT;

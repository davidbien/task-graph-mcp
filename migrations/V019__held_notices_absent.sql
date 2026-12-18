-- V019: A notice to a named seat with no workers row ( mid-clear, restarting, evicted as stale ) is held, not
-- dropped, and goes out when the seat next registers, whatever it holds ( task-NOTICE-DROP-1 ).
ALTER TABLE held_notices ADD COLUMN absent INTEGER NOT NULL DEFAULT 0;

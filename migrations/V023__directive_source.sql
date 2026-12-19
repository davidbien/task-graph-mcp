-- V023: Where a directive came from ( David, 2026-12-19 ). 'poller': the quota poller's sync ( POST
-- /api/directives/sync ); it reaches coordinators only, never a worker. 'coordinator': set by a coordinator
-- ( set_directive, POST /api/directives ), to pass a directive on to its seats or to override; it reaches its target.
-- The poller's sync replaces only its own rows, a coordinator's set only its own. Rows before this came from the poller.
ALTER TABLE directives ADD COLUMN source TEXT NOT NULL DEFAULT 'coordinator';
UPDATE directives SET source = 'poller';

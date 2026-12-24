-- V029: How full each seat's context is, as the quota poller reads it from the session's own files ( David,
-- 2026-12-23 ): tokens in it, its limit, when that was read ( ms ), and whether its coordinator has been told that it
-- is nearly full ( once, until it has gone well down again ).
ALTER TABLE workers ADD COLUMN context_used INTEGER;
ALTER TABLE workers ADD COLUMN context_limit INTEGER;
ALTER TABLE workers ADD COLUMN context_at INTEGER;
ALTER TABLE workers ADD COLUMN context_warned INTEGER NOT NULL DEFAULT 0;

-- V026: a CPU reservation may belong to a job that is no seat ( a nightly service, a script David runs ): it has a
-- name of its own and lives as long as its command ( David, 2026-12-21 ).
ALTER TABLE cpu_reservations ADD COLUMN job INTEGER NOT NULL DEFAULT 0;

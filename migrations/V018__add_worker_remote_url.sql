-- V018: A seat's Remote Control link ( David, 2026-12-18 ). A seat started with remote control on ( agy
-- --remote-control, claude --remote-control ) passes its link at connect; the dashboard shows the seat's name as
-- that link, the one way David can reach a Gemini seat run under agy in tmux.
ALTER TABLE workers ADD COLUMN remote_url TEXT;

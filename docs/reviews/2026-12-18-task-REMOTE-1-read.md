# task-REMOTE-1: note ( orc-linux-task, 2026-12-18 )

Commit 2895bb0, written by orc-linux-task ( David: the seat reports its link at connect, a trial; build it yourself ).
worker.md step 3: ai_memory c2d379f.

- `connect(remote_url=...)` ( tools/agents.rs ): stored in `workers.remote_url` ( V018 ); a reconnect without it
  keeps it, `""` clears it. Only `https://`, no whitespace, control characters, quotes or angle brackets, at most
  2048 characters ( `valid_remote_url` ); connect answers with the stored link.
- Dashboard: the seat's name is the link ( `seat_name_html`: new tab, `stopPropagation` so it does not toggle the
  /workers row ), on the team view ( `DashboardWorker.remote_url` ) and /workers ( `worker_remote_urls` ). The
  link is checked again when drawn, and escaped.
- The open question is the trial's: whether a Gemini seat under agy can see the link it printed. linux-invalid is
  told ( notice ) to have neon1/neon2-linux-invalid try it at their next start. Fallback if they cannot: a reader
  of the tmux panes ( both links were readable there with `tmux capture-pane` on 2026-12-18 ).

Tests: `connect_remote_url_is_stored_kept_and_cleared` ( new ), the active-workers dashboard test extended.
Gate: cargo fmt, clippy ( no new warning ), cargo test 665 passed. Deployed 2026-12-18; V018 applied to the live
database.

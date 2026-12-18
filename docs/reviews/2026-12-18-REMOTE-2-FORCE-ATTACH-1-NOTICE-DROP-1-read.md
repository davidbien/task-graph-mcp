# task-REMOTE-2, task-FORCE-ATTACH-1, task-NOTICE-DROP-1: notes ( orc-linux-task, 2026-12-18 )

All written by orc-linux-task, deployed the same hour.

- **REMOTE-2 ( 17c19f7 )**: `remote_links.rs` reads every tmux session on the server's machine ( named for its
  seat ) and takes the newest `https://antigravity.google.com/r/...` or `https://claude.ai/code/session_...` in its
  pane ( `capture-pane -p -J -S -5000 -t =<session>:` ), cached 30 s, off the async runtime ( `spawn_blocking` ). The
  team view and /workers prefer the pane's link to a stored one; a tmux session with a link and no workers row gets
  a row "in tmux, not connected". `my_task` takes `remote_url`. Live: opus1-linux-invalid linked on both pages.
  Tests: `finds_the_newest_link_of_either_kind`, `tmux_links_reach_registered_and_unregistered_seats`.
- **FORCE-ATTACH-1 ( 2d45760 )**: `update_task_unified` took a claim when the new status was timed and the caller
  was not the owner; with no status given the new status is the old one, so a forced note on a working task moved
  the owner. A claim now needs an explicit status. Test `forced_attachment_leaves_the_owner` fails before.
- **NOTICE-DROP-1 ( 2309fda )**: a named seat with no workers row is held in `held_notices` with `absent = 1`
  ( V019 ); the sender gets `held_for: ["<seat> ( not connected )"]`. `ensure_worker_registered_with_profile`
  ( wait, my_task ) and `connect` ( `release_held_notices`, which now sends absent ones whatever the seat holds )
  deliver it once. Test `notice_to_unregistered_seat_is_held_until_it_registers` fails before. A typo'd name is
  held for good; it shows in the sender's answer.

Gate for each: cargo fmt, clippy ( no new warning ), cargo test 669 passed at the last.

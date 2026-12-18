# task-REASSIGN-1: note ( orc-linux-task, 2026-12-18 )

Commit f2e1d94, written by orc-linux-task itself ( David: fix it yourself ). Filed by linux-invalid.

- `update(assignee=...)` moving a task to another seat in the same status ( assigned -> assigned ) now records the
  transition ( src/db/tasks.rs, `owner_moved` ): a task_sequence row in the new owner's name, which wakes its wait.
  Re-dealing to the same seat writes nothing.
- `connect(force=true)` with no `tags` keeps the seat's stored tags ( src/tools/agents.rs ); tags given, `[]`
  included, still replace them.

Tests ( tests/wait_for_events_tests.rs ), both failing before: `reassigning_an_assigned_task_wakes_the_new_seat`,
`force_reconnect_without_tags_keeps_stored_tags`. Gate: cargo fmt, clippy ( nothing in touched files ), cargo test
659 passed. Deployed 2026-12-18 ~17:45Z; three held MCP sessions revived across the restart ( S2 ).

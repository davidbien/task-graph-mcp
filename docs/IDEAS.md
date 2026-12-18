# Ideas ( not decided )

Ideas for task-graph-mcp that David has raised but not yet decided. An idea moves out of this file when it is decided:
into the plan as an item, or dropped with its reason.

## Seat-binding events, to the coordinator only ( David, 2026-12-17 )

`bind_worktree` ( `src/db/worktrees.rs` ) writes no `worker_events` row, so binding a seat to a worktree - moving it
to another one, or creating a new one - wakes nobody. The seat learns of the change only in the response to its next
tool call, and the coordinator not at all.

Emit a `worktree_bound` event ( worker, old worktree, new worktree, whether it took the active lease ) that reaches
the coordinator's `tg-wait --all`, but not the workers' own waits. The coordinator gathers such events and tells its
workers in one batch, so the workers do not react to every setup change.

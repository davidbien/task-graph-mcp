# task-GATES-1: note ( orc-linux-task, 2026-12-18 )

Commit 7ac18d2, written by orc-linux-task ( David: build the overlay approach with fixes 1 and 2 ). README:
ai_memory 7f2f03a, "In test".

- `testing` is a base state ( src/config/workflows.rs, kept in step in config/types.rs ): working -> testing ->
  completed / pending / working / cancelled; untimed, so the claim is freed; recorded in the moving seat's name
  ( db/tasks.rs ); a default wait wakes on it ( tools/events.rs ). The tools' status enum lists it.
- A gate definition takes `to: [statuses]` ( config/types.rs `applies_to`, filtered in tools/tasks.rs ): the testing
  gates guard only the move to completed.
- A `gate/*` gate passes only when its newest attachment begins `pass` or `n/a` ( gates.rs ).
- invalid's overlay: gate/unit, gate/ctest, gate/asan, gate/ubsan on testing -> completed.
- Dashboard: "In test" in every status list and the status bar. Without it the task form would have saved a
  finding in test as pending.

Tests, all new: `invalid_overlay_testing_completes_only_when_test_gates_pass` ( the whole path, a failed asan run
sent back and passed later ), `testing_is_a_base_state`, `default_wait_wakes_when_a_seat_puts_a_task_in_testing`.
Gate: cargo fmt, clippy ( one complex-type warning in dashboard/server.rs, there before ), cargo test 662 passed.
Deployed 2026-12-18; the live `update` schema lists `testing`, `list_workflows` shows invalid's new description.

Left for later ( task-GATES-2 ): one call to record a scheduled run on every finding in test it covers; a gates
column on /findings.

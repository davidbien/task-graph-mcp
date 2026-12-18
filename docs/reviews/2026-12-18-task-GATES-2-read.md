# task-GATES-2: note ( orc-linux-task, 2026-12-18 )

Commit 9c77941, written by orc-linux-task ( David: fix it yourself, now ). README: ai_memory d08a846, "In test".

- `gate_run(worker_id, project, gate, commit, result, note, repo | tasks)` ( tools/gates.rs ): takes the project's
  findings in `testing` ( sub-projects too ); with `repo`, a finding is covered when all its `commit` attachments'
  hashes are ancestors of the run's commit ( `git -C repo -c core.fsmonitor=false merge-base --is-ancestor` ); with
  `tasks` alone, the named ones are covered. Each covered one gets `gate/<gate>` through `update`, so events and
  history are the ordinary ones. A pass then completes each whose testing gates all pass ( no `force` ); a fail
  moves nothing and answers `send_back`. Not covered, no commit, git errors and skipped names are listed apart.
- The project's overlay is applied on top of the caller's workflow ( gates.rs `with_project_overlay`, overlay named
  for the project's root ): a seat without overlays=["invalid"] cannot complete a finding past invalid's gates.
- `findings` rows in `testing` carry `gates: [{gate, state}]` ( passed / n/a / failed / open, newest attachment
  decides, gates.rs `gate_states` ), from the live workflows ( gates.rs `set_live_workflows`, set at start and on
  reload ) with the project's overlay; the markdown chart adds an `In test:` line; /findings a Gates column.
- The run's commit must be 7-40 hex digits; result pass or fail; repo must be a directory.

Tests, new: `gate_run_records_covered_findings_and_completes_when_all_gates_pass` ( a repo with a side branch:
covered / not covered / other project; ctest pass leaves asan and ubsan open; asan fail lists send_back; the
findings gates; asan and ubsan pass complete it; named tasks without repo; a finding not in testing skipped ),
`gate_run_refuses_a_bad_commit_or_no_scope`.
Gate: cargo fmt, clippy ( no new warning ), cargo test 664 passed. Deployed 2026-12-18; live probe
`gate_run(project="task", ...)` answers with nothing recorded ( no finding of task in testing ); /findings serves
the Gates column.

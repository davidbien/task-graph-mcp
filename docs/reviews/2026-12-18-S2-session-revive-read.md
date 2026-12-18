# S2-session-revive: read ( orc-linux-task, 2026-12-18 )

Commit 391f447 by neon2-linux-task. **Pass.** Dealt 10:01:43Z, working 10:02:02Z, reported ~10:05Z.

`RevivingSessionManager` ( src/main.rs ) wraps `LocalSessionManager` on `/mcp` and `/mcp/worker`. `has_session` for an
id the inner manager does not hold: a malformed id ( not a 36-char UUID ) stays `false` ( 404 ); a well-formed one is
revived under `revive_lock`, re-checked inside the lock, then `create_local_session` under the same id, the route's
server served on it, a synthetic `initialize` ( server's protocol version, clientInfo `revived` ) and
`notifications/initialized` completed before the handle is inserted; one info line per revival. The served task closes
the session when it ends. Bearer auth still runs first ( 401 ). Test replaces the 404 expectation: POST tools/list
twice on a never-seen id, GET SSE on another, malformed id 404, no token 401, both routes. `futures-core` is a direct
dependency now, already in the lock. Worker's gate: fmt, clippy, cargo test 657 passed.

Deployed 10:06:35Z ( `systemctl --user restart task-graph-mcp` ). Live: clients holding four old session ids were
revived within 3 s ( two on `/mcp`, two on `/mcp/worker` ); a POST with neon2-linux-invalid's dead id
`0c03596c-...` that answered 404 before now answers 200.

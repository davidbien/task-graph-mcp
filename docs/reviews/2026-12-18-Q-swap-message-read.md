# Q-swap-message: read ( orc-linux-task, 2026-12-18 )

task-graph-mcp e33fbc7, ai_memory 34ac275, by neon2-linux-task. **Pass.** `SwapWorktreeResult::message()`: "switching <wt> ( a -> b ) requested" for state requested, "switched" for completed ( the only two states a swap returns, db/worktrees.rs ); in the swap_worktree reply and POST /api/worktrees/swap. quota-poller titles split switched / requested. Server deployed; the poller runs from its own clone, which had already pulled 34ac275.

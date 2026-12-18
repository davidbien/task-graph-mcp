//! MCP tools for worktree designations and zero-negotiation hot-hot AI swaps.

use super::{get_bool, get_i64, get_string, get_string_array, make_tool};
use crate::db::Database;
use crate::db::worktrees::{BindWorktreeInput, HandoffReadyInput, SwapWorktreeInput};
use crate::error::ToolError;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};

/// Return coordinator MCP tools for worktree registration and hot-hot AI swaps.
pub fn get_tools() -> Vec<Tool> {
    vec![
        make_tool(
            "bind_worktree",
            "Bind a worker seat (e.g. Gemini or Claude) to a physical repo clone/worktree on a host. Multiple seats can share one worktree; at most one holds the active lease at a time.",
            json!({
                "worker_id": { "type": "string", "description": "Seat/worker ID (e.g. neon2-linux-invalid or worker2-linux-invalid)." },
                "worktree": { "type": "string", "description": "Worktree spec ('machine:/abs/path') or explicit worktree ID." },
                "machine": { "type": "string", "description": "Optional machine name (e.g. vengeance, davids-mac-studio, desktop-lurp9ls)." },
                "path": { "type": "string", "description": "Optional filesystem path on that machine." },
                "project": { "type": "string", "description": "Optional project key grouping worktrees." },
                "pool": { "type": "string", "description": "Quota pool for this seat (e.g. claude, antigravity_gemini, antigravity_claude_gpt)." },
                "model_kind": { "type": "string", "description": "Optional model label (e.g. opus, carbon, neon)." },
                "effort": { "type": "string", "description": "Optional effort level the seat runs at (e.g. low, medium, high, xhigh, max)." },
                "make_active": { "type": "boolean", "description": "Activate immediately if worktree is idle (default: true when idle, false when occupied)." }
            }),
            vec!["worker_id"],
        ),
        make_tool(
            "list_worktrees",
            "List registered worktrees, their active/pending AI seats, lease epochs, and bound standby seats.",
            json!({
                "machine": { "type": "string", "description": "Optional filter by machine name." },
                "project": { "type": "string", "description": "Optional filter by project key." }
            }),
            vec![],
        ),
        make_tool(
            "swap_worktree",
            "Hammer a zero-negotiation hot-hot AI swap on a shared worktree (e.g. Gemini -> Claude or back). With force=false (default), marks handoff_pending so the outgoing AI finishes its step and calls report(handoff_ready=true); with force=true, flips lease_epoch and ownership immediately (for quota-exhausted or dead seats).",
            json!({
                "worktree": { "type": "string", "description": "Worktree ID (optional if from_worker is provided)." },
                "from_worker": { "type": "string", "description": "Current active worker ID (optional if worktree is provided)." },
                "to_worker": { "type": "string", "description": "Incoming standby worker ID (optional if to_pool is provided)." },
                "to_pool": { "type": "string", "description": "Target quota pool (auto-selects standby seat on that worktree matching pool)." },
                "reason": { "type": "string", "description": "Swap reason (e.g. 'antigravity_gemini WIND_DOWN')." },
                "force": { "type": "boolean", "description": "Flip lease immediately without waiting for outgoing AI ack (marks unclean=true if occupied; default false)." },
                "timeout_s": { "type": "integer", "description": "Optional seconds before handoff_pending auto-escalates to a forced flip." }
            }),
            vec![],
        ),
        make_tool(
            "handoff_ready",
            "Declare 'I am ready for handoff' from the outgoing active seat, atomically transferring the worktree lease, in-progress tasks, file marks, and handoff note to the incoming seat.",
            json!({
                "worker_id": { "type": "string", "description": "Outgoing active worker ID yielding the worktree." },
                "note": { "type": "string", "description": "Handoff summary (dirty files, last gate result, what is next)." },
                "head_commit": { "type": "string", "description": "Optional current git HEAD commit hash." },
                "dirty_files": { "type": "array", "items": { "type": "string" }, "description": "Optional list of modified/untracked files in the worktree." },
                "next_step": { "type": "string", "description": "Optional concise next action for the incoming AI." }
            }),
            vec!["worker_id"],
        ),
        make_tool(
            "assume_handoff",
            "Atomically mark any pending ready/forced worktree handoff for this seat as assumed and return its handoff package (for full-profile /mcp seats; slim /mcp/worker seats get this automatically from my_task).",
            json!({
                "worker_id": { "type": "string", "description": "Incoming active worker ID assuming the handoff." }
            }),
            vec!["worker_id"],
        ),
    ]
}

/// Handle `bind_worktree`.
pub fn bind_worktree(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let input = BindWorktreeInput {
        worker_id,
        worktree: get_string(&args, "worktree"),
        machine: get_string(&args, "machine"),
        path: get_string(&args, "path"),
        project: get_string(&args, "project"),
        pool: get_string(&args, "pool"),
        model_kind: get_string(&args, "model_kind"),
        effort: get_string(&args, "effort"),
        make_active: get_bool(&args, "make_active"),
    };
    let wt = db.bind_worktree(&input)?;
    Ok(json!({ "ok": true, "worktree": wt }))
}

/// Handle `list_worktrees`.
pub fn list_worktrees(db: &Database, args: Value) -> Result<Value> {
    let machine = get_string(&args, "machine");
    let project = get_string(&args, "project");
    let list = db.list_worktrees(machine.as_deref(), project.as_deref())?;
    Ok(json!({ "worktrees": list }))
}

/// Handle `swap_worktree`.
pub fn swap_worktree(db: &Database, args: Value) -> Result<Value> {
    let input = SwapWorktreeInput {
        worktree: get_string(&args, "worktree"),
        from_worker: get_string(&args, "from_worker"),
        to_worker: get_string(&args, "to_worker"),
        to_pool: get_string(&args, "to_pool"),
        reason: get_string(&args, "reason"),
        force: get_bool(&args, "force").unwrap_or(false),
        timeout_s: get_i64(&args, "timeout_s"),
    };
    let res = db.swap_worktree(&input)?;
    let message = res.message();
    Ok(json!({
        "ok": true,
        "state": res.state,
        "message": message,
        "worktree": res.worktree,
        "handoff": res.handoff
    }))
}

/// Handle `handoff_ready`.
pub fn handoff_ready(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let input = HandoffReadyInput {
        worker_id,
        note: get_string(&args, "note").or_else(|| get_string(&args, "summary")),
        head_commit: get_string(&args, "head_commit").or_else(|| get_string(&args, "commit")),
        dirty_files: get_string_array(&args, "dirty_files"),
        next_step: get_string(&args, "next_step"),
    };
    let handoff = db.complete_worktree_handoff(&input)?;
    Ok(json!({ "ok": true, "handoff": handoff }))
}

/// Handle `assume_handoff` (for full-profile `/mcp` seats).
pub fn assume_handoff(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let _ = db.ensure_worker_registered(&worker_id, None);
    let handoff = db.assume_pending_handoff(&worker_id)?;
    let position = db.get_worker_lease_position(&worker_id)?;
    let lease_info = match position {
        crate::db::worktrees::WorkerLeasePosition::Unbound => json!({ "status": "unbound" }),
        crate::db::worktrees::WorkerLeasePosition::Active {
            worktree_id,
            lease_epoch,
            ..
        } => json!({ "status": "active", "worktree": worktree_id, "lease_epoch": lease_epoch }),
        crate::db::worktrees::WorkerLeasePosition::Standby {
            worktree_id,
            active_worker_id,
            lease_epoch,
        } => json!({
            "status": "standby",
            "worktree": worktree_id,
            "active_holder": active_worker_id,
            "lease_epoch": lease_epoch
        }),
    };
    Ok(json!({
        "ok": true,
        "lease": lease_info,
        "handoff": handoff
    }))
}

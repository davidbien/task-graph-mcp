//! MCP tools for worktree designations and zero-negotiation hot-hot AI swaps.

use super::{get_bool, get_i64, get_string, get_string_array, make_tool};
use crate::db::Database;
use crate::db::worktrees::{
    BindWorktreeInput, HandoffReadyInput, ListWorktreesFilter, RegisterMachineInput,
    RegisterProjectInput, RegisterTreeInput, SwapWorktreeInput,
};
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
                "worker_id": { "type": "string", "description": "Seat/worker ID (e.g. neon2-alpha or worker2-alpha)." },
                "worktree": { "type": "string", "description": "Worktree spec ('machine:/abs/path') or explicit worktree ID." },
                "machine": { "type": "string", "description": "Optional machine name (e.g. buildbox, macbox, winbox)." },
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
            "List registered worktrees, their active/pending AI seats, lease epochs, tree metadata, and bound standby seats. Retired trees are omitted unless include_retired=true.",
            json!({
                "machine": { "type": "string", "description": "Optional filter by machine name or alias." },
                "project": { "type": "string", "description": "Optional filter by project key." },
                "free": { "type": "boolean", "description": "When true, return only registered, non-retired trees with no active or pending seat." },
                "include_retired": { "type": "boolean", "description": "Include retired trees (default false; ignored when free=true)." }
            }),
            vec![],
        ),
        make_tool(
            "register_machine",
            "Register or update a canonical machine name (lowercase) and its optional aliases, note, and retired flag. Once any machine is registered, machine names in bind_worktree, register_tree, and list_worktrees are validated against this registry.",
            json!({
                "name": { "type": "string", "description": "Canonical lowercase machine name." },
                "aliases": { "type": "array", "items": { "type": "string" }, "description": "Optional alternative spellings that resolve to this canonical name." },
                "note": { "type": "string", "description": "Optional note about the machine (empty string clears)." },
                "retired": { "type": "boolean", "description": "Optional retired flag (default false)." }
            }),
            vec!["name"],
        ),
        make_tool(
            "list_machines",
            "List registered canonical machines and their aliases (retired machines omitted unless include_retired=true).",
            json!({
                "include_retired": { "type": "boolean", "description": "Include retired machines (default false)." }
            }),
            vec![],
        ),
        make_tool(
            "register_project",
            "Register or update a project key, its coordinator seat, and note. Once any project is registered, tree projects in register_tree, bind_worktree, and list_worktrees are validated against this registry.",
            json!({
                "key": { "type": "string", "description": "Canonical project key (e.g. task, invalid, pente)." },
                "coordinator": { "type": "string", "description": "Optional coordinator seat name (empty string clears)." },
                "note": { "type": "string", "description": "Optional note about the project (empty string clears)." }
            }),
            vec!["key"],
        ),
        make_tool(
            "list_projects",
            "List registered projects and their coordinators.",
            json!({}),
            vec![],
        ),
        make_tool(
            "register_tree",
            "Register a physical repo tree without binding a seat, or update its facts if (machine, path) already exists.",
            json!({
                "machine": { "type": "string", "description": "Machine name or alias." },
                "path": { "type": "string", "description": "Filesystem path to the repo clone on that machine." },
                "project": { "type": "string", "description": "Project key this tree belongs to." },
                "branch": { "type": "string", "description": "Optional default branch name (e.g. main, master, deploy)." },
                "builds_in": { "type": "string", "description": "Optional build directory or directories." },
                "can_push": { "type": "boolean", "description": "Optional flag indicating whether seats on this tree can git push." },
                "note": { "type": "string", "description": "Optional note about the tree." }
            }),
            vec!["machine", "path", "project"],
        ),
        make_tool(
            "retire_tree",
            "Take a registered tree out of service. Refused while any seat holds its lease; retired trees are omitted from list_worktrees unless include_retired=true.",
            json!({
                "worktree": { "type": "string", "description": "Worktree ID or 'machine:/path' spec to retire." }
            }),
            vec!["worktree"],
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
    let free = get_bool(&args, "free").unwrap_or(false);
    let include_retired = get_bool(&args, "include_retired").unwrap_or(false);
    let list = db.list_worktrees_filtered(&ListWorktreesFilter {
        machine: machine.as_deref(),
        project: project.as_deref(),
        free,
        include_retired,
    })?;
    Ok(json!({ "worktrees": list }))
}

/// Handle `register_machine`.
pub fn register_machine(db: &Database, args: Value) -> Result<Value> {
    let name = get_string(&args, "name").ok_or_else(|| ToolError::missing_field("name"))?;
    let input = RegisterMachineInput {
        name,
        aliases: get_string_array(&args, "aliases"),
        note: get_string(&args, "note"),
        retired: get_bool(&args, "retired"),
    };
    let machine = db.register_machine(&input)?;
    Ok(json!({ "ok": true, "machine": machine }))
}

/// Handle `list_machines`.
pub fn list_machines(db: &Database, args: Value) -> Result<Value> {
    let include_retired = get_bool(&args, "include_retired").unwrap_or(false);
    let list = db.list_machines(include_retired)?;
    Ok(json!({ "machines": list }))
}

/// Handle `register_project`.
pub fn register_project(db: &Database, args: Value) -> Result<Value> {
    let key = get_string(&args, "key").ok_or_else(|| ToolError::missing_field("key"))?;
    let input = RegisterProjectInput {
        key,
        coordinator: get_string(&args, "coordinator"),
        note: get_string(&args, "note"),
    };
    let project = db.register_project(&input)?;
    Ok(json!({ "ok": true, "project": project }))
}

/// Handle `list_projects`.
pub fn list_projects(db: &Database, _args: Value) -> Result<Value> {
    let list = db.list_projects()?;
    Ok(json!({ "projects": list }))
}

/// Handle `register_tree`.
pub fn register_tree(db: &Database, args: Value) -> Result<Value> {
    let machine =
        get_string(&args, "machine").ok_or_else(|| ToolError::missing_field("machine"))?;
    let path = get_string(&args, "path").ok_or_else(|| ToolError::missing_field("path"))?;
    let project =
        get_string(&args, "project").ok_or_else(|| ToolError::missing_field("project"))?;
    let input = RegisterTreeInput {
        machine,
        path,
        project,
        branch: get_string(&args, "branch"),
        builds_in: get_string(&args, "builds_in"),
        can_push: get_bool(&args, "can_push"),
        note: get_string(&args, "note"),
    };
    let wt = db.register_tree(&input)?;
    Ok(json!({ "ok": true, "worktree": wt }))
}

/// Handle `retire_tree`.
pub fn retire_tree(db: &Database, args: Value) -> Result<Value> {
    let worktree =
        get_string(&args, "worktree").ok_or_else(|| ToolError::missing_field("worktree"))?;
    let wt = db.retire_tree(&worktree)?;
    Ok(json!({ "ok": true, "worktree": wt }))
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

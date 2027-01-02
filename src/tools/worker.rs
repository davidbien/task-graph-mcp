//! Slim 4-tool worker profile (`my_task`, `report`, `files`, `ask`).
//!
//! Designed to cut per-turn MCP tool-schema overhead from ~45 tools (~36 KB)
//! down to 4 compact tools (<4 KB) for worker agents, while supporting shared-worktree
//! lease fencing, atomic hot-hot AI handoffs, and directive piggybacking.

use super::{
    ToolHandler, claiming, files, get_bool, get_string, get_string_array, get_string_or_array,
    make_tool, tasks, tracking,
};
use crate::db::Database;
use crate::db::tasks::ListTasksQuery;
use crate::db::worktrees::{
    BindWorktreeInput, HandoffReadyInput, WorkerLeasePosition, WorktreeHandoff,
};
use crate::error::ToolError;
use crate::format::OutputFormat;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Map, Value, json};

/// Concise server instructions sent in `InitializeResult` when `--profile worker` is active.
pub const WORKER_INSTRUCTIONS: &str = "\
Worker mode. Tools: my_task (bind worktree, get/claim assignment, or assume handoff), \
report (update status/thought/commit or declare handoff_ready=true), \
files (mark/unmark/list files), ask (attach question for coordinator).";

/// Tool names exposed in the slim worker profile.
pub const WORKER_TOOL_NAMES: &[&str] = &["my_task", "report", "files", "ask"];

/// Return `true` if `name` is one of the slim worker profile tools.
pub fn is_worker_tool(name: &str) -> bool {
    WORKER_TOOL_NAMES.contains(&name)
}

/// Return the 4 slim MCP tool definitions.
pub fn get_tools() -> Vec<Tool> {
    vec![
        make_tool(
            "my_task",
            "Register/heartbeat (optionally binding a shared worktree & pool) and return your active task or incoming handoff.",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "task_id": { "type": "string", "description": "Optional task ID to fetch/claim." },
                "claim_ready": { "type": "boolean", "description": "Claim next ready task if none assigned." },
                "worktree": { "type": "string", "description": "Optional 'machine:/abs/path' worktree to bind." },
                "pool": { "type": "string", "description": "Optional quota pool (e.g. claude, antigravity_gemini)." },
                "model": { "type": "string", "description": "Optional model you run (e.g. opus, neon, carbon); shown on the dashboard." },
                "effort": { "type": "string", "description": "Optional effort level you run at (e.g. low, medium, high, xhigh, max); shown on the dashboard." },
                "remote_url": { "type": "string", "description": "Optional: your Remote Control link ( https://antigravity.google.com/r/... or https://claude.ai/code/session_... ); the dashboard links your seat's name to it. An empty string clears it." }
            }),
            vec!["worker_id"],
        ),
        make_tool(
            "report",
            "Update task status/phase/thought/commit, or set handoff_ready=true to yield your worktree atomically.",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "task_id": { "type": "string", "description": "Task ID (optional when handoff_ready=true)." },
                "status": { "type": "string", "description": "New status (e.g. working, completed, failed)." },
                "phase": { "type": "string", "description": "Optional new phase." },
                "thought": { "type": "string", "description": "Progress note (refreshes heartbeat)." },
                "summary": { "type": "string", "description": "Reason, progress note, or handoff summary." },
                "commit": { "type": "string", "description": "Optional git commit hash." },
                "handoff_ready": { "type": "boolean", "description": "Set true when ready to hand off worktree." },
                "dirty_files": { "type": "array", "items": { "type": "string" }, "description": "Optional dirty files for handoff." },
                "next_step": { "type": "string", "description": "Optional next step for incoming AI." }
            }),
            vec!["worker_id"],
        ),
        make_tool(
            "files",
            "Mark, unmark, or list advisory/exclusive file locks.",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "action": { "type": "string", "enum": ["mark", "unmark", "list"], "description": "Operation to perform." },
                "paths": { "type": "array", "items": { "type": "string" }, "description": "File paths (omit on unmark to release all)." },
                "task_id": { "type": "string", "description": "Optional associated task ID." },
                "reason": { "type": "string", "description": "Optional reason for marking/unmarking." }
            }),
            vec!["worker_id", "action"],
        ),
        make_tool(
            "ask",
            "Attach a question for the coordinator and move the task to `consult` (if defined in workflow). With needs_supervisor=true it is for the supervisor ( the person over the coordinators ): to their phone with your session's link, or passed on by your coordinator. Only for what the supervisor alone must do or decide.",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "task_id": { "type": "string", "description": "Task ID the question is about." },
                "question": { "type": "string", "description": "Question for the coordinator." },
                "needs_supervisor": { "type": "boolean", "description": "true: only the supervisor, the person over the coordinators, can give this ( a sign-in, a permission, a locked screen, a decision that is theirs ). `on_supervisors_phone` in the answer says whether their phone has it; false: your coordinator passes it on. Its first line says what to do. Never for status or progress." },
                "status": { "type": "string", "description": "Leave this out. Optional status to move the task to (default: consult, where the workflow has it); the coordinator is woken whatever it is." }
            }),
            vec!["worker_id", "task_id", "question"],
        ),
    ]
}

/// Collect compact piggyback directives and any pending hot-swap notice for `worker_id`.
pub(crate) fn collect_piggyback_for_worker(
    db: &Database,
    worker_id: &str,
) -> (Vec<Value>, Option<Value>) {
    let pool = db.get_worker_pool(worker_id).ok().flatten();
    // The quota poller's directives reach coordinators only; a worker gets what its coordinator sets ( V023 ).
    let is_coordinator = db
        .with_conn(|conn| Ok(crate::db::directives::seat_is_coordinator(conn, worker_id)))
        .unwrap_or(false);
    let directives = db
        .list_directives(Some(worker_id), pool.as_deref(), false)
        .unwrap_or_default()
        .into_iter()
        .filter(|d| crate::db::directives::directive_reaches(d, is_coordinator))
        .map(|d| {
            let mut m = Map::new();
            m.insert("action".into(), Value::String(d.action));
            m.insert("pool".into(), Value::String(d.pool));
            if let Some(r) = d.reason {
                m.insert("reason".into(), Value::String(r));
            }
            if let Some(u) = d.until {
                m.insert("until".into(), Value::String(u));
            }
            if let Some(to) = d.switch_to {
                m.insert("to".into(), Value::String(to));
            }
            Value::Object(m)
        })
        .collect::<Vec<_>>();

    let handoff_notice = match db.get_worker_lease_position(worker_id) {
        Ok(WorkerLeasePosition::Active {
            pending_handoff: Some(notice),
            ..
        }) => serde_json::to_value(notice).ok(),
        _ => None,
    };

    (directives, handoff_notice)
}

/// Inject active directives and pending handoff notice onto a JSON response object (0 extra tokens when empty).
pub(crate) fn attach_piggyback_to_json(db: &Database, worker_id: &str, out: &mut Value) {
    let (directives, handoff_notice) = collect_piggyback_for_worker(db, worker_id);
    if let Some(obj) = out.as_object_mut() {
        if !directives.is_empty() {
            obj.insert("directives".into(), Value::Array(directives));
        }
        if let Some(notice) = handoff_notice
            && !obj.contains_key("handoff_completed")
        {
            obj.insert("handoff_requested".into(), notice);
        }
    }
}

fn enrich_error_with_piggyback(
    db: &Database,
    worker_id: Option<&str>,
    err: anyhow::Error,
) -> anyhow::Error {
    let Some(wid) = worker_id else {
        return err;
    };
    let (directives, handoff_notice) = collect_piggyback_for_worker(db, wid);
    if directives.is_empty() && handoff_notice.is_none() {
        return err;
    }
    let mut tool_err = match err.downcast::<ToolError>() {
        Ok(te) => te,
        Err(other) => ToolError::internal(other),
    };
    tool_err = tool_err.with_directives(directives);
    if let Some(notice) = handoff_notice {
        tool_err = tool_err.with_handoff_requested(notice);
    }
    tool_err.into()
}

/// Dispatch one of the 4 slim worker tools, piggybacking active directives and
/// hot-swap notices onto both successful and error responses.
pub fn call_tool(handler: &ToolHandler, name: &str, args: Value) -> Result<Value> {
    let worker_id = get_string(&args, "worker_id");
    let raw_result = match name {
        "my_task" => my_task(handler, args),
        "report" => report(handler, args),
        "files" => worker_files(handler, args),
        "ask" => ask(handler, args),
        _ => return Err(ToolError::unknown_tool(name).into()),
    };

    match raw_result {
        Ok(mut out) => {
            if let Some(ref wid) = worker_id {
                attach_piggyback_to_json(&handler.db, wid, &mut out);
            }
            Ok(out)
        }
        Err(err) => Err(enrich_error_with_piggyback(
            &handler.db,
            worker_id.as_deref(),
            err,
        )),
    }
}

/// Atomically ensure `worker_id` is registered and its heartbeat is fresh.
fn ensure_worker(handler: &ToolHandler, worker_id: &str, pool: Option<&str>) -> Result<()> {
    handler
        .db
        .ensure_worker_registered(worker_id, pool)
        .map_err(|e| ToolError::invalid_value("worker_id", &e.to_string()))?;
    Ok(())
}

/// Format an assumed `WorktreeHandoff` into a compact takeover package for `my_task`.
fn format_assumed_handoff(h: &WorktreeHandoff) -> Value {
    let verify_msg = if h.unclean {
        "UNCLEAN FORCED SWAP: Outgoing AI did not acknowledge handoff. Check for stray build/test processes in this worktree, run `git status --short` and `git diff --stat`, and re-read modified files before editing."
    } else {
        "Worktree changed while you were parked. Run `git status --short`, `git log -n 3 --oneline`, and re-read modified files before editing."
    };
    let mut m = Map::new();
    m.insert("worktree_id".into(), json!(h.worktree_id));
    m.insert("lease_epoch".into(), json!(h.lease_epoch));
    m.insert("unclean".into(), json!(h.unclean));
    if let Some(ref fw) = h.from_worker_id {
        m.insert("from_worker".into(), json!(fw));
    }
    if !h.task_ids.is_empty() {
        m.insert("transferred_tasks".into(), json!(h.task_ids));
    }
    if let Some(ref note) = h.note {
        m.insert("note".into(), json!(note));
    }
    if let Some(ref commit) = h.head_commit {
        m.insert("head_commit".into(), json!(commit));
    }
    if let Some(ref files) = h.dirty_files {
        m.insert("dirty_files".into(), json!(files));
    }
    if let Some(ref next) = h.next_step {
        m.insert("next_step".into(), json!(next));
    }
    if let Some(ref reason) = h.reason {
        m.insert("reason".into(), json!(reason));
    }
    m.insert("must_verify_disk".into(), Value::String(verify_msg.into()));
    Value::Object(m)
}

fn my_task(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let requested_id = get_string(&args, "task_id");
    let claim_ready = get_bool(&args, "claim_ready").unwrap_or(false);
    let worktree_arg = get_string(&args, "worktree");
    let pool_arg = get_string(&args, "pool");
    let model_arg = get_string(&args, "model");
    let effort_arg = get_string(&args, "effort");

    if let Some(wt_spec) = worktree_arg {
        handler.db.bind_worktree(&BindWorktreeInput {
            worker_id: worker_id.clone(),
            worktree: Some(wt_spec),
            machine: None,
            path: None,
            project: None,
            pool: pool_arg,
            model_kind: model_arg.clone(),
            effort: effort_arg.clone(),
            make_active: None,
        })?;
    } else {
        handler
            .db
            .ensure_worker_registered_with_profile(
                &worker_id,
                pool_arg.as_deref(),
                model_arg.as_deref(),
                effort_arg.as_deref(),
            )
            .map_err(|e| ToolError::invalid_value("worker_id", &e.to_string()))?;
    }
    handler
        .db
        .set_worker_profile(&worker_id, model_arg.as_deref(), effort_arg.as_deref())?;
    if let Some(u) = get_string(&args, "remote_url") {
        let u = u.trim();
        if !u.is_empty() && !crate::tools::agents::valid_remote_url(u) {
            return Err(ToolError::invalid_value(
                "remote_url",
                "an https:// link with no spaces or quotes, at most 2048 characters",
            )
            .into());
        }
        handler.db.set_worker_remote_url(&worker_id, Some(u))?;
    }

    handler.db.take_free_worktree(&worker_id)?;
    // Check if this seat is currently parked on standby for a shared worktree
    if let WorkerLeasePosition::Standby {
        worktree_id,
        active_worker_id,
        lease_epoch,
    } = handler.db.get_worker_lease_position(&worker_id)?
    {
        if requested_id.is_some() || claim_ready {
            return Err(ToolError::worktree_not_active(
                &worktree_id,
                active_worker_id.as_deref(),
                lease_epoch,
            )
            .into());
        }
        return Ok(json!({
            "task": Value::Null,
            "worktree_status": "standby",
            "worktree": worktree_id,
            "active_holder": active_worker_id,
            "lease_epoch": lease_epoch,
            "message": "Seat is parked on standby for this worktree; do not edit files — arm waiter until swapped in."
        }));
    }

    // If this seat was just swapped in as active holder, atomically mark the handoff assumed
    let assumed_handoff = handler.db.assume_pending_handoff(&worker_id)?;

    let workflow = handler.get_workflow_for_worker(&worker_id);
    let mut chosen_id: Option<String> = None;

    if let Some(tid) = requested_id {
        if let Some(task) = handler.db.get_task(&tid)? {
            if let Some(ref owner) = task.worker_id
                && owner != &worker_id
            {
                return Err(ToolError::already_claimed(&tid, owner).into());
            }
            let needs_claim = task.worker_id.is_none()
                || (task.worker_id.as_deref() == Some(worker_id.as_str())
                    && task.status == "assigned");
            if needs_claim {
                claiming::claim(
                    &handler.db,
                    &handler.config,
                    &workflow,
                    json!({ "worker_id": worker_id, "task": tid }),
                )?;
            }
            chosen_id = Some(tid);
        } else {
            return Err(ToolError::task_not_found(&tid).into());
        }
    } else {
        // Query all tasks currently owned by `worker_id` (no 20-row cap before non-terminal filtering)
        let owned = handler.db.list_tasks(ListTasksQuery {
            status: None,
            phase: None,
            owner: Some(&worker_id),
            parent_id: None,
            limit: None,
            offset: 0,
            sort_by: Some("updated_at"),
            sort_order: Some("desc"),
        })?;

        // Prefer active (non-terminal, non-assigned) tasks owned by this worker, then assigned.
        let active = owned
            .iter()
            .find(|t| !handler.config.states.is_terminal_state(&t.status) && t.status != "assigned")
            .or_else(|| {
                owned
                    .iter()
                    .find(|t| !handler.config.states.is_terminal_state(&t.status))
            });

        if let Some(task) = active {
            if task.status == "assigned" {
                claiming::claim(
                    &handler.db,
                    &handler.config,
                    &workflow,
                    json!({ "worker_id": worker_id, "task": task.id }),
                )?;
            }
            chosen_id = Some(task.id.clone());
        } else if claim_ready {
            // Filter ready tasks qualified for `worker_id` (tags + worktree pinning) and retry across candidates on claim races
            let listed = tasks::list_tasks(
                &handler.db,
                &handler.config.states,
                &handler.config.deps,
                OutputFormat::Json,
                json!({ "ready": true, "agent": worker_id, "limit": 20, "format": "json" }),
            )?;
            let parsed: Value = serde_json::from_str(&listed.into_string()).unwrap_or(Value::Null);
            let candidates: Vec<String> = parsed
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| t.get("id").and_then(|v| v.as_str()).map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            let mut last_err: Option<anyhow::Error> = None;
            for tid in candidates {
                match claiming::claim(
                    &handler.db,
                    &handler.config,
                    &workflow,
                    json!({ "worker_id": worker_id, "task": tid }),
                ) {
                    Ok(_) => {
                        chosen_id = Some(tid);
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        // Continue trying next ready candidate on concurrent claim races
                        if e.to_string().contains("already claimed") {
                            last_err = Some(e);
                            continue;
                        }
                        return Err(e);
                    }
                }
            }
            if chosen_id.is_none()
                && let Some(e) = last_err
            {
                return Err(e);
            }
        }
    }

    let mut out = if let Some(tid) = chosen_id {
        let task = handler
            .db
            .get_task(&tid)?
            .ok_or_else(|| ToolError::task_not_found(&tid))?;

        let attachments: Vec<Value> = handler
            .db
            .get_attachments_full(&tid, true)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.file_path.is_none())
            .map(|a| {
                json!({
                    "type": a.attachment_type,
                    "name": a.name,
                    "content": a.content
                })
            })
            .collect();

        json!({
            "task": {
                "id": task.id,
                "title": task.title,
                "status": task.status,
                "phase": task.phase,
                "description": task.description,
                "attachments": attachments
            }
        })
    } else {
        json!({ "task": Value::Null, "message": "No task assigned." })
    };

    if let Some(ref h) = assumed_handoff
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("handoff".into(), format_assumed_handoff(h));
    }

    Ok(out)
}

fn verify_worker_can_mutate_task(
    handler: &ToolHandler,
    worker_id: &str,
    task_id: &str,
) -> Result<crate::types::Task> {
    let task = handler
        .db
        .get_task(task_id)?
        .ok_or_else(|| ToolError::task_not_found(task_id))?;
    if let Some(ref owner) = task.worker_id
        && owner != worker_id
    {
        return Err(ToolError::not_owner(task_id, worker_id).into());
    }
    Ok(task)
}

fn report(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let task_id = get_string(&args, "task_id");
    let status = get_string(&args, "status");
    let phase = get_string(&args, "phase");
    let thought = get_string(&args, "thought");
    let summary = get_string(&args, "summary");
    let commit = get_string(&args, "commit");
    let handoff_ready = get_bool(&args, "handoff_ready").unwrap_or(false);
    let dirty_files = get_string_array(&args, "dirty_files");
    let next_step = get_string(&args, "next_step");

    ensure_worker(handler, &worker_id, None)?;
    // Enforce worktree write fence before touching tasks or attachments
    let _ = handler.db.check_worker_write_fence(&worker_id)?;

    if task_id.is_none() && !handoff_ready {
        return Err(ToolError::missing_field("task_id").into());
    }

    let mut attached: Vec<&str> = Vec::new();
    let mut current_status = String::new();

    if let Some(ref tid) = task_id {
        // Validate task existence & ownership BEFORE writing any attachments or thoughts
        let existing_task = verify_worker_can_mutate_task(handler, &worker_id, tid)?;
        current_status = existing_task.status;

        if let Some(ref th) = thought {
            tracking::thinking(
                &handler.db,
                &handler.config.states,
                json!({ "agent": worker_id, "thought": th, "tasks": [tid] }),
            )?;
        }

        // Perform state/phase transition BEFORE adding commit attachment so failed gates/transitions
        // never leave orphan duplicate attachments behind (unless an exit gate explicitly requires 'commit').
        if status.is_some() || phase.is_some() {
            if let Some(ref c) = commit {
                // Validate state/transition legality before attaching commit
                let workflow = handler.get_workflow_for_worker(&worker_id);
                let wf_states: crate::config::StatesConfig = workflow.as_ref().into();
                if let Some(ref s) = status {
                    if !wf_states.is_valid_state(s) {
                        return Err(ToolError::invalid_value(
                            "status",
                            &format!("Invalid status '{}'", s),
                        )
                        .into());
                    }
                    if current_status != *s && !wf_states.is_valid_transition(&current_status, s) {
                        return Err(ToolError::invalid_value(
                            "status",
                            &format!("Invalid transition from '{}' to '{}'", current_status, s),
                        )
                        .into());
                    }
                }
                if handler
                    .db
                    .get_latest_attachment_content(tid, "commit")?
                    .as_deref()
                    != Some(c.as_str())
                {
                    handler.db.add_attachment(
                        tid,
                        "commit".to_string(),
                        "commit".to_string(),
                        c.clone(),
                        None,
                        None,
                    )?;
                }
                attached.push("commit");
            }

            let workflow = handler.get_workflow_for_worker(&worker_id);
            let mut update_args = Map::new();
            update_args.insert("worker_id".into(), Value::String(worker_id.clone()));
            update_args.insert("task".into(), Value::String(tid.clone()));
            if let Some(ref s) = status {
                update_args.insert("status".into(), Value::String(s.clone()));
            }
            if let Some(ref p) = phase {
                update_args.insert("phase".into(), Value::String(p.clone()));
            }
            if let Some(ref r) = summary {
                update_args.insert("reason".into(), Value::String(r.clone()));
            }
            tasks::update(
                tasks::UpdateOptions {
                    db: &handler.db,
                    config: &handler.config,
                    workflows: &workflow,
                },
                Value::Object(update_args),
            )?;
        } else {
            if let Some(ref c) = commit {
                if handler
                    .db
                    .get_latest_attachment_content(tid, "commit")?
                    .as_deref()
                    != Some(c.as_str())
                {
                    handler.db.add_attachment(
                        tid,
                        "commit".to_string(),
                        "commit".to_string(),
                        c.clone(),
                        None,
                        None,
                    )?;
                }
                attached.push("commit");
            }
            if let Some(ref sum) = summary {
                handler.db.add_attachment(
                    tid,
                    "note".to_string(),
                    if handoff_ready {
                        "handoff".to_string()
                    } else {
                        "progress".to_string()
                    },
                    sum.clone(),
                    None,
                    None,
                )?;
                attached.push("note");
            }
        }

        if let Some(updated) = handler.db.get_task(tid)? {
            current_status = updated.status;
        }
    }

    let mut out = json!({
        "ok": true,
        "attached": attached
    });
    if let Some(tid) = task_id {
        out["task_id"] = Value::String(tid);
        out["status"] = Value::String(current_status);
    }

    if handoff_ready {
        let handoff = handler.db.complete_worktree_handoff(&HandoffReadyInput {
            worker_id: worker_id.clone(),
            note: summary,
            head_commit: commit,
            dirty_files,
            next_step,
        })?;
        out["handoff_completed"] = json!({
            "handoff_id": handoff.id,
            "worktree_id": handoff.worktree_id,
            "to_worker": handoff.to_worker_id,
            "lease_epoch": handoff.lease_epoch,
            "transferred_tasks": handoff.task_ids,
            "instruction": "Worktree lease transferred. Do not edit files; arm your waiter now."
        });
    }

    Ok(out)
}

fn worker_files(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let action = get_string(&args, "action").ok_or_else(|| ToolError::missing_field("action"))?;
    let paths = get_string_or_array(&args, "paths");
    let task_id = get_string(&args, "task_id");
    let reason = get_string(&args, "reason");

    ensure_worker(handler, &worker_id, None)?;

    match action.as_str() {
        "mark" => {
            let _ = handler.db.check_worker_write_fence(&worker_id)?;
            let paths = paths.ok_or_else(|| ToolError::missing_field("paths"))?;
            let mut m = Map::new();
            m.insert("agent".into(), Value::String(worker_id));
            m.insert("file".into(), json!(paths));
            if let Some(t) = task_id {
                m.insert("task".into(), Value::String(t));
            }
            if let Some(r) = reason {
                m.insert("reason".into(), Value::String(r));
            }
            files::mark_file(&handler.db, Value::Object(m))
        }
        "unmark" => {
            let _ = handler.db.check_worker_write_fence(&worker_id)?;
            let mut m = Map::new();
            m.insert("agent".into(), Value::String(worker_id));
            m.insert(
                "file".into(),
                json!(paths.unwrap_or_else(|| vec!["*".into()])),
            );
            if let Some(t) = task_id {
                m.insert("task".into(), Value::String(t));
            }
            if let Some(r) = reason {
                m.insert("reason".into(), Value::String(r));
            }
            files::unmark_file(&handler.db, Value::Object(m))
        }
        "list" => {
            let mut m = Map::new();
            m.insert("format".into(), Value::String("json".into()));
            let has_paths = paths.is_some();
            let has_task = task_id.is_some();
            if let Some(p) = paths {
                m.insert("files".into(), json!(p));
            }
            if let Some(t) = task_id {
                m.insert("task".into(), Value::String(t));
            }
            if !has_paths && !has_task {
                m.insert("agent".into(), Value::String(worker_id));
            }
            let res = files::list_marks(&handler.db, OutputFormat::Json, Value::Object(m))?;
            Ok(serde_json::from_str(&res.into_string()).unwrap_or(Value::Null))
        }
        other => Err(ToolError::invalid_value("action", other).into()),
    }
}

pub fn ask(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let task_id =
        get_string(&args, "task_id").ok_or_else(|| ToolError::missing_field("task_id"))?;
    let question =
        get_string(&args, "question").ok_or_else(|| ToolError::missing_field("question"))?;
    // `needs_david`: its name for its first hours, which seats started then still use.
    let is_true = |k: &str| args.get(k).and_then(Value::as_bool) == Some(true);
    let old_name = is_true("needs_david");
    let needs_supervisor = is_true("needs_supervisor") || old_name;
    let target_status = get_string(&args, "status").unwrap_or_else(|| "consult".to_string());

    ensure_worker(handler, &worker_id, None)?;
    let _ = handler.db.check_worker_write_fence(&worker_id)?;
    let before = verify_worker_can_mutate_task(handler, &worker_id, &task_id)?;

    handler.db.add_attachment(
        &task_id,
        "question".to_string(),
        "question".to_string(),
        question.clone(),
        None,
        None,
    )?;

    // The phone first, so that the coordinator's event says whether the supervisor has it.
    let phone = needs_supervisor.then(|| tell_supervisor(handler, &worker_id, &question));
    let question = match phone {
        Some(true) => format!("[on the supervisor's phone, answered in the seat] {question}"),
        Some(false) => {
            format!(
                "[for the supervisor, whose phone was NOT reached: pass on what only they can give] {question}"
            )
        }
        None => question,
    };

    // The coordinator's wait must wake on every question. Only a real move to `consult` does that by itself: a
    // `status` the task already has changes nothing and leaves no event, and a wait does not watch `working` or
    // `testing` ( carbon1-linux-invalid, 2026-12-22: its questions were attached and nobody was told ).
    let mut note: Option<String> = None;
    let workflow = handler.get_workflow_for_worker(&worker_id);
    let workflow_states: crate::config::StatesConfig = workflow.as_ref().into();
    if handler.config.states.is_valid_state(&target_status)
        && workflow_states.is_valid_state(&target_status)
    {
        let updated = tasks::update(
            tasks::UpdateOptions {
                db: &handler.db,
                config: &handler.config,
                workflows: &workflow,
            },
            json!({
                "worker_id": worker_id,
                "task": task_id,
                "status": target_status,
                "reason": question
            }),
        );
        if updated.is_err() || target_status != "consult" || before.status == target_status {
            handler
                .db
                .record_question_event(&task_id, &worker_id, &question)?;
        }
        updated?;
    } else {
        handler
            .db
            .record_question_event(&task_id, &worker_id, &question)?;
        note = Some(format!(
            "Question attached; state '{}' is not defined in the active workflow.",
            target_status
        ));
    }

    let current_status = handler
        .db
        .get_task(&task_id)?
        .map(|t| t.status)
        .unwrap_or_default();

    let mut out = json!({
        "ok": true,
        "task_id": task_id,
        "status": current_status
    });
    if let Some(sent) = phone {
        out["on_supervisors_phone"] = json!(sent);
        if old_name {
            out["on_davids_phone"] = json!(sent);
        }
    }
    if let Some(n) = note {
        out["note"] = Value::String(n);
    }
    Ok(out)
}

/// Send a seat's question to the supervisor's phone, with the link to its session. False when it could not be sent.
fn tell_supervisor(handler: &ToolHandler, seat: &str, question: &str) -> bool {
    use crate::remote_links as rl;
    let by_coordinator = handler
        .db
        .with_conn(|c| Ok(crate::db::directives::seat_is_coordinator(c, seat)))
        .unwrap_or(false);
    let url = if by_coordinator {
        rl::ntfy_url()
    } else {
        rl::ntfy_url_for_others()
    };
    let Some(url) = url else {
        return false;
    };
    let link = rl::phone_links(&handler.db).remove(seat);
    let (title, body) = rl::needs_supervisor_notice(seat, question, link.as_deref());
    rl::send_ntfy(&url, &title, &body, link.as_deref())
}

//! Slim 4-tool worker profile (`my_task`, `report`, `files`, `ask`).
//!
//! Designed to cut per-turn MCP tool-schema overhead from ~43 tools (~35 KB)
//! down to 4 compact tools (~2 KB) for worker agents, while normalizing all
//! caller-identity parameters to `worker_id` and reusing existing tool/DB logic.

use super::{
    ToolHandler, claiming, files, get_bool, get_string, get_string_or_array, make_tool, tasks,
    tracking,
};
use crate::db::tasks::ListTasksQuery;
use crate::error::ToolError;
use crate::format::OutputFormat;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Map, Value, json};

/// Concise server instructions sent in `InitializeResult` when `--profile worker` is active.
pub const WORKER_INSTRUCTIONS: &str = "\
Worker mode. Tools: my_task (get/claim assignment), report (update status/thought/commit), \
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
            "Register/heartbeat and return your condensed assigned or claimed task.",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "task_id": { "type": "string", "description": "Optional specific task ID to fetch/claim." },
                "claim_ready": { "type": "boolean", "description": "If true and no task is assigned, claim the next ready task." }
            }),
            vec!["worker_id"],
        ),
        make_tool(
            "report",
            "Update task status/phase, send a heartbeat thought, and attach a commit hash or summary.",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "task_id": { "type": "string", "description": "Task ID to report on." },
                "status": { "type": "string", "description": "New task status (e.g. working, completed, failed)." },
                "phase": { "type": "string", "description": "Optional new phase." },
                "thought": { "type": "string", "description": "Brief progress note (refreshes heartbeat)." },
                "summary": { "type": "string", "description": "Transition reason or progress note attachment." },
                "commit": { "type": "string", "description": "Optional git commit hash to attach." }
            }),
            vec!["worker_id", "task_id"],
        ),
        make_tool(
            "files",
            "Mark, unmark, or list advisory file locks.",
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
            "Attach a question for the coordinator and move the task to `consult` (if defined in workflow).",
            json!({
                "worker_id": { "type": "string", "description": "Your unique worker ID." },
                "task_id": { "type": "string", "description": "Task ID the question is about." },
                "question": { "type": "string", "description": "Question for the coordinator." },
                "status": { "type": "string", "description": "Optional target status (default: consult)." }
            }),
            vec!["worker_id", "task_id", "question"],
        ),
    ]
}

/// Dispatch one of the 4 slim worker tools, piggybacking any active directives
/// matching the worker (omitted when none are active so normal calls cost 0 extra tokens).
pub fn call_tool(handler: &ToolHandler, name: &str, args: Value) -> Result<Value> {
    let worker_id = get_string(&args, "worker_id");
    let mut out = match name {
        "my_task" => my_task(handler, args)?,
        "report" => report(handler, args)?,
        "files" => worker_files(handler, args)?,
        "ask" => ask(handler, args)?,
        _ => return Err(ToolError::unknown_tool(name).into()),
    };

    if let Some(wid) = worker_id
        && let Ok(dirs) = handler.db.list_directives(Some(&wid), None, false)
        && !dirs.is_empty()
        && let Some(obj) = out.as_object_mut()
    {
        let compact: Vec<Value> = dirs
            .into_iter()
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
            .collect();
        obj.insert("directives".into(), Value::Array(compact));
    }

    Ok(out)
}

/// Ensure `worker_id` is registered and its heartbeat is fresh.
fn ensure_worker(handler: &ToolHandler, worker_id: &str) -> Result<()> {
    if handler.db.get_worker(worker_id)?.is_none() {
        handler.db.register_worker(
            Some(worker_id.to_string()),
            Vec::new(),
            false,
            &handler.config.ids,
            None,
            Vec::new(),
            None,
        )?;
    } else {
        let _ = handler.db.heartbeat(worker_id, &handler.config.states)?;
    }
    Ok(())
}

fn my_task(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let requested_id = get_string(&args, "task_id");
    let claim_ready = get_bool(&args, "claim_ready").unwrap_or(false);

    ensure_worker(handler, &worker_id)?;
    let workflow = handler.get_workflow_for_worker(&worker_id);

    let mut chosen_id: Option<String> = None;

    if let Some(tid) = requested_id {
        if let Some(task) = handler.db.get_task(&tid)? {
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
        let owned = handler.db.list_tasks(ListTasksQuery {
            status: None,
            phase: None,
            owner: Some(&worker_id),
            parent_id: None,
            limit: Some(20),
            offset: 0,
            sort_by: Some("updated_at"),
            sort_order: Some("desc"),
        })?;

        // Prefer active (non-terminal) tasks owned by this worker.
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
            let listed = tasks::list_tasks(
                &handler.db,
                &handler.config.states,
                &handler.config.deps,
                OutputFormat::Json,
                json!({ "ready": true, "limit": 1, "format": "json" }),
            )?;
            let parsed: Value = serde_json::from_str(&listed.into_string()).unwrap_or(Value::Null);
            let next_id = parsed
                .get("tasks")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|t| t.get("id"))
                .and_then(|v| v.as_str())
                .map(String::from);
            if let Some(tid) = next_id {
                claiming::claim(
                    &handler.db,
                    &handler.config,
                    &workflow,
                    json!({ "worker_id": worker_id, "task": tid }),
                )?;
                chosen_id = Some(tid);
            }
        }
    }

    let Some(tid) = chosen_id else {
        return Ok(json!({ "task": Value::Null, "message": "No task assigned." }));
    };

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

    Ok(json!({
        "task": {
            "id": task.id,
            "title": task.title,
            "status": task.status,
            "phase": task.phase,
            "description": task.description,
            "attachments": attachments
        }
    }))
}

fn report(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let task_id =
        get_string(&args, "task_id").ok_or_else(|| ToolError::missing_field("task_id"))?;
    let status = get_string(&args, "status");
    let phase = get_string(&args, "phase");
    let thought = get_string(&args, "thought");
    let summary = get_string(&args, "summary");
    let commit = get_string(&args, "commit");

    ensure_worker(handler, &worker_id)?;

    let mut attached: Vec<&str> = Vec::new();

    if let Some(ref c) = commit {
        handler.db.add_attachment(
            &task_id,
            "commit".to_string(),
            "commit".to_string(),
            c.clone(),
            None,
            None,
        )?;
        attached.push("commit");
    }

    if let Some(ref th) = thought {
        tracking::thinking(
            &handler.db,
            &handler.config.states,
            json!({ "agent": worker_id, "thought": th, "tasks": [task_id] }),
        )?;
    }

    if status.is_some() || phase.is_some() {
        let workflow = handler.get_workflow_for_worker(&worker_id);
        let mut update_args = Map::new();
        update_args.insert("worker_id".into(), Value::String(worker_id.clone()));
        update_args.insert("task".into(), Value::String(task_id.clone()));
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
    } else if let Some(ref sum) = summary {
        handler.db.add_attachment(
            &task_id,
            "note".to_string(),
            "progress".to_string(),
            sum.clone(),
            None,
            None,
        )?;
        attached.push("note");
    }

    let current_status = handler
        .db
        .get_task(&task_id)?
        .map(|t| t.status)
        .unwrap_or_default();

    Ok(json!({
        "ok": true,
        "task_id": task_id,
        "status": current_status,
        "attached": attached
    }))
}

fn worker_files(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let action = get_string(&args, "action").ok_or_else(|| ToolError::missing_field("action"))?;
    let paths = get_string_or_array(&args, "paths");
    let task_id = get_string(&args, "task_id");
    let reason = get_string(&args, "reason");

    ensure_worker(handler, &worker_id)?;

    match action.as_str() {
        "mark" => {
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
            if let Some(p) = paths {
                m.insert("files".into(), json!(p));
            }
            if let Some(t) = task_id {
                m.insert("task".into(), Value::String(t));
            }
            let res = files::list_marks(&handler.db, OutputFormat::Json, Value::Object(m))?;
            Ok(serde_json::from_str(&res.into_string()).unwrap_or(Value::Null))
        }
        other => Err(ToolError::invalid_value("action", other).into()),
    }
}

fn ask(handler: &ToolHandler, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let task_id =
        get_string(&args, "task_id").ok_or_else(|| ToolError::missing_field("task_id"))?;
    let question =
        get_string(&args, "question").ok_or_else(|| ToolError::missing_field("question"))?;
    let target_status = get_string(&args, "status").unwrap_or_else(|| "consult".to_string());

    ensure_worker(handler, &worker_id)?;

    handler.db.add_attachment(
        &task_id,
        "question".to_string(),
        "question".to_string(),
        question.clone(),
        None,
        None,
    )?;

    let mut note: Option<String> = None;
    let workflow = handler.get_workflow_for_worker(&worker_id);
    let workflow_states: crate::config::StatesConfig = workflow.as_ref().into();
    if handler.config.states.is_valid_state(&target_status)
        && workflow_states.is_valid_state(&target_status)
    {
        tasks::update(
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
        )?;
    } else {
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
    if let Some(n) = note {
        out["note"] = Value::String(n);
    }
    Ok(out)
}

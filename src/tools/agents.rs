//! Worker connection and management tools.

use super::{get_bool, get_i32, get_string, get_string_array, make_tool_with_prompts};
use crate::config::workflows::WorkflowsConfig;
use crate::config::{AppConfig, Prompts, ServerPaths, StatesConfig};
use crate::db::Database;
use crate::error::ToolError;
use crate::format::{OutputFormat, ToolResult, format_workers_markdown};
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};

/// Options for connecting a worker to the task graph.
pub struct ConnectOptions<'a> {
    pub db: &'a Database,
    pub server_paths: &'a ServerPaths,
    pub config: &'a AppConfig,
    /// Per-connect workflow (may differ from config.workflows for named workflows).
    pub workflows: &'a WorkflowsConfig,
}

pub fn get_tools(prompts: &Prompts) -> Vec<Tool> {
    vec![
        make_tool_with_prompts(
            "connect",
            "Connect as a worker. Call this FIRST before using other tools. Returns worker_id (save it for all subsequent calls). Tags enable task affinity matching.",
            json!({
                "worker_id": {
                    "type": "string",
                    "description": "Only use if assigned a unique name (e.g., 'worker-17', 'coordinator'). Avoid generic names like 'claude'. Leave empty for an auto-generated petname."
                },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Worker capability tags for task affinity matching. Tasks use needed_tags/wanted_tags to prefer or require workers with matching tags."
                },
                "force": {
                    "type": "boolean",
                    "description": "Force reconnection if worker ID already exists (default: false). Updates heartbeat/tags/workflow/overlays in place while preserving worktree binding, active lease, and claimed tasks (for reconnects or same-name Gemini replacement). Use disconnect to release claims."
                },
                "db_path": {
                    "type": "string",
                    "description": "Override database file path (same as TASK_GRAPH_DB_PATH env var). Note: Can only be set before server starts."
                },
                "media_dir": {
                    "type": "string",
                    "description": "Override media directory path (same as TASK_GRAPH_MEDIA_DIR env var). Note: Can only be set before server starts."
                },
                "log_dir": {
                    "type": "string",
                    "description": "Override log directory path (same as TASK_GRAPH_LOG_DIR env var). Note: Can only be set before server starts."
                },
                "config_path": {
                    "type": "string",
                    "description": "Override config file path (same as TASK_GRAPH_CONFIG_PATH env var). Note: Can only be set before server starts."
                },
                "workflow": {
                    "type": "string",
                    "description": "Named workflow to use (e.g., 'swarm' for workflow-swarm.yaml). If not specified, uses default workflows.yaml."
                },
                "overlays": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Overlay names to apply on top of the workflow, in order (e.g., ['git', 'user-request']). Use list_workflows to see available overlays."
                },
                "max_claims": {
                    "type": "integer",
                    "description": "Maximum concurrent task claims (default: 1). Use 0 for unlimited."
                },
                "model": {
                    "type": "string",
                    "description": "Model this seat runs (e.g. opus, neon, carbon). Shown on the dashboard, apart from tags."
                },
                "effort": {
                    "type": "string",
                    "description": "Effort level this seat runs at (e.g. low, medium, high, xhigh, max). Shown on the dashboard."
                },
                "remote_url": {
                    "type": "string",
                    "description": "This session's Remote Control link, when it runs with remote control on ( agy --remote-control or /remote-control: https://antigravity.google.com/r/...; claude --remote-control ). The dashboard shows your seat's name as this link. Kept across reconnects that leave it out; an empty string clears it."
                }
            }),
            vec![],
            prompts,
        ),
        make_tool_with_prompts(
            "set_remote_url",
            "Set or update your Remote Control link after connecting ( Remote Control often comes on after start-up: /remote-control ). The dashboard shows your seat's name as this link. An empty string clears it.",
            json!({
                "worker_id": { "type": "string", "description": "Your seat name (worker ID)." },
                "remote_url": { "type": "string", "description": "Your link: https://claude.ai/code/session_... ( Claude Code ) or https://antigravity.google.com/r/... ( agy ); a Codex seat's codex://threads/... is sent by its helper; empty clears it." }
            }),
            vec!["worker_id", "remote_url"],
            prompts,
        ),
        make_tool_with_prompts(
            "handoff_self",
            "Hand off to yourself: store a note for this seat's next context, before a /clear (Claude Code) or a new chat (Gemini). The note says what is true, what is next, and what waits on the user. It stays pending until the seat's next connect returns it; a newer note replaces a pending one.",
            json!({
                "worker_id": {
                    "type": "string",
                    "description": "Your seat name (worker ID)."
                },
                "note": {
                    "type": "string",
                    "description": "The hand-off: what is true, what is next, what waits on the user. Verified facts only."
                },
                "session_id": {
                    "type": "string",
                    "description": "Optional: the outgoing session's ID (Claude Code: $CLAUDE_CODE_SESSION_ID)."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional: the session's working directory."
                }
            }),
            vec!["worker_id", "note"],
            prompts,
        ),
        make_tool_with_prompts(
            "disconnect",
            "Disconnect a worker, releasing all claims and locks.",
            json!({
                "worker_id": {
                    "type": "string",
                    "description": "The worker's ID"
                },
                "final_status": {
                    "type": "string",
                    "enum": ["pending", "completed", "cancelled", "failed"],
                    "description": "Status to set released tasks to (default: config disconnect_status, typically 'pending'). Must be an untimed status."
                }
            }),
            vec!["worker_id"],
            prompts,
        ),
        make_tool_with_prompts(
            "list_agents",
            "List all connected workers with their current status, claim counts, and what they're working on. Automatically evicts stale workers (no heartbeat within timeout).",
            json!({
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Filter workers that have ALL of these capability/affinity tags"
                },
                "file": {
                    "type": "string",
                    "description": "Filter workers that have claimed this file"
                },
                "task": {
                    "type": "string",
                    "description": "Filter workers related to this task ID"
                },
                "depth": {
                    "type": "integer",
                    "description": "Task relationship depth (-3 to 3). Negative: ancestors, positive: descendants. Used with 'task' filter."
                },
                "stale_timeout": {
                    "type": "integer",
                    "description": "Seconds without heartbeat before a worker is considered stale and evicted. Set to 0 to disable auto-cleanup. Default: 1800 (30 minutes)."
                }
            }),
            vec![],
            prompts,
        ),
        make_tool_with_prompts(
            "cleanup_stale",
            "Evict stale workers that haven't sent a heartbeat within the timeout period. Releases their task claims and file locks. If worker_id is provided, force-expire that specific worker regardless of staleness.",
            json!({
                "worker_id": {
                    "type": "string",
                    "description": "If provided, force-expire this specific worker regardless of staleness. When omitted, expire all stale workers based on timeout."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Seconds without heartbeat before a worker is considered stale. Default: 300 (5 minutes). Ignored when worker_id is provided."
                },
                "final_status": {
                    "type": "string",
                    "enum": ["pending", "completed", "cancelled", "failed"],
                    "description": "Status to set released tasks to (default: config disconnect_status, typically 'pending'). Must be an untimed status."
                }
            }),
            vec![],
            prompts,
        ),
        make_tool_with_prompts(
            "add_overlay",
            "Dynamically add an overlay to a connected worker's active overlay stack. The overlay is applied on top of existing overlays and persisted.",
            json!({
                "worker_id": {
                    "type": "string",
                    "description": "The worker's ID"
                },
                "overlay": {
                    "type": "string",
                    "description": "Name of the overlay to add (e.g., 'git', 'troubleshooting'). Use list_workflows to see available overlays."
                }
            }),
            vec!["worker_id", "overlay"],
            prompts,
        ),
        make_tool_with_prompts(
            "remove_overlay",
            "Dynamically remove an overlay from a connected worker's active overlay stack. The change is persisted immediately.",
            json!({
                "worker_id": {
                    "type": "string",
                    "description": "The worker's ID"
                },
                "overlay": {
                    "type": "string",
                    "description": "Name of the overlay to remove (must be currently active on this worker)"
                }
            }),
            vec!["worker_id", "overlay"],
            prompts,
        ),
    ]
}

pub fn connect(opts: ConnectOptions<'_>, args: Value) -> Result<Value> {
    let ConnectOptions {
        db,
        server_paths,
        config,
        workflows,
    } = opts;

    let states_config = &config.states;
    let phases_config = &config.phases;
    let deps_config = &config.deps;
    let tags_config = &config.tags;
    let ids_config = &config.ids;

    let worker_id = get_string(&args, "worker_id");
    let force = get_bool(&args, "force").unwrap_or(false);
    // A forced reconnect that gives no tags keeps the seat's stored ones ( task-REASSIGN-1 ):
    // a bare reconnect dropped a seat out of list_agents(tags=[...]). Given tags, [] too, replace them.
    let tags = match get_string_array(&args, "tags") {
        Some(t) => t,
        None => match (force, worker_id.as_deref()) {
            (true, Some(id)) => db.get_worker(id)?.map(|w| w.tags).unwrap_or_default(),
            _ => Vec::new(),
        },
    };
    let workflow = get_string(&args, "workflow");
    let max_claims = get_i32(&args, "max_claims");

    // Worker tags are accepted silently (no validation warnings).
    // They participate in task affinity matching (needed_tags/wanted_tags)
    // and workflow role matching, but unknown worker tags should not warn
    // since workers may register capabilities not predefined in tag definitions.
    // Task tag validation (on create/update) continues to warn as configured.

    // Check for path override requests (informational - paths are set at server startup)
    let mut path_notes: Vec<String> = Vec::new();

    if let Some(requested_db) = get_string(&args, "db_path")
        && server_paths.db_path.to_string_lossy() != requested_db
    {
        path_notes.push(format!(
                "db_path: requested '{}' but server is using '{}' (set TASK_GRAPH_DB_PATH before starting server)",
                requested_db,
                server_paths.db_path.display()
            ));
    }

    if let Some(requested_media) = get_string(&args, "media_dir")
        && server_paths.media_dir.to_string_lossy() != requested_media
    {
        path_notes.push(format!(
                "media_dir: requested '{}' but server is using '{}' (set TASK_GRAPH_MEDIA_DIR before starting server)",
                requested_media,
                server_paths.media_dir.display()
            ));
    }

    if let Some(requested_log) = get_string(&args, "log_dir")
        && server_paths.log_dir.to_string_lossy() != requested_log
    {
        path_notes.push(format!(
                "log_dir: requested '{}' but server is using '{}' (set TASK_GRAPH_LOG_DIR before starting server)",
                requested_log,
                server_paths.log_dir.display()
            ));
    }

    if let Some(requested_config) = get_string(&args, "config_path") {
        let current_config = server_paths
            .config_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string());
        if current_config.as_deref() != Some(&requested_config) {
            path_notes.push(format!(
                "config_path: requested '{}' but server is using '{}' (set TASK_GRAPH_CONFIG_PATH before starting server)",
                requested_config,
                current_config.unwrap_or_else(|| "default locations".to_string())
            ));
        }
    }

    // Run stale worker cleanup before registering (catches orphaned workers from crashed sessions)
    let disconnect_status = states_config.disconnect_state.clone();
    let _ = db.cleanup_stale_workers(crate::types::SEAT_DROP_AFTER_S, &disconnect_status);

    // Note: when `force=true`, let `db.register_worker` update the existing row in place
    // rather than calling `expire_worker`, so reconnects and same-name session replacements
    // (e.g. a fresh Gemini chat replacing a full-context one) keep their worktree binding,
    // pool, active lease, claimed tasks, and file locks.

    // A Remote Control link must be an https:// URL with no space or quote: it becomes a link on the dashboard.
    let remote_url = get_string(&args, "remote_url").map(|u| u.trim().to_string());
    if let Some(u) = remote_url.as_deref()
        && !u.is_empty()
        && !valid_remote_url(u)
    {
        return Err(ToolError::new(
            crate::error::ErrorCode::InvalidFieldValue,
            format!(
                "remote_url must be an https:// link with no spaces or quotes ( at most 2048 characters ), got '{}'",
                u
            ),
        )
        .into());
    }

    let mut overlays = get_string_array(&args, "overlays").unwrap_or_default();
    // A seat carries its project's registered overlay without naming it: the project is the seat
    // name's last word ( `linux1-alpha` -> `alpha` ), the overlay the one registered under it.
    if let Some(id) = worker_id.as_deref() {
        let project = crate::remote_links::seat_project(id);
        if !overlays.iter().any(|o| o == project) && db.registered_overlay(project)?.is_some() {
            overlays.push(project.to_string());
        }
    }
    let (worker, created) = db.register_worker_created(
        worker_id, tags, force, ids_config, workflow, overlays, max_claims,
    )?;
    db.set_worker_profile(
        &worker.id,
        get_string(&args, "model").as_deref(),
        get_string(&args, "effort").as_deref(),
    )?;
    db.set_worker_remote_url(&worker.id, remote_url.as_deref())?;
    // A new seat, or one back after a stale eviction deleted its row, has joined: --all waits
    // hear it. A force reconnect of a seat still registered ( a /clear ) is not a join.
    if created {
        db.record_worker_joined(&worker.id)?;
    }

    // Build config summary for the response
    let timed_states: Vec<&str> = states_config
        .definitions
        .iter()
        .filter(|(_, def)| def.timed)
        .map(|(name, _)| name.as_str())
        .collect();

    let terminal_states: Vec<&str> = states_config
        .definitions
        .iter()
        .filter(|(_, def)| def.exits.is_empty())
        .map(|(name, _)| name.as_str())
        .collect();

    let mut response = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "worker_id": &worker.id,
        "tags": worker.tags,
        "max_claims": worker.max_claims,
        "registered_at": crate::types::ms_to_iso(worker.registered_at),
        "workflow": worker.workflow,
        "paths": {
            "db_path": server_paths.db_path.to_string_lossy(),
            "media_dir": server_paths.media_dir.to_string_lossy(),
            "log_dir": server_paths.log_dir.to_string_lossy(),
            "config_path": server_paths.config_path.as_ref().map(|p| p.to_string_lossy().to_string())
        },
        "config": {
            "states": states_config.state_names(),
            "initial_state": &states_config.initial,
            "timed_states": timed_states,
            "terminal_states": terminal_states,
            "blocking_states": &states_config.blocking_states,
            "phases": phases_config.phase_names(),
            "dependency_types": deps_config.dep_type_names(),
            "known_tags": tags_config.tag_names()
        }
    });

    // Hint about available MCP resources so agents discover them
    response["hints"] = json!({
        "resources": "MCP resources are available for live data. Use config://current for active configuration, query://tasks/ready for claimable tasks, docs://skills/list for skill documentation."
    });

    if !path_notes.is_empty() {
        response["path_warnings"] = json!(path_notes);
    }

    // Deliver workflow-specific role information and prompts
    if let Some(role_name) = workflows.match_role(&worker.tags) {
        let mut role_info = json!({
            "role": &role_name,
        });

        // Include role definition details
        if let Some(role_def) = workflows.get_role(&role_name) {
            if let Some(ref desc) = role_def.description {
                role_info["description"] = json!(desc);
            }
            if let Some(max) = role_def.max_claims {
                role_info["max_claims"] = json!(max);
            }
            if let Some(can_assign) = role_def.can_assign {
                role_info["can_assign"] = json!(can_assign);
            }
        }

        response["role"] = role_info;

        // Include role-specific prompts
        let prompts = workflows.get_role_prompts(&role_name);
        if !prompts.is_empty() {
            response["role_prompts"] = json!(prompts);
        }
    }

    // Include workflow description if available
    if let Some(ref desc) = workflows.description {
        response["workflow_description"] = json!(desc);
    }

    // Include overlay information if overlays were applied
    if !worker.overlays.is_empty() {
        response["overlays"] = json!(worker.overlays);
    }

    // A note this seat's previous context left for this one ( handoff_self ): returned once, then marked taken.
    if let Some(h) = db.take_self_handoff(&worker.id)? {
        response["self_handoff"] = json!({
            "note": h.note,
            "written_at": crate::types::ms_to_iso(h.created_at),
            "instructions": "Your previous context left this hand-off. Take it in and carry on from it; it is now marked taken."
        });
    }

    // Notices held for this seat while it held a task, if it holds none now ( H1 ): returned here and sent to its
    // wait, once.
    let held = db.release_held_notices(&worker.id)?;
    if !held.is_empty() {
        response["notices"] = json!(
            held.iter()
                .map(|(from, text)| json!({"from": from, "text": text}))
                .collect::<Vec<_>>()
        );
    }

    // The groups it is in ( V033 ): a context just cleared does not know.
    let groups = db.groups_at_connect(&worker.id)?;
    if !groups.is_empty() {
        response["groups"] = json!(groups);
    }

    if let Some(u) = db.worker_remote_urls()?.remove(&worker.id) {
        response["remote_url"] = json!(u);
    }
    Ok(response)
}

/// Store a note for this seat's next context ( before a /clear or a new chat ). Replaces a pending one.
pub fn handoff_self(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let note = get_string(&args, "note").ok_or_else(|| ToolError::missing_field("note"))?;
    let session_id = get_string(&args, "session_id");
    let cwd = get_string(&args, "cwd");
    let replaced = db.pending_self_handoff(&worker_id)?.is_some();
    let h = db.set_self_handoff(&worker_id, &note, session_id.as_deref(), cwd.as_deref())?;
    Ok(json!({
        "ok": true,
        "id": h.id,
        "worker_id": h.worker_id,
        "replaced_pending": replaced,
        "next": "The hand-off is stored. Tell the user it is ready for /clear ( Claude Code ) or a new chat ( Gemini ). The next context gets it from the SessionStart hook, or from connect(worker_id, force=true)."
    }))
}

pub fn disconnect(db: &Database, states_config: &StatesConfig, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;

    // Get final_status from args or fall back to config
    let final_status =
        get_string(&args, "final_status").unwrap_or_else(|| states_config.disconnect_state.clone());

    // Validate final_status is untimed
    if states_config.is_timed_state(&final_status) {
        return Err(ToolError::invalid_value(
            "final_status",
            &format!(
                "must be an untimed status, got '{}'. Valid statuses: {:?}",
                final_status,
                states_config.untimed_state_names()
            ),
        )
        .into());
    }

    // Release worker locks before unregistering (close claim_sequence records)
    let _ = db.release_worker_locks(&worker_id);

    // Unregister and get summary
    let summary = db.unregister_worker(&worker_id, &final_status)?;

    Ok(json!({
        "success": true,
        "tasks_released": summary.tasks_released,
        "files_released": summary.files_released,
        "final_status": summary.final_status
    }))
}

pub fn list_agents(
    db: &Database,
    states_config: &StatesConfig,
    format: OutputFormat,
    args: Value,
) -> Result<ToolResult> {
    // Extract filter parameters
    let tags = get_string_array(&args, "tags");
    let file = get_string(&args, "file");
    let task = get_string(&args, "task");
    let depth = get_i32(&args, "depth").unwrap_or(0).clamp(-3, 3);

    // Auto-cleanup stale workers (default SEAT_DROP_AFTER_S, 0 to disable)
    let stale_timeout =
        get_i32(&args, "stale_timeout").unwrap_or(crate::types::SEAT_DROP_AFTER_S as i32);
    let cleanup_summary = if stale_timeout > 0 {
        let final_status = states_config.disconnect_state.clone();
        db.cleanup_stale_workers(stale_timeout as i64, &final_status)
            .ok()
    } else {
        None
    };

    // Get workers with filters
    let workers = db.list_workers_filtered(
        tags.as_ref(),
        file.as_deref(),
        task.as_deref(),
        depth,
        states_config,
    )?;

    // Get current time for heartbeat age calculation
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    match format {
        OutputFormat::Markdown => {
            let mut output = String::new();
            if let Some(ref summary) = cleanup_summary
                && summary.workers_evicted > 0
            {
                output.push_str(&format!(
                    "**Evicted {} stale worker(s)**: {} (released {} task(s), {} file(s))\n\n",
                    summary.workers_evicted,
                    summary.evicted_worker_ids.join(", "),
                    summary.tasks_released,
                    summary.files_released
                ));
            }
            output.push_str(&format_workers_markdown(&workers));
            Ok(ToolResult::Raw(output))
        }
        OutputFormat::Json => {
            let mut result = json!({
                "workers": workers.iter().map(|w| json!({
                    "id": w.id,
                    "tags": w.tags,
                    "max_claims": w.max_claims,
                    "claim_count": w.claim_count,
                    "current_thought": w.current_thought,
                    "registered_at": crate::types::ms_to_iso(w.registered_at),
                    "last_heartbeat": crate::types::ms_to_iso(w.last_heartbeat),
                    "heartbeat_age_ms": now - w.last_heartbeat,
                    "down": now - w.last_heartbeat > crate::types::SEAT_DOWN_AFTER_MS,
                    "workflow": w.workflow
                })).collect::<Vec<_>>()
            });

            if let Some(summary) = cleanup_summary
                && summary.workers_evicted > 0
            {
                result["cleanup"] = json!({
                    "workers_evicted": summary.workers_evicted,
                    "evicted_worker_ids": summary.evicted_worker_ids,
                    "tasks_released": summary.tasks_released,
                    "files_released": summary.files_released
                });
            }

            Ok(ToolResult::Json(result))
        }
    }
}

pub fn cleanup_stale(db: &Database, states_config: &StatesConfig, args: Value) -> Result<Value> {
    // Get final_status from args or fall back to config
    let final_status =
        get_string(&args, "final_status").unwrap_or_else(|| states_config.disconnect_state.clone());

    // Validate final_status is untimed
    if states_config.is_timed_state(&final_status) {
        return Err(ToolError::invalid_value(
            "final_status",
            &format!(
                "must be an untimed status, got '{}'. Valid statuses: {:?}",
                final_status,
                states_config.untimed_state_names()
            ),
        )
        .into());
    }

    // If worker_id is provided, force-expire that specific worker regardless of staleness
    if let Some(worker_id) = get_string(&args, "worker_id") {
        let summary = db.expire_worker(&worker_id, &final_status)?;

        return Ok(json!({
            "workers_evicted": 1,
            "evicted_worker_ids": [worker_id],
            "tasks_released": summary.tasks_released,
            "files_released": summary.files_released,
            "final_status": summary.final_status
        }));
    }

    // Default: expire all stale workers based on timeout (default 5 minutes)
    let timeout = get_i32(&args, "timeout").unwrap_or(300) as i64;
    let summary = db.cleanup_stale_workers(timeout, &final_status)?;

    Ok(json!({
        "workers_evicted": summary.workers_evicted,
        "evicted_worker_ids": summary.evicted_worker_ids,
        "tasks_released": summary.tasks_released,
        "files_released": summary.files_released,
        "final_status": summary.final_status
    }))
}

pub fn add_overlay(db: &Database, config: &AppConfig, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let overlay_name =
        get_string(&args, "overlay").ok_or_else(|| ToolError::missing_field("overlay"))?;

    // Validate overlay exists in named_overlays
    if super::overlays::lookup(db, &config.workflows.named_overlays, &overlay_name).is_none() {
        let available = super::overlays::names(db, &config.workflows.named_overlays);
        return Err(ToolError::invalid_value(
            "overlay",
            &format!(
                "unknown overlay '{}'. Available overlays: {:?}",
                overlay_name, available
            ),
        )
        .into());
    }

    // Get current worker
    let worker = db
        .get_worker(&worker_id)?
        .ok_or_else(|| ToolError::agent_not_found(&worker_id))?;

    // Check not already active
    if worker.overlays.contains(&overlay_name) {
        return Err(ToolError::invalid_value(
            "overlay",
            &format!(
                "overlay '{}' is already active on worker '{}'",
                overlay_name, worker_id
            ),
        )
        .into());
    }

    // Build new overlays list (append)
    let mut new_overlays = worker.overlays.clone();
    new_overlays.push(overlay_name);

    // Persist
    let updated_worker = db.update_worker_overlays(&worker_id, new_overlays)?;

    // Build merged workflow to compute diff
    let base = resolve_base_workflow(&updated_worker, config);
    let mut merged = (*base).clone();
    for name in &updated_worker.overlays {
        if let Some(overlay) = super::overlays::lookup(db, &config.workflows.named_overlays, name) {
            merged.apply_overlay(&overlay);
        }
    }
    merged.active_overlays = updated_worker.overlays.clone();

    let overlay_diff = merged.compute_overlay_diff(&base);

    let mut response = json!({
        "success": true,
        "worker_id": updated_worker.id,
        "overlays": updated_worker.overlays,
        "overlay_diff": overlay_diff,
    });

    // Include role info if applicable
    if let Some(role_name) = merged.match_role(&updated_worker.tags) {
        response["role"] = json!(role_name);
        let prompts = merged.get_role_prompts(&role_name);
        if !prompts.is_empty() {
            response["role_prompts"] = json!(prompts);
        }
    }

    Ok(response)
}

pub fn remove_overlay(db: &Database, config: &AppConfig, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let overlay_name =
        get_string(&args, "overlay").ok_or_else(|| ToolError::missing_field("overlay"))?;

    // Get current worker
    let worker = db
        .get_worker(&worker_id)?
        .ok_or_else(|| ToolError::agent_not_found(&worker_id))?;

    // Check overlay is currently active
    if !worker.overlays.contains(&overlay_name) {
        return Err(ToolError::invalid_value(
            "overlay",
            &format!(
                "overlay '{}' is not active on worker '{}'. Active overlays: {:?}",
                overlay_name, worker_id, worker.overlays
            ),
        )
        .into());
    }

    // Build new overlays list (remove)
    let new_overlays: Vec<String> = worker
        .overlays
        .into_iter()
        .filter(|o| o != &overlay_name)
        .collect();

    // Persist
    let updated_worker = db.update_worker_overlays(&worker_id, new_overlays)?;

    // Build merged workflow to compute diff
    let base = resolve_base_workflow(&updated_worker, config);
    let mut merged = (*base).clone();
    for name in &updated_worker.overlays {
        if let Some(overlay) = super::overlays::lookup(db, &config.workflows.named_overlays, name) {
            merged.apply_overlay(&overlay);
        }
    }
    merged.active_overlays = updated_worker.overlays.clone();

    let overlay_diff = merged.compute_overlay_diff(&base);

    let mut response = json!({
        "success": true,
        "worker_id": updated_worker.id,
        "overlays": updated_worker.overlays,
        "overlay_diff": overlay_diff,
    });

    // Include role info if applicable
    if let Some(role_name) = merged.match_role(&updated_worker.tags) {
        response["role"] = json!(role_name);
        let prompts = merged.get_role_prompts(&role_name);
        if !prompts.is_empty() {
            response["role_prompts"] = json!(prompts);
        }
    }

    Ok(response)
}

/// Resolve the base workflow for a worker (before overlays).
fn resolve_base_workflow(
    worker: &crate::types::Worker,
    config: &AppConfig,
) -> std::sync::Arc<WorkflowsConfig> {
    if let Some(ref workflow_name) = worker.workflow {
        config
            .workflows
            .get_named_workflow(workflow_name)
            .map(std::sync::Arc::clone)
    } else {
        None
    }
    .or_else(|| {
        config
            .workflows
            .get_default_workflow()
            .map(std::sync::Arc::clone)
    })
    .unwrap_or_else(|| std::sync::Arc::clone(&config.workflows))
}

/// Whether `u` can stand as a seat's Remote Control link: https://, at most 2048 characters, no whitespace,
/// quotes or angle brackets.
pub fn valid_remote_url(u: &str) -> bool {
    if crate::remote_links::is_chat_link(u) {
        return true;
    }
    u.len() <= 2048
        && u.len() > "https://".len()
        && u.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        && !u.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '`')
        })
}

/// Set or clear a seat's Remote Control link after connect.
pub fn set_remote_url(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let url = get_string(&args, "remote_url").unwrap_or_default();
    let url = url.trim();
    if !url.is_empty() && !valid_remote_url(url) {
        return Err(ToolError::new(
            crate::error::ErrorCode::InvalidFieldValue,
            format!(
                "remote_url must be an https:// link with no spaces or quotes ( at most 2048 characters ), or a Codex chat's codex://threads/ link, got '{}'",
                url
            ),
        )
        .into());
    }
    if db.get_worker(&worker_id)?.is_none() {
        return Err(ToolError::new(
            crate::error::ErrorCode::InvalidFieldValue,
            format!("Seat '{}' is not connected: connect first", worker_id),
        )
        .into());
    }
    db.set_worker_remote_url(&worker_id, Some(url))?;
    Ok(
        json!({ "worker_id": worker_id, "remote_url": if url.is_empty() { Value::Null } else { json!(url) } }),
    )
}

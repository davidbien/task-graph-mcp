//! MCP tool implementations.

pub mod advisories;
pub mod agents;
pub mod attachments;
pub mod claiming;
pub mod context;
pub mod deps;
pub mod directives;
pub mod events;
pub mod feedback;
pub mod files;
pub mod gates;
pub mod grades;
pub mod groups;
pub mod notices;
pub mod overlays;
pub mod prompts_tool;
pub mod query;
pub mod schema;
pub mod search;
pub mod skills;
pub mod tasks;
pub mod tracking;
pub mod worker;
pub mod workflows;
pub mod worktrees;

pub use context::ToolContext;

/// Tool exposure profile for an MCP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    /// Full coordinator toolset (default).
    #[default]
    Full,
    /// Slim 4-tool worker profile (`my_task`, `report`, `files`, `ask`).
    Worker,
}

use crate::config::{AppConfig, Prompts, ServerPaths, workflows::WorkflowsConfig};
use crate::db::Database;
use crate::error::ToolError;
use crate::format::{OutputFormat, ToolResult};
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Tool handler that processes MCP tool calls.
pub struct ToolHandler {
    pub db: Arc<Database>,
    pub media_dir: PathBuf,
    pub skills_dir: PathBuf,
    pub server_paths: Arc<ServerPaths>,
    pub prompts: Arc<Prompts>,
    /// Consolidated application configuration.
    pub config: AppConfig,
    pub default_format: OutputFormat,
    pub default_page_size: i32,
    pub path_mapper: Arc<crate::paths::PathMapper>,
    /// Shared wakeup signal for `wait_for_events` long-pollers.
    pub event_notify: Arc<Notify>,
    /// Shared shutdown token so in-flight long-polls abort cleanly on server exit.
    pub shutdown_token: CancellationToken,
    /// True when serving over Streamable HTTP (enables network-boundary restrictions).
    pub is_http: bool,
}

impl ToolHandler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: Arc<Database>,
        media_dir: PathBuf,
        skills_dir: PathBuf,
        server_paths: Arc<ServerPaths>,
        prompts: Arc<Prompts>,
        config: AppConfig,
        default_format: OutputFormat,
        default_page_size: i32,
        path_mapper: Arc<crate::paths::PathMapper>,
    ) -> Self {
        Self {
            db,
            media_dir,
            skills_dir,
            server_paths,
            prompts,
            config,
            default_format,
            default_page_size,
            path_mapper,
            event_notify: Arc::new(Notify::new()),
            shutdown_token: CancellationToken::new(),
            is_http: false,
        }
    }

    /// Attach a shared `Notify` handle so mutations wake `wait_for_events` waiters
    /// across handler reloads and sessions.
    pub fn with_event_notify(mut self, event_notify: Arc<Notify>) -> Self {
        self.event_notify = event_notify;
        self
    }

    /// Attach a shared shutdown token for clean termination of long-polling tool calls.
    pub fn with_shutdown_token(mut self, shutdown_token: CancellationToken) -> Self {
        self.shutdown_token = shutdown_token;
        self
    }

    /// Enable network-boundary restrictions when serving over HTTP.
    pub fn with_http_mode(mut self, is_http: bool) -> Self {
        self.is_http = is_http;
        self
    }

    /// Get the workflow config for a worker.
    /// Looks up the worker's workflow name and returns the corresponding config,
    /// or falls back to the configured default workflow, or the base config.
    /// If the worker has overlays, applies them on top of the base workflow
    /// and caches the merged result for reuse.
    pub fn get_workflow_for_worker(&self, worker_id: &str) -> Arc<WorkflowsConfig> {
        if let Ok(Some(worker)) = self.db.get_worker(worker_id) {
            // Resolve the base workflow
            let base = if let Some(ref workflow_name) = worker.workflow {
                self.config
                    .workflows
                    .get_named_workflow(workflow_name)
                    .map(Arc::clone)
            } else {
                None
            }
            .or_else(|| self.config.workflows.get_default_workflow().map(Arc::clone))
            .unwrap_or_else(|| Arc::clone(&self.config.workflows));

            // If the worker has overlays, build a merged config
            if !worker.overlays.is_empty() {
                // Check cache first (composite key: "workflow+overlay1+overlay2")
                let cache_key = format!(
                    "{}+{}",
                    worker.workflow.as_deref().unwrap_or("default"),
                    worker.overlays.join("+")
                );
                if let Some(cached) = self.config.workflows.get_named_workflow(&cache_key) {
                    return Arc::clone(cached);
                }

                // Build merged workflow by applying overlays in order
                let mut merged = (*base).clone();
                for name in &worker.overlays {
                    if let Some(overlay) =
                        overlays::lookup(&self.db, &self.config.workflows.named_overlays, name)
                    {
                        merged.apply_overlay(&overlay);
                    }
                }
                merged.active_overlays = worker.overlays.clone();
                return Arc::new(merged);
            }

            return base;
        }
        // Fall back to configured default workflow, or base config
        if let Some(default_workflow) = self.config.workflows.get_default_workflow() {
            Arc::clone(default_workflow)
        } else {
            Arc::clone(&self.config.workflows)
        }
    }

    /// Get all available tools.
    pub fn get_tools(&self) -> Vec<Tool> {
        let mut tools = Vec::new();

        // Worker tools
        tools.extend(agents::get_tools(&self.prompts));

        // Task tools (with dynamic state schema)
        tools.extend(tasks::get_tools(&self.prompts, &self.config.states));

        // Tracking tools
        tools.extend(tracking::get_tools(&self.prompts, &self.config.states));

        // Dependency tools
        tools.extend(deps::get_tools(&self.prompts, &self.config.deps));

        // Claiming tools (with dynamic state schema)
        tools.extend(claiming::get_tools(&self.prompts, &self.config.states));

        // File coordination tools
        tools.extend(files::get_tools(&self.prompts));

        // Attachment tools
        tools.extend(attachments::get_tools(&self.prompts));

        // Skill tools (no prompts needed, always available)
        tools.extend(skills::get_tools());

        // Schema introspection tools
        tools.extend(schema::get_tools());

        // Search tools
        tools.extend(search::get_tools(&self.prompts));

        // Query tools (read-only SQL)
        tools.extend(query::get_tools());

        // Gate checking tools
        tools.extend(gates::get_tools(&self.prompts));

        // Workflow discovery tools (no auth needed, callable before connect)
        tools.extend(workflows::get_tools());
        tools.extend(overlays::get_tools(&self.prompts));

        // Advisory tools
        tools.extend(advisories::get_tools());

        // `ask`: a seat's question to its coordinator ( task-SEAT-QUESTION-1 ), as on the slim profile
        tools.extend(worker::get_tools().into_iter().filter(|t| t.name == "ask"));

        // Findings: grades and the chart ( G1-G3 )
        tools.extend(grades::get_tools());

        // Scheduled notices ( N1 )
        tools.extend(notices::get_tools());

        // Seats which work together ( V033 )
        tools.extend(groups::get_tools());

        // Prompt query tools
        tools.extend(prompts_tool::get_tools());

        // Feedback tools (conditionally enabled)
        if self.config.feedback.enabled {
            tools.extend(feedback::get_tools());
        }

        // Event long-poll tool
        tools.extend(events::get_tools());

        // Quota/coordination directive tools
        tools.extend(directives::get_tools());

        // Worktree designation & hot-hot AI swap tools
        tools.extend(worktrees::get_tools());

        tools
    }

    /// Return `true` if `name` performs asynchronous waiting and should not be
    /// wrapped in an outer `spawn_blocking`.
    pub fn is_async_tool(name: &str) -> bool {
        matches!(name, "wait_for_events" | "mark_updates")
    }

    /// Call a tool by name (async entry point).
    #[allow(unused_variables)]
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult> {
        match name {
            "mark_updates" => files::mark_updates_async(Arc::clone(&self.db), arguments)
                .await
                .map(ToolResult::Json),
            "wait_for_events" => {
                let opts = events::WaitOptions::from_args(
                    &arguments,
                    self.config.states.disconnect_state.clone(),
                );
                events::wait_for_events_cancellable(
                    Arc::clone(&self.db),
                    Arc::clone(&self.event_notify),
                    Some(self.shutdown_token.clone()),
                    opts,
                )
                .await
                .map(ToolResult::Json)
            }
            _ => self.call_tool_sync(name, arguments),
        }
    }

    /// Synchronous implementation for all non-long-polling tools (safe to run inside `spawn_blocking`).
    pub fn call_tool_sync(&self, name: &str, arguments: Value) -> Result<ToolResult> {
        // Helper to wrap JSON results
        let json = |r: Result<Value>| r.map(ToolResult::Json);

        match name {
            // Worker tools
            "connect" => {
                // Resolve base workflow from args (worker isn't registered yet during connect)
                let base_workflow = arguments
                    .get("workflow")
                    .and_then(|v| v.as_str())
                    .and_then(|name| self.config.workflows.get_named_workflow(name))
                    .map(Arc::clone)
                    .or_else(|| self.config.workflows.get_default_workflow().map(Arc::clone))
                    .unwrap_or_else(|| Arc::clone(&self.config.workflows));

                // Apply overlays if specified
                let overlay_names: Vec<String> = arguments
                    .get("overlays")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                let workflow = if overlay_names.is_empty() {
                    base_workflow
                } else {
                    let mut merged = (*base_workflow).clone();
                    for name in &overlay_names {
                        if let Some(overlay) =
                            overlays::lookup(&self.db, &self.config.workflows.named_overlays, name)
                        {
                            merged.apply_overlay(&overlay);
                        }
                    }
                    merged.active_overlays = overlay_names;
                    Arc::new(merged)
                };

                json(agents::connect(
                    agents::ConnectOptions {
                        db: &self.db,
                        server_paths: &self.server_paths,
                        config: &self.config,
                        workflows: &workflow,
                    },
                    arguments,
                ))
            }
            "handoff_self" => json(agents::handoff_self(&self.db, arguments)),
            "set_overlay" => json(overlays::set_overlay(&self.db, arguments)),
            "set_remote_url" => json(agents::set_remote_url(&self.db, arguments)),
            // A seat's question goes to its coordinator through task-graph, never its client's screen
            //  ( task-SEAT-QUESTION-1 ): the slim profile's `ask`, offered to every seat.
            "ask" => json(worker::ask(self, arguments)),
            "disconnect" => json(agents::disconnect(&self.db, &self.config.states, arguments)),
            "list_agents" => agents::list_agents(
                &self.db,
                &self.config.states,
                self.default_format,
                arguments,
            ),
            "cleanup_stale" => json(agents::cleanup_stale(
                &self.db,
                &self.config.states,
                arguments,
            )),
            "add_overlay" => json(agents::add_overlay(&self.db, &self.config, arguments)),
            "remove_overlay" => json(agents::remove_overlay(&self.db, &self.config, arguments)),

            // Task tools
            "create" => json(tasks::create(&self.db, &self.config, arguments)),
            "grade" => json(grades::grade(&self.db, arguments)),
            "schedule_notice" => json(notices::schedule_notice(&self.db, arguments)),
            "collaborate" => json(groups::collaborate(&self.db, arguments)),
            "group_post" => json(groups::group_post(&self.db, arguments)),
            "group_read" => json(groups::group_read(&self.db, arguments)),
            "scheduled_notices" => json(notices::scheduled_notices(&self.db, arguments)),
            "findings" => grades::findings(
                &self.db,
                &self.config.states,
                self.default_format,
                arguments,
            ),
            "create_tree" => json(tasks::create_tree(&self.db, &self.config, arguments)),
            "get" => tasks::get(&self.db, self.default_format, arguments),
            "list_tasks" => tasks::list_tasks(
                &self.db,
                &self.config.states,
                &self.config.deps,
                self.default_format,
                arguments,
            ),
            "update" => {
                // Look up worker's workflow for prompts
                let worker_id = arguments
                    .get("worker_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let workflow = self.get_workflow_for_worker(&worker_id);
                let mut val = tasks::update(
                    tasks::UpdateOptions {
                        db: &self.db,
                        config: &self.config,
                        workflows: &workflow,
                    },
                    arguments,
                )?;
                if !worker_id.is_empty() {
                    worker::attach_piggyback_to_json(&self.db, &worker_id, &mut val);
                }
                Ok(ToolResult::Json(val))
            }
            "bulk_update" => {
                // Look up worker's workflow for prompts
                let worker_id = arguments
                    .get("worker_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let workflow = self.get_workflow_for_worker(worker_id);
                json(tasks::bulk_update(
                    tasks::UpdateOptions {
                        db: &self.db,
                        config: &self.config,
                        workflows: &workflow,
                    },
                    arguments,
                ))
            }
            "delete" => json(tasks::delete(&self.db, arguments)),
            "rename" => json(tasks::rename(&self.db, arguments)),
            "scan" => tasks::scan(&self.db, self.default_format, arguments),
            "status_summary" => json(tasks::status_summary(
                &self.db,
                &self.config.states,
                arguments,
            )),

            // Tracking tools
            "thinking" => {
                let agent_id = get_string(&arguments, "agent");
                let mut val = tracking::thinking(&self.db, &self.config.states, arguments)?;
                if let Some(ref aid) = agent_id {
                    worker::attach_piggyback_to_json(&self.db, aid, &mut val);
                }
                Ok(ToolResult::Json(val))
            }
            "task_history" => tracking::task_history(
                &self.db,
                &self.config.states,
                self.default_format,
                arguments,
            ),
            "log_metrics" => json(tracking::log_metrics(&self.db, arguments)),
            "get_metrics" => json(tracking::get_metrics(&self.db, arguments)),
            "project_history" => {
                tracking::project_history(&self.db, self.default_format, arguments)
            }

            // Dependency tools
            "link" => json(deps::link(&self.db, &self.config.deps, arguments)),
            "unlink" => json(deps::unlink(&self.db, arguments)),
            "relink" => json(deps::relink(&self.db, &self.config.deps, arguments)),

            // Claiming tools
            "claim" => {
                // Look up worker's workflow for prompts
                let worker_id = arguments
                    .get("worker_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let workflow = self.get_workflow_for_worker(&worker_id);
                let mut val = claiming::claim(&self.db, &self.config, &workflow, arguments)?;
                if !worker_id.is_empty() {
                    worker::attach_piggyback_to_json(&self.db, &worker_id, &mut val);
                }
                Ok(ToolResult::Json(val))
            }

            // File coordination tools
            "mark_file" => json(files::mark_file(&self.db, arguments)),
            "unmark_file" => json(files::unmark_file(&self.db, arguments)),
            "list_marks" => files::list_marks(&self.db, self.default_format, arguments),
            "mark_updates" => json(files::mark_updates(&self.db, arguments)),

            // Attachment tools
            "attach" => {
                if self.is_http
                    && let Some(fp) = get_string(&arguments, "file")
                    && !attachments::is_in_media_dir(&fp, &self.media_dir)
                {
                    return Err(ToolError::new(
                        crate::error::ErrorCode::InvalidPath,
                        "External host file references are disabled over HTTP; pass inline 'content' (optionally with store_as_file=true) or reference a file inside media_dir.",
                    )
                    .into());
                }
                json(attachments::attach(
                    &self.db,
                    &self.media_dir,
                    &self.config.attachments,
                    arguments,
                ))
            }
            "attachments" => {
                attachments::attachments(&self.db, &self.media_dir, self.default_format, arguments)
            }
            "detach" => json(attachments::detach(&self.db, &self.media_dir, arguments)),

            // Skill tools
            name if skills::is_skill_tool(name) => {
                json(skills::call_tool(&self.skills_dir, name, &arguments))
            }

            // Schema introspection tools
            "get_schema" => json(schema::get_schema(&self.db, arguments)),

            // Search tools
            "search" => json(search::search(&self.db, self.default_page_size, arguments)),

            // Query tools (read-only SQL)
            "query" => query::query(&self.db, self.default_format, arguments),

            // Gate checking tools
            "check_gates" => {
                // Look up worker's workflow for gate definitions
                // Since check_gates doesn't require worker_id, use base workflow
                json(gates::check_gates(
                    &self.db,
                    &self.config.workflows,
                    arguments,
                ))
            }

            "gate_run" => {
                let worker_id = get_string(&arguments, "worker_id").unwrap_or_default();
                let workflow = self.get_workflow_for_worker(&worker_id);
                json(gates::gate_run(
                    &self.db,
                    &self.config,
                    &workflow,
                    arguments,
                ))
            }

            // Advisory tools
            "get_advisory" => {
                // Look up worker's workflow for advisory definitions
                let worker_id = arguments
                    .get("worker_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let workflow = self.get_workflow_for_worker(worker_id);
                json(advisories::get_advisory(&self.db, &workflow, arguments))
            }

            // Prompt query tools
            "get_prompts" => {
                let worker_id = arguments
                    .get("worker_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let workflow = self.get_workflow_for_worker(worker_id);
                json(prompts_tool::get_prompts(&self.db, &workflow, arguments))
            }

            // Workflow discovery tools (no connection required)
            "list_workflows" => json(workflows::list_workflows(&self.config.workflows, &self.db)),

            // Directive tools
            "set_directive" => json(directives::set_directive(&self.db, arguments)),
            "list_directives" => json(directives::list_directives(&self.db, arguments)),

            // Worktree & hot-hot AI swap tools (plus machine/project/tree registry)
            "bind_worktree" => json(worktrees::bind_worktree(&self.db, arguments)),
            "list_worktrees" => json(worktrees::list_worktrees(&self.db, arguments)),
            "register_machine" => json(worktrees::register_machine(&self.db, arguments)),
            "list_machines" => json(worktrees::list_machines(&self.db, arguments)),
            "quota" => json(tracking::quota(&self.db, arguments)),
            "reading_costs" => json(tracking::reading_costs(&self.db, arguments)),
            "register_project" => json(worktrees::register_project(&self.db, arguments)),
            "list_projects" => json(worktrees::list_projects(&self.db, arguments)),
            "register_tree" => json(worktrees::register_tree(&self.db, arguments)),
            "retire_tree" => json(worktrees::retire_tree(&self.db, arguments)),
            "swap_worktree" => json(worktrees::swap_worktree(&self.db, arguments)),
            "handoff_ready" => json(worktrees::handoff_ready(&self.db, arguments)),
            "assume_handoff" => json(worktrees::assume_handoff(&self.db, arguments)),

            // Feedback tools (gated by config)
            "give_feedback" | "list_feedback" if !self.config.feedback.enabled => {
                Err(ToolError::unknown_tool(name).into())
            }
            "give_feedback" => {
                let db_dir = self
                    .server_paths
                    .db_path
                    .parent()
                    .unwrap_or(std::path::Path::new("."));
                json(feedback::give_feedback(
                    db_dir,
                    &self.config.feedback,
                    Some(&self.db),
                    arguments,
                ))
            }
            "list_feedback" => {
                let db_dir = self
                    .server_paths
                    .db_path
                    .parent()
                    .unwrap_or(std::path::Path::new("."));
                json(feedback::list_feedback(db_dir))
            }

            _ => Err(ToolError::unknown_tool(name).into()),
        }
    }
}

/// Helper to create a tool definition.
pub fn make_tool(name: &str, description: &str, properties: Value, required: Vec<&str>) -> Tool {
    let input_schema = rmcp::model::JsonObject::from_iter([
        ("type".to_string(), serde_json::json!("object")),
        ("properties".to_string(), properties),
        ("required".to_string(), serde_json::json!(required)),
    ]);

    Tool::new(name.to_string(), description.to_string(), input_schema)
}

/// Helper to create a tool definition with prompt overrides.
/// Looks up the tool description in prompts, falls back to default_description.
pub fn make_tool_with_prompts(
    name: &str,
    default_description: &str,
    properties: Value,
    required: Vec<&str>,
    prompts: &Prompts,
) -> Tool {
    let description = prompts
        .get_tool_description(name)
        .unwrap_or(default_description);
    make_tool(name, description, properties, required)
}

/// Helper to get a string from arguments.
pub fn get_string(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str().map(String::from))
}

/// Helper to get an i32 from arguments.
pub fn get_i32(args: &Value, key: &str) -> Option<i32> {
    args.get(key).and_then(|v| v.as_i64().map(|n| n as i32))
}

/// Helper to get an i64 from arguments.
pub fn get_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| v.as_i64())
}

/// Helper to get an f64 from arguments.
pub fn get_f64(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(|v| v.as_f64())
}

/// Helper to get a bool from arguments.
pub fn get_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

/// Helper to get a string array from arguments.
pub fn get_string_array(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(|v| {
        v.as_array().map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
    })
}

/// Helper to get either a single string or array of strings from arguments.
/// Normalizes to a Vec<String>.
pub fn get_string_or_array(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(|v| {
        if let Some(s) = v.as_str() {
            // Single string - wrap in vec
            Some(vec![s.to_string()])
        } else {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|item| item.as_str().map(String::from))
                    .collect()
            })
        }
    })
}

/// Parsed result that may be a list of IDs or a wildcard "*".
pub enum IdList {
    Ids(Vec<String>),
    Wildcard,
}

/// Like get_string_or_array, but recognizes "*" as a wildcard sentinel.
pub fn get_string_or_array_or_wildcard(args: &Value, key: &str) -> Option<IdList> {
    let vals = get_string_or_array(args, key)?;
    if vals.len() == 1 && vals[0] == "*" {
        Some(IdList::Wildcard)
    } else {
        Some(IdList::Ids(vals))
    }
}

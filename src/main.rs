//! Task Graph MCP Server
//!
//! A Rust MCP server providing atomic, token-efficient task management
//! for multi-agent coordination.

use anyhow::Result;
use arc_swap::ArcSwap;
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientJsonRpcMessage,
        ClientNotification, ClientRequest, Content, Implementation, InitializeRequest,
        InitializeRequestParams, InitializeResult, InitializedNotification,
        ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ReadResourceRequestParams, ReadResourceResult, RequestId, ResourceContents,
        ResourceUpdatedNotificationParam, ServerCapabilities, ServerJsonRpcMessage,
        SubscribeRequestParams, UnsubscribeRequestParams,
    },
    service::{Peer, RequestContext},
    transport::{
        TransportAdapterIdentity, WorkerTransport,
        io::stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService,
            session::{
                ServerSseMessage, SessionId, SessionManager,
                local::{
                    LocalSessionManager, LocalSessionManagerError, LocalSessionWorker,
                    SessionConfig, create_local_session,
                },
            },
        },
    },
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use task_graph_mcp::cli::diff::DiffArgs;
use task_graph_mcp::cli::diff::DiffFormat;
use task_graph_mcp::cli::export::ExportArgs;
use task_graph_mcp::cli::import::ImportArgs;
use task_graph_mcp::cli::{Cli, Command, Profile as CliProfile, UiMode as CliUiMode, migrate};
use task_graph_mcp::config::{
    AppConfig, Config, ConfigLoader, PhasesConfig, Prompts, ServerPaths, StatesConfig, UiMode,
    watcher::{WatchPaths, WatcherConfig, start_config_watcher},
    workflows::WorkflowsConfig,
};
use task_graph_mcp::dashboard;
use task_graph_mcp::db::Database;
use task_graph_mcp::db::directives::DirectiveInput;
use task_graph_mcp::db::export::ExportOptions;
use task_graph_mcp::db::import::ImportMode;
use task_graph_mcp::db::worktrees::{BindWorktreeInput, HandoffReadyInput, SwapWorktreeInput};
use task_graph_mcp::error::ToolError;
use task_graph_mcp::export::diff::{diff_snapshot_vs_database, diff_snapshots};
use task_graph_mcp::export::{CURRENT_SCHEMA_VERSION, Snapshot};
use task_graph_mcp::format::OutputFormat;
use task_graph_mcp::logging::{LogLevelFilter, Logger};
use task_graph_mcp::resources::ResourceHandler;
use task_graph_mcp::subscriptions::{MutationKind, SubscriptionManager};
use task_graph_mcp::tools::{
    ToolContext, ToolHandler, ToolProfile, events as event_tools, worker as worker_tools,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{Level, debug, info, warn};
use tracing_subscriber::FmtSubscriber;

/// Auto-discover the docs directory.
///
/// Looks for a `docs/` directory in the current working directory.
/// Returns `None` if no docs directory is found.
fn discover_docs_dir() -> Option<std::path::PathBuf> {
    let docs_path = std::path::PathBuf::from("docs");
    if docs_path.exists() && docs_path.is_dir() {
        Some(docs_path)
    } else {
        None
    }
}

static NEXT_SESSION_KEY: AtomicU64 = AtomicU64::new(1);

type PeerRegistry = Arc<Mutex<HashMap<u64, (Peer<RoleServer>, Arc<SubscriptionManager>)>>>;

/// MCP server handler.
///
/// Uses `ArcSwap` for `tool_handler` and `resource_handler` so that the config
/// file watcher can atomically swap in rebuilt handlers when config files change
/// on disk, without restarting the server.
#[derive(Clone)]
struct TaskGraphServer {
    session_key: u64,
    tool_handler: Arc<ArcSwap<ToolHandler>>,
    resource_handler: Arc<ArcSwap<ResourceHandler>>,
    prompts: Arc<ArcSwap<Prompts>>,
    /// Atomic level filter for logging (client can adjust via logging/setLevel).
    level_filter: Arc<LogLevelFilter>,
    /// Tracks which resource URIs this client has subscribed to for update
    /// notifications, enabling interrupt-style coordination instead of polling.
    subscriptions: Arc<SubscriptionManager>,
    /// Cross-session registry of active subscribed peers so mutations from any
    /// HTTP session or REST endpoint notify all subscribed clients.
    peer_registry: PeerRegistry,
    /// Broadcast wakeup signal for in-process `wait_for_events` callers.
    event_notify: Arc<Notify>,
    /// Shared cancellation token triggered on SIGINT/SIGTERM for clean shutdown.
    shutdown_token: CancellationToken,
    /// Tool profile exposed to this client (`Full` or slim `Worker`).
    profile: ToolProfile,
}

impl TaskGraphServer {
    #[allow(clippy::too_many_arguments)]
    fn new(
        db: Arc<Database>,
        media_dir: std::path::PathBuf,
        skills_dir: std::path::PathBuf,
        server_paths: Arc<ServerPaths>,
        prompts: Arc<Prompts>,
        app_config: AppConfig,
        default_format: OutputFormat,
        default_page_size: i32,
        path_mapper: Arc<task_graph_mcp::paths::PathMapper>,
        level_filter: Arc<LogLevelFilter>,
        profile: ToolProfile,
        is_http: bool,
    ) -> Self {
        let event_notify = Arc::new(Notify::new());
        let shutdown_token = CancellationToken::new();
        let tool_handler = Arc::new(
            ToolHandler::new(
                Arc::clone(&db),
                media_dir,
                skills_dir.clone(),
                server_paths,
                Arc::clone(&prompts),
                app_config.clone(),
                default_format,
                default_page_size,
                path_mapper,
            )
            .with_event_notify(Arc::clone(&event_notify))
            .with_shutdown_token(shutdown_token.clone())
            .with_http_mode(is_http),
        );
        // Auto-discover docs directory
        let docs_dir = discover_docs_dir();
        let mut resource_handler = ResourceHandler::new(db, app_config).with_skills_dir(skills_dir);
        if let Some(ref dir) = docs_dir {
            resource_handler = resource_handler.with_docs_dir(dir.clone());
        }
        let resource_handler = Arc::new(resource_handler);

        Self {
            session_key: NEXT_SESSION_KEY.fetch_add(1, Ordering::Relaxed),
            tool_handler: Arc::new(ArcSwap::from(tool_handler)),
            resource_handler: Arc::new(ArcSwap::from(resource_handler)),
            prompts: Arc::new(ArcSwap::from(prompts)),
            level_filter,
            subscriptions: Arc::new(SubscriptionManager::new()),
            peer_registry: Arc::new(Mutex::new(HashMap::new())),
            event_notify,
            shutdown_token,
            profile,
        }
    }

    /// Clone shared handlers for a new HTTP MCP session, while giving the session
    /// its own independent subscription table and log-level filter and sharing
    /// the cross-session peer notification registry.
    fn clone_for_session(&self, profile: ToolProfile) -> Self {
        Self {
            session_key: NEXT_SESSION_KEY.fetch_add(1, Ordering::Relaxed),
            tool_handler: Arc::clone(&self.tool_handler),
            resource_handler: Arc::clone(&self.resource_handler),
            prompts: Arc::clone(&self.prompts),
            level_filter: Arc::new(LogLevelFilter::default()),
            subscriptions: Arc::new(SubscriptionManager::new()),
            peer_registry: Arc::clone(&self.peer_registry),
            event_notify: Arc::clone(&self.event_notify),
            shutdown_token: self.shutdown_token.clone(),
            profile,
        }
    }

    /// Wake in-process `wait_for_events` callers and broadcast resource update
    /// notifications across all subscribed MCP sessions (pruning disconnected peers).
    fn broadcast_mutations(&self, mutations: &[MutationKind], source: &str) {
        if mutations.is_empty() {
            return;
        }
        self.event_notify.notify_waiters();

        let targets: Vec<(u64, Peer<RoleServer>, Vec<String>)> = {
            let guard = self.peer_registry.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .filter_map(|(&key, (peer, subs))| {
                    if !subs.has_subscriptions() {
                        return None;
                    }
                    let affected = subs.affected_subscriptions(mutations);
                    if affected.is_empty() {
                        None
                    } else {
                        Some((key, peer.clone(), affected))
                    }
                })
                .collect()
        };

        if !targets.is_empty() {
            let registry = Arc::clone(&self.peer_registry);
            let source_owned = source.to_string();
            tokio::spawn(async move {
                let mut dead_keys = Vec::new();
                for (key, peer, uris) in targets {
                    for uri in uris {
                        debug!(uri = %uri, source = %source_owned, "Sending resource updated notification");
                        let param = ResourceUpdatedNotificationParam { uri };
                        if peer.notify_resource_updated(param).await.is_err() {
                            dead_keys.push(key);
                            break;
                        }
                    }
                }
                if !dead_keys.is_empty() {
                    let mut guard = registry.lock().unwrap_or_else(|e| e.into_inner());
                    for k in dead_keys {
                        guard.remove(&k);
                    }
                }
            });
        }
    }
}

/// Default server instructions when no prompts.yaml is present.
const DEFAULT_INSTRUCTIONS: &str = "\
Task graph for multi-agent coordination. Start: connect() \u{2192} list_tasks(ready=true) \u{2192} claim() \u{2192} work \u{2192} update(state=\"completed\").
Use get_skill(\"basics\") for full documentation. \
Use resources (config://, docs://, query://) for live configuration and documentation \u{2014} \
e.g. config://current for active settings, query://tasks/ready for claimable tasks, docs://skills/list for available skills.";

impl ServerHandler for TaskGraphServer {
    fn get_info(&self) -> InitializeResult {
        let instructions = match self.profile {
            ToolProfile::Worker => worker_tools::WORKER_INSTRUCTIONS.to_string(),
            ToolProfile::Full => {
                let prompts = self.prompts.load();
                prompts
                    .instructions
                    .clone()
                    .unwrap_or_else(|| DEFAULT_INSTRUCTIONS.to_string())
            }
        };

        InitializeResult {
            protocol_version: Default::default(),
            server_info: rmcp::model::Implementation {
                name: "task-graph-mcp".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            },
            capabilities: ServerCapabilities {
                tools: Some(rmcp::model::ToolsCapability::default()),
                resources: Some(rmcp::model::ResourcesCapability {
                    subscribe: Some(Default::default()),
                    list_changed: None,
                }),
                logging: Some(Default::default()),
                ..Default::default()
            },
            instructions: Some(instructions),
        }
    }

    async fn set_level(
        &self,
        request: rmcp::model::SetLevelRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        self.level_filter.set(request.level);
        tracing::info!(level = ?request.level, "Logging level updated via MCP");
        Ok(())
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let uri = request.uri;
        let is_new = self.subscriptions.subscribe(&uri);
        {
            let mut guard = self.peer_registry.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(
                self.session_key,
                (context.peer.clone(), Arc::clone(&self.subscriptions)),
            );
        }
        if is_new {
            info!(uri = %uri, "Client subscribed to resource");
        } else {
            debug!(uri = %uri, "Client re-subscribed to resource (already subscribed)");
        }
        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<(), ErrorData> {
        let uri = request.uri;
        let was_present = self.subscriptions.unsubscribe(&uri);
        if !self.subscriptions.has_subscriptions() {
            let mut guard = self.peer_registry.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&self.session_key);
        }
        if was_present {
            info!(uri = %uri, "Client unsubscribed from resource");
        } else {
            debug!(uri = %uri, "Client unsubscribed from resource (was not subscribed)");
        }
        Ok(())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        let tools = match self.profile {
            ToolProfile::Worker => worker_tools::get_tools(),
            ToolProfile::Full => self.tool_handler.load().get_tools(),
        };
        Ok(ListToolsResult {
            tools,
            next_cursor: None,
            meta: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResult, ErrorData> {
        let tool_name = request.name.clone();
        let start = std::time::Instant::now();

        // Create logger for this request
        let logger = Logger::new()
            .with_peer(context.peer.clone())
            .with_level_filter(Arc::clone(&self.level_filter))
            .with_name(format!("tool:{}", tool_name));
        let tool_ctx = ToolContext::new(logger);

        let handler = self.tool_handler.load_full();
        let args = Value::Object(request.arguments.unwrap_or_default());
        let call_result = match self.profile {
            ToolProfile::Worker => {
                if worker_tools::is_worker_tool(&tool_name) {
                    let tname = tool_name.to_string();
                    tokio::task::spawn_blocking(move || {
                        worker_tools::call_tool(&handler, &tname, args)
                            .map(task_graph_mcp::format::ToolResult::Json)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
                    .and_then(|r| r)
                } else {
                    Err(ToolError::unknown_tool(&tool_name).into())
                }
            }
            ToolProfile::Full => {
                if ToolHandler::is_async_tool(&tool_name) {
                    handler.call_tool(&tool_name, args, &tool_ctx).await
                } else {
                    let tname = tool_name.to_string();
                    tokio::task::spawn_blocking(move || handler.call_tool_sync(&tname, args))
                        .await
                        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
                        .and_then(|r| r)
                }
            }
        };
        match call_result {
            Ok(result) => {
                let elapsed = start.elapsed();
                debug!(tool = %tool_name, duration_ms = elapsed.as_millis() as u64, "Tool call succeeded");

                // Wake any in-process wait_for_events callers and notify subscribed
                // resources across all active sessions about mutations from this tool call.
                let mutations = mutations_for_tool(&tool_name);
                self.broadcast_mutations(&mutations, &tool_name);

                Ok(CallToolResult {
                    content: vec![Content::text(result.into_string())],
                    is_error: None,
                    meta: None,
                    structured_content: None,
                })
            }
            Err(e) => {
                let elapsed = start.elapsed();
                // Try to downcast to ToolError for structured response
                let error_json = match e.downcast::<ToolError>() {
                    Ok(tool_err) => {
                        warn!(
                            tool = %tool_name,
                            error_code = ?tool_err.code,
                            error_message = %tool_err.message,
                            duration_ms = elapsed.as_millis() as u64,
                            "Tool call failed"
                        );
                        serde_json::to_string(&tool_err).unwrap_or_else(|_| {
                            json!({ "error": tool_err.to_string() }).to_string()
                        })
                    }
                    Err(e) => {
                        warn!(
                            tool = %tool_name,
                            error = %e,
                            duration_ms = elapsed.as_millis() as u64,
                            "Tool call failed with internal error"
                        );
                        json!({
                            "code": "INTERNAL_ERROR",
                            "message": e.to_string()
                        })
                        .to_string()
                    }
                };
                Ok(CallToolResult {
                    content: vec![Content::text(error_json)],
                    is_error: Some(true),
                    meta: None,
                    structured_content: None,
                })
            }
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        let handler = self.resource_handler.load();
        Ok(ListResourcesResult {
            resources: handler.get_resources(),
            next_cursor: None,
            meta: None,
        })
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        let handler = self.resource_handler.load();
        Ok(ListResourceTemplatesResult {
            resource_templates: handler.get_resource_templates(),
            next_cursor: None,
            meta: None,
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResult, ErrorData> {
        let handler = self.resource_handler.load_full();
        let uri_string = request.uri.to_string();
        let uri_for_exec = uri_string.clone();
        let res = tokio::task::spawn_blocking(move || handler.read_resource_sync(&uri_for_exec))
            .await
            .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
            .and_then(|r| r);
        match res {
            Ok(result) => Ok(ReadResourceResult {
                contents: vec![ResourceContents::text(
                    serde_json::to_string_pretty(&result).unwrap_or_default(),
                    request.uri,
                )],
            }),
            Err(e) => {
                warn!(
                    resource_uri = %uri_string,
                    error = %e,
                    "Resource read failed"
                );
                Err(ErrorData::resource_not_found(
                    format!("Unknown resource: {}", uri_string),
                    Some(json!({ "error": e.to_string() })),
                ))
            }
        }
    }
}

/// Map a tool name to the mutation categories it causes.
/// Used to determine which subscribed resource URIs need notifications
/// after a successful tool call.
fn mutations_for_tool(tool_name: &str) -> Vec<MutationKind> {
    match tool_name {
        // Task mutations
        "create" | "create_tree" | "delete" | "rename" | "bulk_update" => {
            vec![MutationKind::TaskChanged]
        }
        // Update can change status, which affects claimed/ready/blocked views
        "update" => vec![MutationKind::TaskChanged],
        // A seat's Remote Control link shows on the dashboard
        "set_remote_url" => vec![MutationKind::AgentChanged],
        // A recorded run attaches gates and may complete findings
        "gate_run" => vec![MutationKind::TaskChanged, MutationKind::AttachmentChanged],
        // Claiming changes task status and agent claims
        "claim" => vec![MutationKind::TaskChanged, MutationKind::AgentChanged],
        // Dependency mutations affect ready/blocked status
        "link" | "unlink" | "relink" => {
            vec![MutationKind::DependencyChanged, MutationKind::TaskChanged]
        }
        // File coordination
        "mark_file" | "unmark_file" => vec![MutationKind::FileMarkChanged],
        // Agent lifecycle & worktree hot-swap
        "connect" | "disconnect" | "handoff_self" | "cleanup_stale" | "set_directive"
        | "add_overlay" | "remove_overlay" | "bind_worktree" | "register_machine"
        | "register_project" | "register_tree" | "retire_tree" | "schedule_notice"
        | "scheduled_notices" | "collaborate" | "group_post" => {
            vec![MutationKind::AgentChanged]
        }
        "swap_worktree" | "handoff_ready" | "assume_handoff" => {
            vec![
                MutationKind::TaskChanged,
                MutationKind::AgentChanged,
                MutationKind::FileMarkChanged,
            ]
        }
        // Attachments
        "attach" | "detach" => vec![MutationKind::AttachmentChanged],
        // Tracking tools update agent state
        "thinking" | "log_metrics" => vec![MutationKind::AgentChanged],
        // Slim worker profile tools
        "my_task" => vec![MutationKind::TaskChanged, MutationKind::AgentChanged],
        "report" => vec![
            MutationKind::TaskChanged,
            MutationKind::AgentChanged,
            MutationKind::AttachmentChanged,
        ],
        "files" => vec![MutationKind::FileMarkChanged],
        "ask" => vec![MutationKind::TaskChanged, MutationKind::AttachmentChanged],
        // Read-only tools cause no mutations
        "get" | "list_tasks" | "list_agents" | "list_marks" | "mark_updates" | "attachments"
        | "get_schema" | "search" | "query" | "check_gates" | "task_history" | "get_metrics"
        | "project_history" | "list_workflows" | "get_prompts" | "give_feedback"
        | "list_feedback" | "scan" | "status_summary" | "wait_for_events" | "list_directives"
        | "list_worktrees" | "list_machines" | "list_projects" | "quota" | "reading_costs"
        | "group_read" => {
            vec![]
        }
        // Skills tools are read-only
        name if name.starts_with("get_skill") || name.starts_with("list_skills") => vec![],
        // Unknown tools -- conservatively notify nothing
        _ => vec![],
    }
}

/// Convert CLI Profile to ToolProfile
fn cli_profile_to_tool_profile(p: CliProfile) -> ToolProfile {
    match p {
        CliProfile::Full => ToolProfile::Full,
        CliProfile::Worker => ToolProfile::Worker,
    }
}

/// Convert CLI UiMode to config UiMode
fn cli_ui_mode_to_config(cli_mode: CliUiMode) -> UiMode {
    match cli_mode {
        CliUiMode::None => UiMode::None,
        CliUiMode::Web => UiMode::Web,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Initialize logging based on --log option
    let level = if cli.verbose {
        Level::DEBUG
    } else {
        Level::INFO
    };
    match cli.log.as_str() {
        "0" | "off" => {
            // No logging
        }
        "1" | "stdout" => {
            let subscriber = FmtSubscriber::builder()
                .with_max_level(level)
                .with_writer(std::io::stdout)
                .finish();
            tracing::subscriber::set_global_default(subscriber)?;
        }
        "2" | "stderr" => {
            let subscriber = FmtSubscriber::builder()
                .with_max_level(level)
                .with_writer(std::io::stderr)
                .finish();
            tracing::subscriber::set_global_default(subscriber)?;
        }
        filename => {
            // Log to file (append mode)
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(filename)?;
            let subscriber = FmtSubscriber::builder()
                .with_max_level(level)
                .with_writer(file)
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(subscriber)?;
        }
    }

    // Load configuration using the new ConfigLoader with tier merging
    // If explicit config path given, set it as env var for ConfigLoader to pick up
    // SAFETY: This is safe at program startup before any other threads are spawned
    if let Some(config_path) = &cli.config {
        // Use unsafe block for set_var which is required in Rust 2024 edition
        unsafe {
            std::env::set_var("TASK_GRAPH_CONFIG_PATH", config_path);
        }
    }
    let mut loader = ConfigLoader::load()?;

    // Track if using deprecated paths
    if loader.is_using_deprecated() {
        eprintln!(
            "Warning: Using deprecated config directory '.task-graph/'. \
             Run 'task-graph migrate' to move to 'task-graph/'."
        );
    }

    let config_path_used = loader
        .config_path()
        .map(|p| p.to_string_lossy().to_string());

    // Get mutable reference to apply CLI overrides
    let config = loader.config_mut();

    // Override paths from CLI arguments
    if let Some(db_path) = &cli.database {
        config.server.db_path = db_path.into();
    }
    if let Some(media_dir) = &cli.media_dir {
        config.server.media_dir = media_dir.into();
    }
    if let Some(log_dir) = &cli.log_dir {
        config.server.log_dir = log_dir.into();
    }

    // Override UI settings from CLI arguments
    if let Some(ui_mode) = cli.ui {
        config.server.ui.mode = cli_ui_mode_to_config(ui_mode);
    }
    if let Some(ui_port) = cli.ui_port {
        config.server.ui.port = ui_port;
    }

    // Handle subcommands
    match cli.command {
        Some(Command::Export(args)) => {
            run_export(config, args)?;
        }
        Some(Command::Import(args)) => {
            run_import(config, args)?;
        }
        Some(Command::Diff(args)) => {
            run_diff(config, args)?;
        }
        Some(Command::Migrate(args)) => {
            // Run migration command
            migrate::run_migrate(&args)?;
        }
        Some(Command::Agent(agent_args)) => {
            // Run agent CLI command - it loads its own config internally
            // The agent module handles its own exit codes internally
            use task_graph_mcp::cli::agent;
            agent::run_agent_command_and_exit(agent_args);
        }
        Some(Command::Serve) => {
            // Explicit 'serve' subcommand - start MCP server (stdio or HTTP)
            let prompts = loader.load_prompts();
            let workflows = load_workflows_with_cache(&loader);
            let config = loader.into_config();
            run_server(
                config,
                prompts,
                workflows,
                config_path_used,
                cli.http,
                cli.http_token,
                cli.allow_unauthenticated_http,
                cli_profile_to_tool_profile(cli.profile),
            )
            .await?;
        }
        None => {
            if cli.stdio && cli.http.is_some() {
                anyhow::bail!("Cannot specify both --stdio and --http");
            }
            if cli.stdio || cli.http.is_some() {
                let prompts = loader.load_prompts();
                let workflows = load_workflows_with_cache(&loader);
                let config = loader.into_config();
                run_server(
                    config,
                    prompts,
                    workflows,
                    config_path_used,
                    cli.http,
                    cli.http_token,
                    cli.allow_unauthenticated_http,
                    cli_profile_to_tool_profile(cli.profile),
                )
                .await?;
            } else {
                // No subcommand and no --stdio/--http flag: print helpful usage info
                print_usage_info();
            }
        }
    }

    Ok(())
}

/// Print usage information when the executable is run without arguments.
fn print_usage_info() {
    let version = env!("CARGO_PKG_VERSION");
    eprintln!(
        r#"task-graph-mcp v{version} - Task Graph MCP Server

This is an MCP (Model Context Protocol) server for multi-agent task coordination.
It provides tools for creating, managing, and tracking tasks across multiple agents.

USAGE:
    task-graph-mcp --stdio         Start the MCP server on stdio (for MCP clients)
    task-graph-mcp --http [ADDR]   Start the MCP server over Streamable HTTP (default 127.0.0.1:31995)
    task-graph-mcp serve           Same as --stdio (or add --http [ADDR])
    task-graph-mcp agent <CMD>     CLI commands for background workers
    task-graph-mcp export [FILE]   Export database to JSON
    task-graph-mcp import <FILE>   Import from JSON export
    task-graph-mcp --help          Show full help

EXAMPLES:
    # Configure in Claude Code or other MCP clients:
    task-graph-mcp --stdio

    # CLI access for scripts and background agents:
    task-graph-mcp agent connect --tags build,test
    task-graph-mcp agent list-tasks --ready
    task-graph-mcp agent claim <task-id>
    task-graph-mcp agent update <task-id> --status completed
    task-graph-mcp agent disconnect

    # Interactive mode for debugging:
    task-graph-mcp agent interactive

For more information, visit: https://github.com/crates/task-graph-mcp
"#
    );
}

/// Load workflows config and pre-load named workflow configs into cache.
/// If default_workflow is configured, that workflow becomes the base config.
fn load_workflows_with_cache(loader: &ConfigLoader) -> WorkflowsConfig {
    let default_workflow_name = loader.config().server.default_workflow.clone();

    // If a default workflow is configured, load it as the base
    let mut workflows = if let Some(ref name) = default_workflow_name {
        match loader.load_workflow_by_name(name) {
            Ok(workflow_config) => {
                info!("Using '{}' as default workflow", name);
                workflow_config
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to load default workflow '{}': {}. Using built-in defaults.",
                    name,
                    e
                );
                loader.load_workflows()
            }
        }
    } else {
        loader.load_workflows()
    };

    // List all available named workflows and load them into cache
    let workflow_names = loader.list_workflows();

    for name in workflow_names {
        match loader.load_workflow_by_name(&name) {
            Ok(workflow_config) => {
                info!("Loaded workflow '{}' for per-worker selection", name);
                workflows
                    .named_workflows
                    .insert(name, Arc::new(workflow_config));
            }
            Err(e) => {
                tracing::warn!("Failed to load workflow '{}': {}", name, e);
            }
        }
    }

    // If default workflow was set, store the key for lookup
    if let Some(ref name) = default_workflow_name
        && workflows.named_workflows.contains_key(name)
    {
        workflows.default_workflow_key = Some(name.clone());
    }

    if !workflows.named_workflows.is_empty() {
        info!(
            "Workflow cache: {} named workflows available",
            workflows.named_workflows.len()
        );
    }

    // Load overlay configs (raw deltas, not merged with defaults)
    let overlay_names = loader.list_overlays();
    for name in overlay_names {
        match loader.load_overlay_by_name(&name) {
            Ok(config) => {
                info!(
                    "Loaded overlay '{}' for composable workflow extension",
                    name
                );
                workflows.named_overlays.insert(name, Arc::new(config));
            }
            Err(e) => {
                warn!("Failed to load overlay '{}': {}", name, e);
            }
        }
    }

    if !workflows.named_overlays.is_empty() {
        info!(
            "Overlay cache: {} named overlays available",
            workflows.named_overlays.len()
        );
    }

    workflows
}

/// Rebuild config from disk using a fresh ConfigLoader, then rebuild the
/// ToolHandler and ResourceHandler and swap them into the server atomically.
///
/// Immutable state (db, server_paths, path_mapper, level_filter, media/skills dirs)
/// is carried over from the original server construction since those are not
/// expected to change via config file edits.
fn reload_config(server: &TaskGraphServer, reload_ctx: &ReloadContext) {
    info!("Reloading configuration from disk...");

    // Re-load configuration from disk using a fresh ConfigLoader
    let loader = match ConfigLoader::load() {
        Ok(loader) => loader,
        Err(e) => {
            warn!(
                "Config reload failed during load: {}. Keeping current config.",
                e
            );
            return;
        }
    };

    // Reload prompts
    let prompts = loader.load_prompts();

    // Reload workflows with cache
    let workflows = load_workflows_with_cache(&loader);

    // Re-derive states and phases from the new workflows
    let states_config: StatesConfig = (&workflows).into();
    let phases_config: PhasesConfig = (&workflows).into();

    // Validate
    if let Err(e) = states_config.validate() {
        warn!(
            "Config reload failed validation (states): {}. Keeping current config.",
            e
        );
        return;
    }

    // Re-load the base config for dependencies, auto_advance, etc.
    let new_config = loader.into_config();
    if let Err(e) = new_config.dependencies.validate() {
        warn!(
            "Config reload failed validation (dependencies): {}. Keeping current config.",
            e
        );
        return;
    }

    // Wrap in Arc and build consolidated AppConfig
    let prompts = Arc::new(prompts);
    let workflows = Arc::new(workflows);
    task_graph_mcp::gates::set_live_workflows(Arc::clone(&workflows));
    let states_config = Arc::new(states_config);
    let phases_config = Arc::new(phases_config);
    let deps_config = Arc::new(new_config.dependencies.clone());
    let auto_advance = Arc::new(new_config.auto_advance.clone());
    let attachments_config = Arc::new(new_config.attachments.clone());
    let mut tags_config = new_config.tags.clone();
    tags_config.register_workflow_tags(&workflows.all_role_tags());
    let tags_config = Arc::new(tags_config);
    let ids_config = Arc::new(new_config.ids.clone());

    let feedback_config = Arc::new(new_config.feedback.clone());
    let app_config = AppConfig::new(
        Arc::clone(&states_config),
        Arc::clone(&phases_config),
        Arc::clone(&deps_config),
        Arc::clone(&auto_advance),
        Arc::clone(&attachments_config),
        Arc::clone(&tags_config),
        ids_config,
        Arc::clone(&workflows),
        feedback_config,
    );

    // Build new ToolHandler (preserving shared event_notify handle)
    let new_tool_handler = Arc::new(
        ToolHandler::new(
            Arc::clone(&reload_ctx.db),
            reload_ctx.media_dir.clone(),
            reload_ctx.skills_dir.clone(),
            Arc::clone(&reload_ctx.server_paths),
            Arc::clone(&prompts),
            app_config.clone(),
            reload_ctx.default_format,
            reload_ctx.default_page_size,
            Arc::clone(&reload_ctx.path_mapper),
        )
        .with_event_notify(Arc::clone(&server.event_notify))
        .with_shutdown_token(server.shutdown_token.clone())
        .with_http_mode(reload_ctx.is_http),
    );

    // Build new ResourceHandler
    let docs_dir = discover_docs_dir();
    let mut new_resource_handler = ResourceHandler::new(Arc::clone(&reload_ctx.db), app_config)
        .with_skills_dir(reload_ctx.skills_dir.clone());
    if let Some(ref dir) = docs_dir {
        new_resource_handler = new_resource_handler.with_docs_dir(dir.clone());
    }
    let new_resource_handler = Arc::new(new_resource_handler);

    // Atomically swap in the new handlers
    server.tool_handler.store(new_tool_handler);
    server.resource_handler.store(new_resource_handler);
    server.prompts.store(prompts);

    info!("Configuration reloaded successfully");
}

/// Immutable context needed by the reload path -- values that do not change
/// when config files are edited on disk.
#[derive(Clone)]
struct ReloadContext {
    db: Arc<Database>,
    media_dir: std::path::PathBuf,
    skills_dir: std::path::PathBuf,
    server_paths: Arc<ServerPaths>,
    path_mapper: Arc<task_graph_mcp::paths::PathMapper>,
    default_format: OutputFormat,
    default_page_size: i32,
    is_http: bool,
}

/// Run the MCP server
#[allow(clippy::too_many_arguments)]
async fn run_server(
    config: Config,
    prompts: Prompts,
    workflows: WorkflowsConfig,
    config_path_used: Option<String>,
    http_addr: Option<String>,
    http_token: Option<String>,
    allow_unauthenticated_http: bool,
    profile: ToolProfile,
) -> Result<()> {
    // Ensure directories exist
    config.ensure_db_dir()?;
    config.ensure_media_dir()?;
    config.ensure_log_dir()?;

    // Derive states and phases config from workflows
    let states_config: StatesConfig = (&workflows).into();
    let phases_config: PhasesConfig = (&workflows).into();

    // Validate configuration
    states_config.validate()?;
    config.dependencies.validate()?;

    // Wrap in Arc
    let prompts = Arc::new(prompts);
    let workflows = Arc::new(workflows);
    task_graph_mcp::gates::set_live_workflows(Arc::clone(&workflows));
    let states_config = Arc::new(states_config);
    let phases_config = Arc::new(phases_config);

    info!(
        "Starting Task Graph MCP Server v{}",
        env!("CARGO_PKG_VERSION")
    );
    info!("Database: {:?}", config.server.db_path);
    info!("Media dir: {:?}", config.server.media_dir);
    info!("Log dir: {:?}", config.server.log_dir);
    info!("UI mode: {:?}", config.server.ui.mode);
    if config.server.ui.mode == UiMode::Web {
        info!("UI port: {}", config.server.ui.port);
    }

    // Open database
    let db = Database::open(&config.server.db_path)?;

    // Cleanup stale workers from previous sessions that may have crashed
    let disconnect_status = states_config.disconnect_state.clone();
    match db.cleanup_stale_workers(task_graph_mcp::types::SEAT_DROP_AFTER_S, &disconnect_status) {
        Ok(summary) if summary.workers_evicted > 0 => {
            info!(
                "Startup cleanup: evicted {} stale worker(s): {} (released {} task(s), {} file(s))",
                summary.workers_evicted,
                summary.evicted_worker_ids.join(", "),
                summary.tasks_released,
                summary.files_released
            );
        }
        Ok(_) => {
            debug!("Startup cleanup: no stale workers found");
        }
        Err(e) => {
            warn!("Startup cleanup failed: {}", e);
        }
    }

    let db = Arc::new(db);

    info!("Database initialized successfully");

    // Create server paths for connect response
    let server_paths = Arc::new(ServerPaths {
        db_path: config.server.db_path.clone(),
        media_dir: config.server.media_dir.clone(),
        log_dir: config.server.log_dir.clone(),
        config_path: config_path_used.map(std::path::PathBuf::from),
    });

    // Create server handler -- build consolidated AppConfig
    let deps_config = Arc::new(config.dependencies.clone());
    let auto_advance = Arc::new(config.auto_advance.clone());
    let attachments_config = Arc::new(config.attachments.clone());
    let mut tags_config = config.tags.clone();
    tags_config.register_workflow_tags(&workflows.all_role_tags());
    let tags_config = Arc::new(tags_config);
    let ids_config = Arc::new(config.ids.clone());
    let feedback_config = Arc::new(config.feedback.clone());

    let app_config = AppConfig::new(
        Arc::clone(&states_config),
        Arc::clone(&phases_config),
        deps_config,
        auto_advance,
        attachments_config,
        tags_config,
        ids_config,
        Arc::clone(&workflows),
        feedback_config,
    );

    // Create path mapper from config
    let path_mapper = Arc::new(
        task_graph_mcp::paths::PathMapper::from_config(&config.paths, Some(&config))
            .map_err(|e| anyhow::anyhow!("Failed to create path mapper from config: {}", e))?,
    );

    // Create level filter for unified logging (defaults to Debug - logs everything)
    let level_filter = Arc::new(LogLevelFilter::default());

    let is_http = http_addr.is_some();

    let server = TaskGraphServer::new(
        Arc::clone(&db),
        config.server.media_dir.clone(),
        config.server.skills_dir.clone(),
        Arc::clone(&server_paths),
        prompts,
        app_config,
        config.server.default_format,
        config.server.default_page_size,
        Arc::clone(&path_mapper),
        level_filter,
        profile,
        is_http,
    );

    // Build the reload context with immutable state needed for config hot-reload
    let reload_ctx = ReloadContext {
        db: Arc::clone(&db),
        media_dir: config.server.media_dir.clone(),
        skills_dir: config.server.skills_dir.clone(),
        server_paths: Arc::clone(&server_paths),
        path_mapper,
        default_format: config.server.default_format,
        default_page_size: config.server.default_page_size,
        is_http,
    };

    // Start config file watcher for hot-reload
    start_config_file_watcher(&server, reload_ctx, &config);

    // Start the HTTP dashboard server only when UI mode is explicitly set to Web.
    // When mode is "none", skip the dashboard entirely (bug fix: dashboard was
    // previously starting regardless of the ui.mode config setting).
    let _dashboard_handle = match config.server.ui.mode {
        UiMode::Web => {
            info!("Starting web dashboard on port {}", config.server.ui.port);
            Some(dashboard::start_server_with_retry(
                Arc::clone(&db),
                &config.server.ui,
                Arc::clone(&states_config),
            ))
        }
        UiMode::None => {
            info!("Web dashboard disabled (ui.mode = \"none\")");
            None
        }
    };

    if let Some(addr_str) = http_addr {
        let addr: std::net::SocketAddr = addr_str.parse().map_err(|e| {
            anyhow::anyhow!(
                "Invalid --http address '{}' (expected HOST:PORT, e.g. 127.0.0.1:31995): {}",
                addr_str,
                e
            )
        })?;
        run_http_server(server, addr, http_token, allow_unauthenticated_http).await?;
    } else {
        // Run the stdio server
        info!("Server ready, listening on stdio");
        let transport = stdio();
        let service = server.serve(transport).await?;
        service.waiting().await?;
    }

    Ok(())
}

/// Constant-time string equality for bearer token checks.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    ab.iter()
        .zip(bb.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Optional bearer-token auth middleware for `/mcp`.
async fn require_bearer_token(
    State(expected): State<Arc<String>>,
    req: Request,
    next: Next,
) -> Response {
    let authorized = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|tok| constant_time_eq(tok, &expected));

    if authorized {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, "Unauthorized").into_response()
    }
}

/// Map `rmcp`'s `401 Unauthorized` for an unknown/expired `mcp-session-id` on `/mcp*`
/// to `404 Not Found` (per the MCP Streamable HTTP spec) so clients auto-reinitialize
/// after a server restart instead of triggering OAuth Dynamic Client Registration.
/// Must run inside `require_bearer_token` so missing/invalid bearer tokens still get `401`.
async fn remap_stale_mcp_session_401(req: Request, next: Next) -> Response {
    let has_session_id = req.headers().contains_key("mcp-session-id");
    let mut resp = next.run(req).await;
    if has_session_id && resp.status() == StatusCode::UNAUTHORIZED {
        *resp.status_mut() = StatusCode::NOT_FOUND;
    }
    resp
}

/// Query parameters for `GET /api/wait` (lightweight HTTP long-poll for background-task waiters).
#[derive(Debug, serde::Deserialize)]
struct WaitQuery {
    since_id: Option<i64>,
    since_directive_id: Option<i64>,
    since_worker_event_id: Option<i64>,
    timeout_s: Option<i64>,
    /// Comma-separated statuses (e.g. `completed,failed,consult` or `*`).
    states: Option<String>,
    /// Comma-separated task IDs.
    task_ids: Option<String>,
    /// Comma-separated worker IDs.
    worker_ids: Option<String>,
    /// Optional caller seat ID; when set, `notice` events are delivered only when addressed to this seat.
    seat: Option<String>,
    /// Only this project's seats ( named <project> or ending -<project> ) ( P1 ).
    project: Option<String>,
    /// Optional worker ID of the caller itself; refreshes `last_heartbeat` while parked.
    heartbeat_worker: Option<String>,
    include_stale: Option<bool>,
    include_directives: Option<bool>,
    include_handoffs: Option<bool>,
    include_joins: Option<bool>,
    stale_timeout_s: Option<i64>,
    include_phases: Option<bool>,
    limit: Option<i64>,
}

fn split_csv(raw: Option<String>) -> Option<Vec<String>> {
    raw.map(|s| {
        s.split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
    })
    .filter(|v| !v.is_empty())
}

async fn api_wait_handler(
    State(server): State<TaskGraphServer>,
    Query(q): Query<WaitQuery>,
) -> Response {
    let handler = server.tool_handler.load();
    let mut args = serde_json::Map::new();
    if let Some(v) = q.since_id {
        args.insert("since_id".into(), json!(v));
    }
    if let Some(v) = q.since_directive_id {
        args.insert("since_directive_id".into(), json!(v));
    }
    if let Some(v) = q.since_worker_event_id {
        args.insert("since_worker_event_id".into(), json!(v));
    }
    if let Some(v) = q.timeout_s {
        args.insert("timeout_s".into(), json!(v));
    }
    if let Some(v) = split_csv(q.states) {
        args.insert("states".into(), json!(v));
    }
    if let Some(v) = split_csv(q.task_ids) {
        args.insert("task_ids".into(), json!(v));
    }
    if let Some(v) = split_csv(q.worker_ids) {
        args.insert("worker_ids".into(), json!(v));
    }
    if let Some(v) = q.seat {
        args.insert("seat".into(), json!(v));
    }
    if let Some(v) = q.project {
        args.insert("project".into(), json!(v));
    }
    if let Some(v) = q.heartbeat_worker {
        args.insert("heartbeat_worker".into(), json!(v));
    }
    if let Some(v) = q.include_stale {
        args.insert("include_stale".into(), json!(v));
    }
    if let Some(v) = q.include_directives {
        args.insert("include_directives".into(), json!(v));
    }
    if let Some(v) = q.include_handoffs {
        args.insert("include_handoffs".into(), json!(v));
    }
    if let Some(v) = q.include_joins {
        args.insert("include_joins".into(), json!(v));
    }
    if let Some(v) = q.stale_timeout_s {
        args.insert("stale_timeout_s".into(), json!(v));
    }
    if let Some(v) = q.include_phases {
        args.insert("include_phases".into(), json!(v));
    }
    if let Some(v) = q.limit {
        args.insert("limit".into(), json!(v));
    }

    let mut opts = event_tools::WaitOptions::from_args(
        &Value::Object(args),
        handler.config.states.disconnect_state.clone(),
    );
    match first_wait(&server, &mut opts).await {
        Ok(Some(told)) => return Json(told).into_response(),
        Ok(None) => {}
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    }
    match event_tools::wait_for_events_cancellable(
        Arc::clone(&handler.db),
        Arc::clone(&server.event_notify),
        Some(server.shutdown_token.clone()),
        opts,
    )
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// A seat's first wait has no cursor and starts from now, so a task dealt before it was never told: the seat stood
/// idle with the task assigned to it ( neon8-linux-invalid, 2026-12-25 ). It is told here. The cursors are read before
/// the task, so a deal in between is told twice at worst, never lost.
async fn first_wait(
    server: &TaskGraphServer,
    opts: &mut event_tools::WaitOptions,
) -> Result<Option<Value>> {
    let Some(seat) = opts
        .heartbeat_worker
        .clone()
        .filter(|_| opts.since_id.is_none())
    else {
        return Ok(None);
    };
    let handler = server.tool_handler.load_full();
    let mut now = opts.clone();
    now.timeout_s = 0;
    let mut told = event_tools::wait_for_events_cancellable(
        Arc::clone(&handler.db),
        Arc::clone(&server.event_notify),
        None,
        now,
    )
    .await?;
    let dealt = tokio::task::spawn_blocking(move || {
        handler
            .db
            .next_dealt_task(&seat, &handler.config.states, &handler.config.deps)
    })
    .await??;
    if let Some((id, title)) = dealt
        && let Some(events) = told["events"].as_array_mut()
    {
        events.push(json!(format!(
            "[dealt] {id} \"{title}\" was dealt to you before this wait began: call my_task and start"
        )));
        told["timed_out"] = json!(false);
    }
    if told["events"].as_array().is_some_and(|e| !e.is_empty()) {
        return Ok(Some(told));
    }
    opts.since_id = told["cursor"].as_i64();
    opts.since_directive_id = told["directive_cursor"].as_i64();
    opts.since_worker_event_id = told["worker_event_cursor"].as_i64();
    Ok(None)
}

#[derive(Debug, serde::Deserialize)]
struct DirectivesQuery {
    target: Option<String>,
    pool: Option<String>,
    include_inactive: Option<bool>,
}

async fn api_list_directives(
    State(server): State<TaskGraphServer>,
    Query(q): Query<DirectivesQuery>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let include_inactive = q.include_inactive.unwrap_or(false);
    let res = tokio::task::spawn_blocking(move || {
        db.list_directives(q.target.as_deref(), q.pool.as_deref(), include_inactive)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok(list) => Json(json!({ "directives": list })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_set_directive(
    State(server): State<TaskGraphServer>,
    Json(input): Json<DirectiveInput>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || db.set_directive(&input))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
    match res {
        Ok(Some(d)) => {
            server.broadcast_mutations(&[MutationKind::AgentChanged], "http_set_directive");
            Json(json!({ "ok": true, "directive": d })).into_response()
        }
        Ok(None) => {
            server.broadcast_mutations(&[MutationKind::AgentChanged], "http_clear_directive");
            Json(json!({ "ok": true, "cleared": true })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum SyncDirectivesPayload {
    /// Bare JSON array of directives.
    List(Vec<DirectiveInput>),
    /// The quota poller's full `status.json` (or `{ "directives": [...] }`).
    Envelope { directives: Vec<DirectiveInput> },
}

async fn api_sync_directives(
    State(server): State<TaskGraphServer>,
    Json(payload): Json<SyncDirectivesPayload>,
) -> Response {
    let desired = match payload {
        SyncDirectivesPayload::List(v) => v,
        SyncDirectivesPayload::Envelope { directives } => directives,
    };
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || db.sync_directives(&desired))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
    match res {
        Ok(changed) => {
            if changed > 0 {
                server.broadcast_mutations(&[MutationKind::AgentChanged], "http_sync_directives");
            }
            Json(json!({ "ok": true, "changed": changed })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum WorkerProfilesPayload {
    List(Vec<task_graph_mcp::db::agents::WorkerProfileInput>),
    Envelope {
        profiles: Vec<task_graph_mcp::db::agents::WorkerProfileInput>,
        /// Tell a seat's coordinator when its context is this full; left out or 0: tell nobody.
        #[serde(default)]
        context_warn_pct: i64,
        /// What each Claude session spent in the last two hours ( `db::task_runs` ).
        #[serde(default)]
        token_use: Vec<task_graph_mcp::db::task_runs::TokenUse>,
    },
}

/// `POST /api/workers/profiles`: the quota poller's model, effort and context for each seat it sees; tells a seat's
/// coordinator when its context has become `context_warn_pct` full.
/// Updates seats that exist; reports, never creates, the rest.
async fn api_sync_worker_profiles(
    State(server): State<TaskGraphServer>,
    Json(payload): Json<WorkerProfilesPayload>,
) -> Response {
    let (profiles, warn_pct, token_use) = match payload {
        WorkerProfilesPayload::List(v) => (v, 0, Vec::new()),
        WorkerProfilesPayload::Envelope {
            profiles,
            context_warn_pct,
            token_use,
        } => (profiles, context_warn_pct, token_use),
    };
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || {
        let synced = db.sync_worker_profiles(&profiles)?;
        if !token_use.is_empty() {
            db.note_token_use(&token_use, task_graph_mcp::db::now_ms())?;
        }
        Ok((synced, db.warn_full_contexts(warn_pct)?))
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok((result, told)) => {
            if !result.updated.is_empty() || !told.is_empty() {
                server.broadcast_mutations(&[MutationKind::AgentChanged], "http_worker_profiles");
            }
            Json(json!({ "ok": true, "context_warned": told, "updated": result.updated, "unchanged": result.unchanged, "unknown": result.unknown }))
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct NoticePayload {
    /// Worker IDs, or "coordinators" for every seat tagged coordinator.
    to: Vec<String>,
    /// Worker IDs to exclude from delivery after expanding and deduplicating `to`.
    #[serde(default)]
    except: Vec<String>,
    from: String,
    text: String,
    /// Hold the notice for a seat that holds a task ( working or assigned ) until it is idle ( H1 ).
    #[serde(default)]
    hold: bool,
    /// Send it later ( N1 ): HH:MM ( local, next occurrence ), YYYY-MM-DD HH:MM ( local ), RFC 3339 or +N m/h.
    #[serde(default)]
    at: Option<String>,
    /// With `at`: "daily" posts it every day at that local time.
    #[serde(default)]
    repeat: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ScheduledListQuery {
    #[serde(default)]
    all: bool,
}

/// `GET /api/notices/scheduled`: notices still to go out, soonest first ( `?all=true`: sent and cancelled too ).
async fn api_list_scheduled_notices(
    State(server): State<TaskGraphServer>,
    Query(q): Query<ScheduledListQuery>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    match tokio::task::spawn_blocking(move || db.list_scheduled_notices(q.all)).await {
        Ok(Ok(rows)) => Json(json!({ "notices": rows, "count": rows.len() })).into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `DELETE /api/notices/scheduled/{id}`: cancel a notice still to go out.
async fn api_cancel_scheduled_notice(
    State(server): State<TaskGraphServer>,
    Path(id): Path<i64>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    match tokio::task::spawn_blocking(move || db.cancel_scheduled_notice(id)).await {
        Ok(Ok(n)) => Json(json!({ "ok": true, "cancelled": n })).into_response(),
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Run a CPU-reservation call off the async threads: its JSON, or 400 with the reason.
async fn cpu_call<F>(server: &TaskGraphServer, f: F) -> Response
where
    F: FnOnce(&Database) -> Result<Value> + Send + 'static,
{
    let db = Arc::clone(&server.tool_handler.load().db);
    match tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r)
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `GET /api/cpus`: each machine's CPUs, and every reservation held or waiting ( task-CPU-RESERVE ).
async fn api_list_cpus(State(server): State<TaskGraphServer>) -> Response {
    cpu_call(&server, |db| {
        Ok(json!({ "machines": db.cpu_layouts()?, "reservations": db.open_cpu_reservations(None)? }))
    })
    .await
}

/// `POST /api/cpus/layout`: a machine's CPUs, sent by its first `tg-cpus`.
async fn api_set_cpu_layout(
    State(server): State<TaskGraphServer>,
    Json(l): Json<task_graph_mcp::db::cpus::CpuLayout>,
) -> Response {
    cpu_call(&server, move |db| {
        Ok(json!({ "layout": db.set_cpu_layout(&l)? }))
    })
    .await
}

#[derive(serde::Deserialize)]
struct CpuReservePayload {
    machine: String,
    worker_id: String,
    #[serde(default)]
    task: Option<String>,
    kind: String,
    min: u32,
    max: u32,
    #[serde(default)]
    note: Option<String>,
    /// The asker is no seat: `worker_id` is the job's own name.
    #[serde(default)]
    job: bool,
}

#[derive(serde::Deserialize)]
struct MachineStatsPayload {
    machine: String,
    stats: serde_json::Value,
}

static HEAT_WATCH: std::sync::LazyLock<std::sync::Mutex<task_graph_mcp::heat::HeatWatch>> =
    std::sync::LazyLock::new(|| {
        let limits = std::env::var("TG_HEAT_ALERT").unwrap_or_default();
        std::sync::Mutex::new(task_graph_mcp::heat::HeatWatch::new(&limits))
    });

/// Tell the coordinators of who works on the machine; with none to tell, the supervisor's phone.
fn tell_of_heat(db: &Database, machine: &str, text: &str) {
    use task_graph_mcp::remote_links as rl;
    let told = task_graph_mcp::heat::tell(db, machine, text).unwrap_or_else(|e| {
        warn!("Heat: {:#}", e);
        Vec::new()
    });
    warn!("{} ( told: {} )", text, told.join(", "));
    if told.is_empty()
        && let Some(url) = rl::ntfy_url_for_others()
    {
        let page = std::env::var("TG_DASHBOARD_URL")
            .ok()
            .map(|b| format!("{}/machines", b.trim_end_matches('/')));
        let body = "No coordinator has a seat there. Tap to see it on the Machines page.";
        rl::send_ntfy(&url, text, body, page.as_deref());
    }
}

/// Once a minute: whether a watched machine which is in use still sends its temperature.
fn spawn_silent_heat_watch(server: &TaskGraphServer) {
    let server = server.clone();
    tokio::spawn(async move {
        // After a start each machine has the time to send one.
        let start = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut tick = tokio::time::interval_at(start, std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = server.shutdown_token.cancelled() => break,
                _ = tick.tick() => {}
            }
            let db = Arc::clone(&server.tool_handler.load().db);
            let done = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                use task_graph_mcp::heat;
                let machines = HEAT_WATCH.lock().map(|w| w.machines()).unwrap_or_default();
                for m in machines {
                    let in_use = !heat::holders(&db, &m)?.is_empty();
                    let last = heat::last_temperature(&db, &m)?;
                    let now = task_graph_mcp::db::now_ms();
                    let text =
                        (HEAT_WATCH.lock().ok()).and_then(|mut w| w.silent(&m, last, in_use, now));
                    if let Some(text) = text {
                        tell_of_heat(&db, &m, &text);
                    }
                }
                Ok(())
            })
            .await;
            if let Ok(Err(e)) = done {
                warn!("Heat: {:#}", e);
            }
        }
    });
}

/// `POST /api/machines/stats`: a machine's load, memory and disks, sent by the `tg-cpus` that runs there.
async fn api_set_machine_stats(
    State(server): State<TaskGraphServer>,
    Json(p): Json<MachineStatsPayload>,
) -> Response {
    let now = task_graph_mcp::db::now_ms();
    let hot = HEAT_WATCH
        .lock()
        .ok()
        .and_then(|mut w| w.take(&p.machine, &p.stats, now));
    if let Some(text) = hot {
        let db = Arc::clone(&server.tool_handler.load().db);
        let machine = p.machine.clone();
        tokio::task::spawn_blocking(move || tell_of_heat(&db, &machine, &text));
    }
    cpu_call(&server, move |db| {
        db.set_machine_stats(&p.machine, &p.stats, now)?;
        Ok(json!({ "ok": true }))
    })
    .await
}

/// Once a minute: who works on what, and what the finished tasks took of their pools ( `db::task_runs` ).
fn spawn_task_run_watch(server: &TaskGraphServer) {
    let server = server.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = server.shutdown_token.cancelled() => break,
                _ = tick.tick() => {}
            }
            let db = Arc::clone(&server.tool_handler.load().db);
            let done = tokio::task::spawn_blocking(move || {
                let dir = task_graph_mcp::dashboard::quota_dir();
                let Ok(last) = std::fs::read_to_string(dir.join("last.json")) else {
                    return Ok(()); // no quota poller here
                };
                let sessions = task_graph_mcp::db::task_runs::seen_sessions(
                    &serde_json::from_str(&last).unwrap_or_default(),
                );
                let history =
                    || std::fs::read_to_string(dir.join("history.jsonl")).unwrap_or_default();
                db.note_task_runs(&sessions, history, task_graph_mcp::db::now_ms())
            })
            .await;
            if let Ok(Err(e)) = done {
                warn!("Task runs: {:#}", e);
            }
        }
    });
}

/// Once a minute: tell a coordinator of its seat that holds a task and has stopped ( `deaf::IdleWatch` ).
fn spawn_idle_watch(server: &TaskGraphServer) {
    use task_graph_mcp::{deaf, remote_links::seat_project};
    let server = server.clone();
    tokio::spawn(async move {
        let watch = Arc::new(std::sync::Mutex::new(deaf::IdleWatch::default()));
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = server.shutdown_token.cancelled() => break,
                _ = tick.tick() => {}
            }
            let db = Arc::clone(&server.tool_handler.load().db);
            let watch = Arc::clone(&watch);
            let done = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let last = task_graph_mcp::dashboard::quota_dir().join("last.json");
                let Ok(last) = std::fs::read_to_string(last) else {
                    return Ok(()); // no quota poller here
                };
                let last: serde_json::Value = serde_json::from_str(&last).unwrap_or_default();
                let read_at = last["updated_at_s"].as_i64().unwrap_or(0) * 1000;
                let mut active = std::collections::HashMap::new();
                for s in task_graph_mcp::db::task_runs::seen_sessions(&last) {
                    let at = active.entry(s.name).or_insert(s.last_at);
                    *at = s.last_at.max(*at);
                }
                let now = task_graph_mcp::db::now_ms();
                db.watch_groups(&active, read_at, now)?;
                // One who waits for another of its group does not stand idle: the group does, or nobody in it.
                for g in db.groups(true)? {
                    if let Some(at) = g.seats().filter_map(|s| active.get(s)).max().copied() {
                        active.extend(g.seats().map(|s| (s.to_string(), at)));
                    }
                }
                let told = match watch.lock() {
                    Ok(mut w) => w.check(&db.seats_at_work()?, &active, read_at, now),
                    Err(_) => return Ok(()),
                };
                for (seat, task, at) in told {
                    let text = format!(
                        "{seat} holds {task} and has done nothing for {} minutes. tg-cpus runs nothing for it, it has asked nothing: look at \
                         its window: it may have finished and be unable to report. Tools gone: type /mcp reconnect task-graph there.",
                        (now - at) / 60_000
                    );
                    let to = format!("coordinators:{}", seat_project(&seat));
                    db.post_notice(&[to], &[], "idle-watch", &text)?;
                }
                Ok(())
            })
            .await;
            if let Ok(Err(e)) = done {
                warn!("Idle seats: {:#}", e);
            }
        }
    });
}

/// Once a minute: tell the supervisor's phone of a coordinator whose wait has stopped ( `deaf` ).
fn spawn_deaf_watch(server: &TaskGraphServer) {
    use task_graph_mcp::{deaf, remote_links as rl};
    let Some(url) = rl::ntfy_url() else {
        return;
    };
    let server = server.clone();
    tokio::spawn(async move {
        let watch = Arc::new(std::sync::Mutex::new(deaf::DeafWatch::default()));
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = server.shutdown_token.cancelled() => break,
                _ = tick.tick() => {}
            }
            let db = Arc::clone(&server.tool_handler.load().db);
            let (watch, url) = (Arc::clone(&watch), url.clone());
            let done = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let seats = db.coordinator_heartbeats()?;
                let last = task_graph_mcp::dashboard::quota_dir().join("last.json");
                let last = std::fs::read_to_string(last).unwrap_or_default();
                let mut active = std::collections::HashMap::new();
                for s in task_graph_mcp::db::task_runs::seen_sessions(
                    &serde_json::from_str(&last).unwrap_or_default(),
                ) {
                    let at = active.entry(s.name).or_insert(s.last_at);
                    *at = s.last_at.max(*at);
                }
                let now = task_graph_mcp::db::now_ms();
                let told = match watch.lock() {
                    Ok(mut w) => w.check(&seats, &active, now),
                    Err(_) => return Ok(()),
                };
                if told.is_empty() {
                    return Ok(());
                }
                let links = rl::phone_links(&db);
                for (seat, heard) in told {
                    let link = links.get(&seat).map(|l| l.as_str());
                    let (title, body) = deaf::notice(&seat, heard, now, link.is_some());
                    let sent = rl::send_ntfy(&url, &title, &body, link);
                    warn!("{} ( phone told: {} )", title, sent);
                }
                Ok(())
            })
            .await;
            if let Ok(Err(e)) = done {
                warn!("Deaf coordinators: {:#}", e);
            }
        }
    });
}

/// Ask the machines of TG_STATS_COMMANDS for their stats once a minute, until the server shuts down.
fn spawn_stats_watch(server: &TaskGraphServer) {
    let raw = std::env::var("TG_STATS_COMMANDS").unwrap_or_default();
    for (host, command) in task_graph_mcp::heat::stats_commands(&raw) {
        let shutdown = server.shutdown_token.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut answered = true;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tick.tick() => {}
                }
                let (h, c) = (host.clone(), command.clone());
                let ok = tokio::task::spawn_blocking(move || {
                    task_graph_mcp::heat::ask_for_stats(&h, &c)
                })
                .await
                .unwrap_or(false);
                if ok != answered {
                    warn!(
                        "Stats of {}: {}",
                        host,
                        if ok { "back" } else { "no answer" }
                    );
                }
                answered = ok;
            }
        });
    }
}

/// `POST /api/cpus`: ask for CPUs. The answer is `held` with its CPUs, or `waiting`.
async fn api_reserve_cpus(
    State(server): State<TaskGraphServer>,
    Json(p): Json<CpuReservePayload>,
) -> Response {
    cpu_call(&server, move |db| {
        let r = db.reserve_cpus(&task_graph_mcp::db::cpus::ReserveInput {
            machine: p.machine,
            worker_id: p.worker_id,
            task_id: p.task,
            kind: p.kind,
            min: p.min,
            max: p.max,
            note: p.note,
            job: p.job,
        })?;
        Ok(json!({ "reservation": r }))
    })
    .await
}

#[derive(serde::Deserialize)]
struct CpuWordPayload {
    worker_id: String,
    /// poll ( alive; `busy` says what the command uses ), keep ( still using them ) or release.
    action: String,
    #[serde(default)]
    busy: Option<f64>,
}

/// `POST /api/cpus/{id}`: a word on one reservation from the seat that holds it.
async fn api_cpu_word(
    State(server): State<TaskGraphServer>,
    Path(id): Path<i64>,
    Json(p): Json<CpuWordPayload>,
) -> Response {
    use task_graph_mcp::db::cpus::IdleStep;
    let notify = server.clone();
    cpu_call(&server, move |db| {
        let r = match p.action.as_str() {
            "poll" => {
                let _ = db.touch_worker_heartbeat(&p.worker_id); // a seat whose build runs is alive
                let (r, step) =
                    db.poll_cpus(id, &p.worker_id, p.busy, task_graph_mcp::db::now_ms())?;
                let text = match step {
                    IdleStep::Nothing => None,
                    IdleStep::Ask => Some(format!(
                        "Your command on {} holds {} CPUs, has used almost none for 6 minutes, and another seat waits for them ( CPU reservation {} ). Still need them: run `tg-cpus keep {}`. Hung: stop it. With no answer in 3 minutes, and still idle, they go to the other seat.",
                        r.machine, r.cpus.len(), id, id
                    )),
                    IdleStep::Reclaimed => Some(format!(
                        "CPU reservation {} on {} was taken back: idle, and no answer. Look whether that command hangs.",
                        id, r.machine
                    )),
                };
                if let Some(text) = text.filter(|_| !r.job) {
                    db.post_notice(std::slice::from_ref(&p.worker_id), &[], "task-graph", &text)?;
                    notify.broadcast_mutations(&[MutationKind::AgentChanged], "cpu_notice");
                }
                r
            }
            "keep" => db.keep_cpus(id, &p.worker_id)?,
            "release" => db.release_cpus(id, &p.worker_id)?,
            other => anyhow::bail!("action is poll, keep or release, not '{}'", other),
        };
        Ok(json!({ "reservation": r }))
    })
    .await
}

/// How often the scheduler looks for scheduled notices that are due ( N1 ).
const NOTICE_SCHEDULER_TICK: std::time::Duration = std::time::Duration::from_secs(10);

/// Post scheduled notices as they fall due ( N1 ), until the server shuts down.
fn spawn_notice_scheduler(server: TaskGraphServer) {
    let shutdown = server.shutdown_token.clone();
    let ntfy_url = task_graph_mcp::remote_links::ntfy_url_for_others();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(NOTICE_SCHEDULER_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            let db = Arc::clone(&server.tool_handler.load().db);
            let res = tokio::task::spawn_blocking(move || {
                db.fire_due_notices(task_graph_mcp::db::now_ms())
            })
            .await;
            match res {
                Ok(Ok(fired)) if !fired.is_empty() => {
                    for f in &fired {
                        info!(
                            "Scheduled notice {} sent to [{}], held for [{}]{}",
                            f.id,
                            f.sent_to.join(", "),
                            f.held_for.join(", "),
                            if f.late { " ( late )" } else { "" }
                        );
                        if !f.absent.is_empty() {
                            report_held_scheduled(&server, ntfy_url.as_deref(), f).await;
                        }
                    }
                    server.broadcast_mutations(&[MutationKind::AgentChanged], "scheduled_notice");
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!("Scheduled notices: {}", e),
                Err(e) => warn!("Scheduled notices task: {}", e),
            }
        }
    });
}

/// A scheduled notice fell due while a seat it was for was not connected, so it is held for that seat's next
/// connect ( David, 2026-12-19 ): tell whoever scheduled it, by notice, and the owner by ntfy when that seat is not
/// connected either ( or the notice came from no seat ).
async fn report_held_scheduled(
    server: &TaskGraphServer,
    ntfy_url: Option<&str>,
    f: &task_graph_mcp::db::scheduled_notices::FiredNotice,
) {
    let who = f.absent.join(", ");
    let text = format!(
        "Scheduled notice #{} was HELD: {} not connected when it fell due; it goes out at their next connect",
        f.id, who
    );
    let db = Arc::clone(&server.tool_handler.load().db);
    let from = f.from.clone();
    let t = text.clone();
    let sender_absent = tokio::task::spawn_blocking(move || {
        if from.is_empty() || from == "server" {
            return true;
        }
        match db.post_notice_held(&[from.clone()], &[], "server", &t, false) {
            Ok((sent, _)) => sent.is_empty(),
            Err(_) => true,
        }
    })
    .await
    .unwrap_or(true);
    if sender_absent && let Some(url) = ntfy_url {
        let (url, text, title) = (
            url.to_string(),
            text,
            format!("Held: scheduled notice #{}", f.id),
        );
        let _ = tokio::task::spawn_blocking(move || {
            task_graph_mcp::remote_links::send_ntfy(&url, &title, &text, None);
        })
        .await;
    }
}

/// How often the seats' screens are read for a question nobody has answered ( task-SEAT-QUESTION-1 ).
const QUESTION_WATCH_TICK: std::time::Duration = std::time::Duration::from_secs(20);

/// The same for the machines of TG_SEAT_HOSTS, each asked by ssh.
const REMOTE_QUESTION_WATCH_TICK: std::time::Duration = std::time::Duration::from_secs(45);

/// Watch the seats' tmux screens, on this machine and those of TG_SEAT_HOSTS, for a client's question ( a permission
/// prompt, a multiple-choice question ): tell the seat's coordinators by notice and the owner by ntfy
/// ( `TASK_GRAPH_NTFY_URL` ), with the seat's link, once a question ( task-SEAT-QUESTION-1 ).
fn spawn_question_watch(server: TaskGraphServer) {
    use task_graph_mcp::remote_links as rl;
    if rl::ntfy_url().is_none() {
        info!("Question watch: TASK_GRAPH_NTFY_URL not set, coordinators only");
    }
    let here = std::env::var("TG_MACHINE").unwrap_or_else(|_| "the server's machine".into());
    watch_questions(server.clone(), here, QUESTION_WATCH_TICK, || {
        Some(rl::local_look())
    });
    for (machine, host) in rl::seat_hosts() {
        watch_questions(
            server.clone(),
            machine,
            REMOTE_QUESTION_WATCH_TICK,
            move || rl::remote_look(&host),
        );
    }
}

/// One machine's watch, on its own: a machine that does not answer ( `read` gives None ) holds up no other, and its
/// questions already told are not told again when it is back.
fn watch_questions(
    server: TaskGraphServer,
    machine: String,
    every: std::time::Duration,
    read: impl Fn() -> Option<task_graph_mcp::remote_links::Look> + Send + Sync + 'static,
) {
    use task_graph_mcp::remote_links as rl;
    let shutdown = server.shutdown_token.clone();
    let ntfy_url = rl::ntfy_url();
    let read = Arc::new(read);
    // ( the questions at the look before, those told ).
    let seen = Arc::new(std::sync::Mutex::new((
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
    )));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            let db = Arc::clone(&server.tool_handler.load().db);
            let machine = machine.clone();
            let (read, seen, ntfy_url) = (Arc::clone(&read), Arc::clone(&seen), ntfy_url.clone());
            let res = tokio::task::spawn_blocking(move || {
                let Some(rl::Look {
                    prompts,
                    claude_links,
                    seen: mut links_seen,
                }) = read()
                else {
                    return Default::default();
                };
                // Our page shows registered seats only.
                links_seen
                    .panes
                    .retain(|s| matches!(db.get_worker(s), Ok(Some(_))));
                rl::note_seen(&machine, links_seen);
                let changed = rl::correct_links(&db, &claude_links);
                if !changed.is_empty() {
                    info!("Links set right: {}", changed.join(", "));
                }
                let Ok(mut seen) = seen.lock() else {
                    return Default::default();
                };
                let (last, told) = &mut *seen;
                let prompts = rl::standing(last, prompts);
                let links = if prompts.is_empty() {
                    Default::default()
                } else {
                    rl::phone_links(&db)
                };
                rl::alert_new_questions(
                    &db,
                    told,
                    &prompts,
                    &links,
                    &machine,
                    rl::phone_for_coordinators_only(),
                    &|title, body, click| {
                        if let Some(u) = ntfy_url.as_deref() {
                            rl::send_ntfy(u, title, body, click);
                        }
                    },
                )
            })
            .await;
            if let Ok(a) = res
                && !a.alerted.is_empty()
            {
                for (seat, q, coords) in &a.alerted {
                    info!(
                        "Question on {}'s screen: {} ( told [{}] )",
                        seat,
                        q,
                        coords.join(", ")
                    );
                }
                server.broadcast_mutations(&[MutationKind::AgentChanged], "seat_question");
            }
        }
    });
}

/// `POST /api/notices`: one notice event per target seat, waking its wait (e.g. ai_memory changed).
async fn api_post_notice(
    State(server): State<TaskGraphServer>,
    Json(p): Json<NoticePayload>,
) -> Response {
    if p.text.trim().is_empty() || p.from.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "from and text are required" })),
        )
            .into_response();
    }
    let db = Arc::clone(&server.tool_handler.load().db);
    if let Some(at) = p.at.clone().filter(|a| !a.trim().is_empty()) {
        let res = tokio::task::spawn_blocking(move || {
            let due = task_graph_mcp::db::scheduled_notices::parse_due(
                &at,
                task_graph_mcp::db::now_ms(),
            )?;
            db.schedule_notice(
                &p.to,
                &p.except,
                p.from.trim(),
                &p.text,
                p.hold,
                due,
                p.repeat.as_deref(),
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
        return match res {
            Ok(n) => Json(json!({ "ok": true, "scheduled": n })).into_response(),
            Err(e) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response(),
        };
    }
    let res = tokio::task::spawn_blocking(move || {
        db.post_notice_held(&p.to, &p.except, p.from.trim(), &p.text, p.hold)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok((sent, held)) => {
            if !sent.is_empty() {
                server.broadcast_mutations(&[MutationKind::AgentChanged], "http_notice");
            }
            let to: Vec<&String> = sent.iter().map(|(_, w)| w).collect();
            Json(json!({ "ok": true, "sent_to": to, "held_for": held })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `GET /api/seats`: every seat, its tree, model, effort, task and that task's grade, and each project's
/// coordinator ( `Database::seats_json` ).
async fn api_list_seats(State(server): State<TaskGraphServer>) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let res = tokio::task::spawn_blocking(move || db.seats_json(now))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct WorktreesQuery {
    machine: Option<String>,
    project: Option<String>,
    free: Option<bool>,
    include_retired: Option<bool>,
}

async fn api_list_worktrees(
    State(server): State<TaskGraphServer>,
    Query(q): Query<WorktreesQuery>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || {
        db.list_worktrees_filtered(&task_graph_mcp::db::worktrees::ListWorktreesFilter {
            machine: q.machine.as_deref(),
            project: q.project.as_deref(),
            free: q.free.unwrap_or(false),
            include_retired: q.include_retired.unwrap_or(false),
        })
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok(list) => Json(json!({ "worktrees": list })).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_bind_worktree(
    State(server): State<TaskGraphServer>,
    Json(input): Json<BindWorktreeInput>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || db.bind_worktree(&input))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
    match res {
        Ok(wt) => {
            server.broadcast_mutations(&[MutationKind::AgentChanged], "http_bind_worktree");
            Json(json!({ "ok": true, "worktree": wt })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_swap_worktree(
    State(server): State<TaskGraphServer>,
    Json(input): Json<SwapWorktreeInput>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || db.swap_worktree(&input))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
    match res {
        Ok(outcome) => {
            server.broadcast_mutations(
                &[
                    MutationKind::TaskChanged,
                    MutationKind::AgentChanged,
                    MutationKind::FileMarkChanged,
                ],
                "http_swap_worktree",
            );
            let message = outcome.message();
            Json(json!({
                "ok": true,
                "state": outcome.state,
                "message": message,
                "worktree": outcome.worktree,
                "handoff": outcome.handoff
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct SelfHandoffQuery {
    worker_id: String,
}

/// `POST /api/overlays` `{ worker_id, name, yaml }`: a coordinator registers its project's overlay ( set_overlay );
/// any other seat is answered `ignored`. Called by the SessionStart hook and tg-overlay.
async fn api_set_overlay(
    State(server): State<TaskGraphServer>,
    Json(body): Json<Value>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || {
        task_graph_mcp::tools::overlays::set_overlay(&db, body)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `GET /api/overlays`: the registered overlays ( name, who registered it, when ), without their text.
async fn api_list_overlays(State(server): State<TaskGraphServer>) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    match tokio::task::spawn_blocking(move || db.registered_overlays()).await {
        Ok(Ok(list)) => Json(json!({
            "overlays": list.iter().map(|o| json!({
                "name": o.name,
                "registered_by": o.registered_by,
                "registered_at": task_graph_mcp::types::ms_to_iso(o.registered_at),
                "bytes": o.yaml.len(),
            })).collect::<Vec<_>>()
        }))
        .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// `GET /api/self-handoff?worker_id=<seat>`: is this a task-graph seat, and its pending self-handoff note
/// ( not marked taken: the seat's next connect takes it ). Read by the Claude Code SessionStart hook.
async fn api_self_handoff(
    State(server): State<TaskGraphServer>,
    Query(q): Query<SelfHandoffQuery>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let seat = q.worker_id.trim().to_string();
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let known = db.is_known_seat(&seat)?;
        let pending = if known {
            db.pending_self_handoff(&seat)?
        } else {
            None
        };
        // How long since the seat's last heartbeat: the hook wakes a reopened ( resumed ) seat that has not
        // reconnected. null when the seat has no row ( evicted, or never connected ).
        let heartbeat_age_ms = db
            .get_worker(&seat)?
            .map(|w| task_graph_mcp::db::now_ms() - w.last_heartbeat);
        Ok(json!({
            "worker_id": seat,
            "known_seat": known,
            "heartbeat_age_ms": heartbeat_age_ms,
            "pending": pending.map(|h| json!({
                "note": h.note,
                "written_at": task_graph_mcp::types::ms_to_iso(h.created_at),
                "session_id": h.session_id,
                "cwd": h.cwd,
            })),
        }))
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn api_handoff_ready(
    State(server): State<TaskGraphServer>,
    Json(input): Json<HandoffReadyInput>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let res = tokio::task::spawn_blocking(move || db.complete_worktree_handoff(&input))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
        .and_then(|r| r);
    match res {
        Ok(handoff) => {
            server.broadcast_mutations(
                &[
                    MutationKind::TaskChanged,
                    MutationKind::AgentChanged,
                    MutationKind::FileMarkChanged,
                ],
                "http_handoff_ready",
            );
            Json(json!({ "ok": true, "handoff": handoff })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, serde::Deserialize)]
struct AssumeHandoffPayload {
    worker_id: String,
}

async fn api_assume_handoff(
    State(server): State<TaskGraphServer>,
    Json(payload): Json<AssumeHandoffPayload>,
) -> Response {
    let db = Arc::clone(&server.tool_handler.load().db);
    let wid = payload.worker_id;
    let res = tokio::task::spawn_blocking(move || {
        let _ = db.ensure_worker_registered(&wid, None);
        db.assume_pending_handoff(&wid)
    })
    .await
    .map_err(|e| anyhow::anyhow!("Task join error: {}", e))
    .and_then(|r| r);
    match res {
        Ok(handoff) => {
            if handoff.is_some() {
                server.broadcast_mutations(&[MutationKind::AgentChanged], "http_assume_handoff");
            }
            Json(json!({ "ok": true, "handoff": handoff })).into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

const HTTP_SESSION_KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(3600);

fn new_expiring_session_manager() -> Arc<LocalSessionManager> {
    Arc::new(LocalSessionManager {
        sessions: Default::default(),
        session_config: SessionConfig {
            channel_capacity: SessionConfig::DEFAULT_CHANNEL_CAPACITY,
            keep_alive: Some(HTTP_SESSION_KEEP_ALIVE),
        },
    })
}

/// Well-formed `rmcp` session IDs are standard 36-char lowercase/uppercase UUIDs (`8-4-4-4-12` hex).
fn is_well_formed_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// SessionManager wrapper that revives unknown well-formed `mcp-session-id`s after a server restart
/// ( S2 ): creates the session under the same ID, completes a synthetic MCP `initialize` +
/// `notifications/initialized` handshake with the server's own protocol version, and serves the
/// request without requiring the client to re-initialize. Malformed IDs still return `false` (404).
struct RevivingSessionManager {
    inner: Arc<LocalSessionManager>,
    service_factory: Arc<dyn Fn() -> TaskGraphServer + Send + Sync>,
    route: &'static str,
    cancellation_token: tokio_util::sync::CancellationToken,
    revive_lock: tokio::sync::Mutex<()>,
}

impl RevivingSessionManager {
    fn new(
        route: &'static str,
        service_factory: impl Fn() -> TaskGraphServer + Send + Sync + 'static,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: new_expiring_session_manager(),
            service_factory: Arc::new(service_factory),
            route,
            cancellation_token,
            revive_lock: tokio::sync::Mutex::new(()),
        })
    }

    async fn revive_session(&self, id: &SessionId) -> Result<(), LocalSessionManagerError> {
        let (handle, worker) = create_local_session(id.clone(), self.inner.session_config.clone());
        let transport = WorkerTransport::spawn(worker);
        let service = (self.service_factory)();
        let protocol_version = service.get_info().protocol_version;

        let inner = Arc::clone(&self.inner);
        let sid = id.clone();
        let ct = self.cancellation_token.child_token();
        tokio::spawn(async move {
            let running = rmcp::service::serve_server_with_ct::<
                TaskGraphServer,
                WorkerTransport<LocalSessionWorker>,
                _,
                TransportAdapterIdentity,
            >(service, transport, ct)
            .await;
            match running {
                Ok(running) => {
                    let _ = running.waiting().await;
                }
                Err(e) => {
                    tracing::error!(session_id = %sid, "Revived MCP session failed: {e}");
                }
            }
            let _ = inner.close_session(&sid).await;
        });

        let init_params = InitializeRequestParams {
            meta: None,
            protocol_version,
            capabilities: ClientCapabilities::default(),
            client_info: Implementation {
                name: "revived".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                ..Default::default()
            },
        };
        let init_msg = ClientJsonRpcMessage::request(
            ClientRequest::InitializeRequest(InitializeRequest::new(init_params)),
            RequestId::Number(0),
        );
        handle.initialize(init_msg).await?;

        let inited_msg = ClientJsonRpcMessage::notification(
            ClientNotification::InitializedNotification(InitializedNotification::default()),
        );
        handle.push_message(inited_msg, None).await?;

        self.inner.sessions.write().await.insert(id.clone(), handle);
        tracing::info!(session_id = %id, route = self.route, "revived unknown MCP session");
        Ok(())
    }
}

impl SessionManager for RevivingSessionManager {
    type Error = LocalSessionManagerError;
    type Transport = WorkerTransport<LocalSessionWorker>;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        self.inner.create_session().await
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        self.inner.initialize_session(id, message).await
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        if self.inner.has_session(id).await? {
            return Ok(true);
        }
        if !is_well_formed_session_id(id) {
            return Ok(false);
        }
        let _guard = self.revive_lock.lock().await;
        if self.inner.has_session(id).await? {
            return Ok(true);
        }
        self.revive_session(id).await?;
        Ok(true)
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        self.inner.close_session(id).await
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<
        impl futures_core::Stream<Item = ServerSseMessage> + Send + Sync + 'static,
        Self::Error,
    > {
        self.inner.create_stream(id, message).await
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.inner.accept_message(id, message).await
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<
        impl futures_core::Stream<Item = ServerSseMessage> + Send + Sync + 'static,
        Self::Error,
    > {
        self.inner.create_standalone_stream(id).await
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<
        impl futures_core::Stream<Item = ServerSseMessage> + Send + Sync + 'static,
        Self::Error,
    > {
        self.inner.resume(id, last_event_id).await
    }
}

/// Build the axum router for Streamable HTTP MCP (`/mcp`, `/mcp/worker`),
/// `/api/wait`, `/api/directives`, and `/health`.
fn build_http_router(server: TaskGraphServer, http_token: Option<String>) -> Router {
    let default_profile = server.profile;
    let full_server = server.clone();
    let full_revive_server = server.clone();
    let mcp_full = StreamableHttpService::new(
        move || Ok(full_server.clone_for_session(default_profile)),
        RevivingSessionManager::new(
            "/mcp",
            move || full_revive_server.clone_for_session(default_profile),
            server.shutdown_token.child_token(),
        ),
        StreamableHttpServerConfig {
            cancellation_token: server.shutdown_token.child_token(),
            ..Default::default()
        },
    );

    let worker_server = server.clone();
    let worker_revive_server = server.clone();
    let mcp_worker = StreamableHttpService::new(
        move || Ok(worker_server.clone_for_session(ToolProfile::Worker)),
        RevivingSessionManager::new(
            "/mcp/worker",
            move || worker_revive_server.clone_for_session(ToolProfile::Worker),
            server.shutdown_token.child_token(),
        ),
        StreamableHttpServerConfig {
            cancellation_token: server.shutdown_token.child_token(),
            ..Default::default()
        },
    );

    let mcp_routes = Router::new()
        .route_service("/mcp", mcp_full)
        .route_service("/mcp/worker", mcp_worker)
        .route_layer(middleware::from_fn(remap_stale_mcp_session_401));

    let mut protected = Router::new()
        .route("/api/wait", get(api_wait_handler))
        .route(
            "/api/directives",
            get(api_list_directives).post(api_set_directive),
        )
        .route("/api/directives/sync", post(api_sync_directives))
        .route(
            "/api/worktrees",
            get(api_list_worktrees).post(api_bind_worktree),
        )
        .route("/api/seats", get(api_list_seats))
        .route("/api/worktrees/swap", post(api_swap_worktree))
        .route("/api/worktrees/handoff", post(api_handoff_ready))
        .route("/api/worktrees/assume", post(api_assume_handoff))
        .route("/api/workers/profiles", post(api_sync_worker_profiles))
        .route("/api/notices", post(api_post_notice))
        .route("/api/notices/scheduled", get(api_list_scheduled_notices))
        .route(
            "/api/notices/scheduled/{id}",
            axum::routing::delete(api_cancel_scheduled_notice),
        )
        .route("/api/cpus", get(api_list_cpus).post(api_reserve_cpus))
        .route("/api/cpus/layout", post(api_set_cpu_layout))
        .route("/api/machines/stats", post(api_set_machine_stats))
        .route("/api/cpus/{id}", post(api_cpu_word))
        .route("/api/self-handoff", get(api_self_handoff))
        .route(
            "/api/overlays",
            get(api_list_overlays).post(api_set_overlay),
        )
        .with_state(server)
        .merge(mcp_routes);

    if let Some(token) = http_token.filter(|t| !t.is_empty()) {
        protected = protected.route_layer(middleware::from_fn_with_state(
            Arc::new(token),
            require_bearer_token,
        ));
    }

    Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(protected)
}

/// Validate that non-loopback HTTP binds require bearer authentication unless explicitly overridden.
fn validate_http_bind_auth(
    addr: std::net::SocketAddr,
    auth_enabled: bool,
    allow_unauthenticated_http: bool,
) -> Result<()> {
    if !addr.ip().is_loopback() && !auth_enabled && !allow_unauthenticated_http {
        anyhow::bail!(
            "Refusing to bind Streamable HTTP server to non-loopback address '{}' without a bearer token \
             (--http-token or TASK_GRAPH_TOKEN). Bind to 127.0.0.1, set TASK_GRAPH_TOKEN, or pass \
             --allow-unauthenticated-http to override.",
            addr
        );
    }
    Ok(())
}

/// Wait for SIGINT (Ctrl+C) or SIGTERM (systemd stop/restart).
async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Run the MCP server over Streamable HTTP until SIGINT or SIGTERM.
async fn run_http_server(
    server: TaskGraphServer,
    addr: std::net::SocketAddr,
    http_token: Option<String>,
    allow_unauthenticated_http: bool,
) -> Result<()> {
    let auth_enabled = http_token.as_deref().is_some_and(|t| !t.is_empty());
    validate_http_bind_auth(addr, auth_enabled, allow_unauthenticated_http)?;

    let shutdown_token = server.shutdown_token.clone();
    let shutdown_notify = Arc::clone(&server.event_notify);
    spawn_notice_scheduler(server.clone());
    if let Err(e) = server.tool_handler.load().db.hear_cpus_afresh() {
        warn!("CPU reservations: {}", e);
    }
    spawn_question_watch(server.clone());
    spawn_stats_watch(&server);
    spawn_silent_heat_watch(&server);
    spawn_task_run_watch(&server);
    spawn_deaf_watch(&server);
    spawn_idle_watch(&server);
    let app = build_http_router(server, http_token);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;

    info!(
        "Server ready on http://{} — /mcp (full), /mcp/worker (slim), /api/wait, /api/directives, /health (auth={})",
        bound,
        if auth_enabled { "bearer" } else { "none" }
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            wait_for_shutdown_signal().await;
            info!("Shutting down HTTP MCP server");
            shutdown_token.cancel();
            shutdown_notify.notify_waiters();
        })
        .await?;

    Ok(())
}

/// Start the config file watcher and spawn a background task that listens for
/// change events and triggers a config reload.
///
/// The watcher monitors:
/// - `config.yaml` and `prompts.yaml` in the project config directory
/// - `workflow-*.yaml` files in the project config directory
/// - The skills directory for added/modified/removed skill files
///
/// If the watcher fails to start (e.g., because the directories don't exist),
/// the server continues without hot-reload and a warning is logged.
fn start_config_file_watcher(server: &TaskGraphServer, reload_ctx: ReloadContext, config: &Config) {
    // Determine the config directory to watch.
    // Prefer the project's task-graph/ directory; fall back to .task-graph/.
    let config_dir = if std::path::Path::new("task-graph").exists() {
        Some(std::path::PathBuf::from("task-graph"))
    } else if std::path::Path::new(".task-graph").exists() {
        Some(std::path::PathBuf::from(".task-graph"))
    } else {
        None
    };

    let skills_dir = if config.server.skills_dir.exists() {
        Some(config.server.skills_dir.clone())
    } else {
        None
    };

    // If there is nothing to watch, skip.
    if config_dir.is_none() && skills_dir.is_none() {
        info!("No config or skills directory found to watch; hot-reload disabled");
        return;
    }

    // Install dir: the config/ directory with built-in workflows and overlays
    let install_dir = if std::path::Path::new("config").exists() {
        Some(std::path::PathBuf::from("config"))
    } else {
        None
    };

    // User dir: ~/.task-graph (if it exists)
    let user_dir = dirs::home_dir()
        .map(|h| h.join(".task-graph"))
        .filter(|p| p.exists());

    let watch_paths = WatchPaths {
        config_dir,
        install_dir,
        user_dir,
        skills_dir,
    };

    let watcher_config = WatcherConfig::default();

    match start_config_watcher(watch_paths, watcher_config) {
        Ok(mut handle) => {
            info!("Config file watcher started for hot-reload");

            // Clone the server reference for the background task
            let server = server.clone();

            tokio::spawn(async move {
                loop {
                    match handle.wait_for_change().await {
                        Some(event) => {
                            if event.requires_reload() {
                                info!("Config change detected: {:?}", event);
                                reload_config(&server, &reload_ctx);
                            }
                        }
                        None => {
                            // Sender dropped -- watcher stopped
                            info!("Config file watcher stopped");
                            break;
                        }
                    }
                }
            });
        }
        Err(e) => {
            warn!(
                "Failed to start config file watcher: {}. \
                 Server will continue without hot-reload.",
                e
            );
        }
    }
}

/// Run the export command
fn run_export(config: &Config, args: ExportArgs) -> Result<()> {
    // Open database
    let db = Database::open(&config.server.db_path)?;

    // Build export options from CLI args
    let options = ExportOptions {
        exclude_deleted: args.exclude_deleted,
        tables: args.tables_to_export(),
    };

    // Export tables
    let export_tables = db.export_tables(&options)?;

    // Build snapshot
    let mut snapshot = Snapshot::new();

    // Convert ExportTables to Snapshot tables format
    if let Some(tasks) = export_tables.tasks {
        snapshot.tables.insert(
            "tasks".to_string(),
            tasks
                .into_iter()
                .map(|t| serde_json::to_value(t).unwrap())
                .collect(),
        );
    }
    if let Some(deps) = export_tables.dependencies {
        snapshot.tables.insert(
            "dependencies".to_string(),
            deps.into_iter()
                .map(|d| serde_json::to_value(d).unwrap())
                .collect(),
        );
    }
    if let Some(attachments) = export_tables.attachments {
        snapshot.tables.insert(
            "attachments".to_string(),
            attachments
                .into_iter()
                .map(|a| serde_json::to_value(a).unwrap())
                .collect(),
        );
    }
    if let Some(tags) = export_tables.task_tags {
        snapshot.tables.insert(
            "task_tags".to_string(),
            tags.into_iter()
                .map(|t| serde_json::to_value(t).unwrap())
                .collect(),
        );
    }
    if let Some(tags) = export_tables.task_needed_tags {
        snapshot.tables.insert(
            "task_needed_tags".to_string(),
            tags.into_iter()
                .map(|t| serde_json::to_value(t).unwrap())
                .collect(),
        );
    }
    if let Some(tags) = export_tables.task_wanted_tags {
        snapshot.tables.insert(
            "task_wanted_tags".to_string(),
            tags.into_iter()
                .map(|t| serde_json::to_value(t).unwrap())
                .collect(),
        );
    }
    if let Some(sequence) = export_tables.task_sequence {
        snapshot.tables.insert(
            "task_sequence".to_string(),
            sequence
                .into_iter()
                .map(|s| serde_json::to_value(s).unwrap())
                .collect(),
        );
    }

    // Serialize to JSON
    let json_output = snapshot.to_json_pretty()?;
    let json_bytes = json_output.as_bytes();

    // Determine if we should compress
    let should_compress = args.should_compress(Some(json_bytes.len() as u64));

    // Write output
    if let Some(ref path) = args.output {
        if should_compress {
            // Write gzipped
            use flate2::Compression;
            use flate2::write::GzEncoder;

            let file = std::fs::File::create(path)?;
            let mut encoder = GzEncoder::new(file, Compression::default());
            encoder.write_all(json_bytes)?;
            encoder.finish()?;
            eprintln!("Exported to {} (gzipped)", path.display());
        } else {
            // Write plain JSON
            std::fs::write(path, &json_output)?;
            eprintln!("Exported to {}", path.display());
        }
    } else {
        // Write to stdout
        if should_compress {
            use flate2::Compression;
            use flate2::write::GzEncoder;

            let stdout = std::io::stdout();
            let mut encoder = GzEncoder::new(stdout.lock(), Compression::default());
            encoder.write_all(json_bytes)?;
            let _ = encoder.finish()?;
        } else {
            print!("{}", json_output);
        }
    }

    Ok(())
}

/// Run the import command
fn run_import(config: &Config, args: ImportArgs) -> Result<()> {
    use task_graph_mcp::db::import::{ImportOptions, remap_snapshot};

    // Load snapshot from file
    let mut snapshot = Snapshot::from_file(&args.file)?;

    // Check schema compatibility
    if !snapshot.is_schema_compatible() {
        eprintln!(
            "Warning: Snapshot schema version {} differs from current version {}",
            snapshot.schema_version, CURRENT_SCHEMA_VERSION
        );
    }

    // Apply ID remapping if requested
    let remap_result = if args.remap_ids {
        let ids_config = config.ids.clone();
        let (remapped, id_map) = remap_snapshot(&snapshot, &ids_config)?;
        snapshot = remapped;
        eprintln!("Remapped {} task IDs to fresh IDs", id_map.len());
        Some(id_map)
    } else {
        None
    };

    // Open database
    let db = Database::open(&config.server.db_path)?;

    // Determine import options
    let mut options = if args.merge {
        ImportOptions::merge()
    } else {
        ImportOptions::replace()
    };
    if args.remap_ids {
        options.remap_ids = true;
    }
    if let Some(ref parent) = args.parent {
        options.parent_id = Some(parent.clone());
    }

    if args.dry_run {
        // Dry run - just validate and report
        let result = db.preview_import(&snapshot, &options);
        println!("Dry run results:");
        println!("  Mode: {:?}", result.mode);
        if args.remap_ids {
            println!("  ID remapping: enabled");
        }
        println!("  Database is empty: {}", result.database_is_empty);
        println!("  Would succeed: {}", result.would_succeed);
        if let Some(reason) = &result.failure_reason {
            println!("  Failure reason: {}", reason);
        }
        println!("  Would insert:");
        for (table, count) in &result.would_insert {
            println!("    {}: {}", table, count);
        }
        if !result.would_skip.is_empty() {
            println!("  Would skip:");
            for (table, count) in &result.would_skip {
                println!("    {}: {}", table, count);
            }
        }
        if !result.would_delete.is_empty() {
            println!("  Would delete:");
            for (table, count) in &result.would_delete {
                println!("    {}: {}", table, count);
            }
        }
        if !result.warnings.is_empty() {
            println!("  Warnings:");
            for warning in &result.warnings {
                println!("    - {}", warning);
            }
        }
        if let Some(ref id_map) = remap_result {
            println!("  ID remapping ({} tasks):", id_map.len());
            let mut entries: Vec<_> = id_map.iter().collect();
            entries.sort_by_key(|(old, _)| (*old).clone());
            for (old_id, new_id) in &entries {
                println!("    {} -> {}", old_id, new_id);
            }
        }
        return Ok(());
    }

    // Check if database has existing data and we're in replace mode without force
    // When remap_ids is active, the IDs are fresh so merge is the natural mode,
    // but if they chose replace mode, still check.
    if options.mode == ImportMode::Replace && !args.force && !args.remap_ids {
        let preview = db.preview_import(&snapshot, &options);
        if !preview.database_is_empty {
            anyhow::bail!(
                "Database contains existing data. Use --force to replace, or --merge to add."
            );
        }
    }

    // Perform import
    let mut result = db.import_snapshot(&snapshot, &options)?;

    // Attach the remap table to the result
    if let Some(id_map) = remap_result {
        result.id_remap = Some(id_map);
    }

    println!("Import complete:");
    println!("  Mode: {:?}", options.mode);
    if args.remap_ids {
        println!("  ID remapping: enabled");
    }
    println!("  Rows imported:");
    for (table, count) in &result.rows_imported {
        println!("    {}: {}", table, count);
    }
    if !result.rows_skipped.is_empty() {
        println!("  Rows skipped:");
        for (table, count) in &result.rows_skipped {
            println!("    {}: {}", table, count);
        }
    }
    if !result.rows_deleted.is_empty() {
        println!("  Rows deleted:");
        for (table, count) in &result.rows_deleted {
            println!("    {}: {}", table, count);
        }
    }
    println!("  FTS indexes rebuilt: {}", result.fts_rebuilt);
    if !result.warnings.is_empty() {
        println!("  Warnings:");
        for warning in &result.warnings {
            println!("    - {}", warning);
        }
    }
    if let Some(ref id_map) = result.id_remap {
        println!("  ID remapping ({} tasks):", id_map.len());
        let mut entries: Vec<_> = id_map.iter().collect();
        entries.sort_by_key(|(old, _)| (*old).clone());
        for (old_id, new_id) in &entries {
            println!("    {} -> {}", old_id, new_id);
        }
    }
    if !result.parent_linked_roots.is_empty() {
        println!(
            "  Parent linking: {} root(s) attached to '{}'",
            result.parent_linked_roots.len(),
            args.parent.as_deref().unwrap_or("?")
        );
        for root_id in &result.parent_linked_roots {
            println!("    -> {}", root_id);
        }
    }

    Ok(())
}

/// Run the diff command
fn run_diff(config: &Config, args: DiffArgs) -> Result<()> {
    // Load source snapshot
    let source = Snapshot::from_file(&args.source)?;

    let diff = if let Some(ref target_path) = args.target {
        // Two-file diff
        let target = Snapshot::from_file(target_path)?;
        let mut d = diff_snapshots(&source, &target);
        d.source_label = args.source.display().to_string();
        d.target_label = target_path.display().to_string();
        d
    } else {
        // Diff against database
        let db = Database::open(&config.server.db_path)?;
        let mut d = diff_snapshot_vs_database(&source, &db)?;
        d.source_label = args.source.display().to_string();
        d.target_label = "database".to_string();
        d
    };

    // Filter tables if requested
    let filtered_tables: std::collections::BTreeMap<_, _> = diff
        .tables
        .into_iter()
        .filter(|(name, _)| args.should_include_table(name))
        .collect();

    let diff = task_graph_mcp::export::diff::SnapshotDiff {
        source_label: diff.source_label,
        target_label: diff.target_label,
        tables: filtered_tables,
    };

    // Output based on format
    match args.format {
        DiffFormat::Text => {
            if args.summary_only {
                println!("Diff: {} -> {}", diff.source_label, diff.target_label);
                if diff.is_empty() {
                    println!("No differences found.");
                } else {
                    for (table, added, removed, modified) in diff.summary() {
                        println!("  {}: +{} -{} ~{}", table, added, removed, modified);
                    }
                    println!("Total: {} changes", diff.total_changes());
                }
            } else {
                print!("{}", diff);
            }
        }
        DiffFormat::Json => {
            let json = serde_json::to_string_pretty(&diff)?;
            println!("{}", json);
        }
        DiffFormat::Summary => {
            println!("Diff: {} -> {}", diff.source_label, diff.target_label);
            if diff.is_empty() {
                println!("No differences found.");
            } else {
                for (table, added, removed, modified) in diff.summary() {
                    println!("  {}: +{} -{} ~{}", table, added, removed, modified);
                }
                println!("Total: {} changes", diff.total_changes());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use clap::Parser;
    use task_graph_mcp::cli::DEFAULT_HTTP_ADDR;

    #[test]
    fn cli_parses_http_defaults_and_overrides() {
        let cli = Cli::try_parse_from(["task-graph-mcp", "--http"]).unwrap();
        assert_eq!(cli.http.as_deref(), Some(DEFAULT_HTTP_ADDR));

        let cli = Cli::try_parse_from([
            "task-graph-mcp",
            "--http",
            "0.0.0.0:40000",
            "--http-token",
            "secret",
        ])
        .unwrap();
        assert_eq!(cli.http.as_deref(), Some("0.0.0.0:40000"));
        assert_eq!(cli.http_token.as_deref(), Some("secret"));
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq("abc123", "abc123"));
        assert!(!constant_time_eq("abc123", "abc124"));
        assert!(!constant_time_eq("abc", "abcd"));
    }

    #[test]
    fn sync_payload_parses_array_and_status_json_envelope() {
        let bare: SyncDirectivesPayload = serde_json::from_value(json!([
            { "target": "*", "pool": "claude", "action": "WIND_DOWN" }
        ]))
        .unwrap();
        assert!(matches!(bare, SyncDirectivesPayload::List(v) if v.len() == 1));

        let env: SyncDirectivesPayload = serde_json::from_value(json!({
            "schema": 1,
            "pools": { "claude": { "state": "OK" } },
            "directives": [
                { "target": "*", "pool": "antigravity_gemini", "action": "STAND_DOWN", "reason": "empty" }
            ]
        }))
        .unwrap();
        assert!(
            matches!(env, SyncDirectivesPayload::Envelope { directives } if directives.len() == 1)
        );
    }

    fn test_server() -> TaskGraphServer {
        use std::path::PathBuf;
        use task_graph_mcp::config::{
            AttachmentsConfig, AutoAdvanceConfig, DependenciesConfig, FeedbackConfig, IdsConfig,
            TagsConfig,
        };
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let server_paths = Arc::new(ServerPaths {
            db_path: PathBuf::from(":memory:"),
            media_dir: PathBuf::from("test-media"),
            log_dir: PathBuf::from("test-logs"),
            config_path: None,
        });
        let app_config = AppConfig::new(
            Arc::new(StatesConfig::default()),
            Arc::new(PhasesConfig::default()),
            Arc::new(DependenciesConfig::default()),
            Arc::new(AutoAdvanceConfig::default()),
            Arc::new(AttachmentsConfig::default()),
            Arc::new(TagsConfig::default()),
            Arc::new(IdsConfig::default()),
            Arc::new(WorkflowsConfig::default()),
            Arc::new(FeedbackConfig::default()),
        );
        TaskGraphServer::new(
            db,
            PathBuf::from("test-media"),
            PathBuf::from("test-skills"),
            server_paths,
            Arc::new(Prompts::default()),
            app_config,
            OutputFormat::Json,
            50,
            Arc::new(task_graph_mcp::paths::PathMapper::default()),
            Arc::new(LogLevelFilter::default()),
            ToolProfile::Full,
            true,
        )
    }

    #[test]
    fn non_loopback_http_requires_bearer_token_by_default() {
        let loopback: std::net::SocketAddr = "127.0.0.1:31995".parse().unwrap();
        let remote: std::net::SocketAddr = "0.0.0.0:31995".parse().unwrap();

        assert!(validate_http_bind_auth(loopback, false, false).is_ok());
        assert!(validate_http_bind_auth(remote, false, false).is_err());
        assert!(validate_http_bind_auth(remote, true, false).is_ok());
        assert!(validate_http_bind_auth(remote, false, true).is_ok());
    }

    #[test]
    fn clone_for_session_isolates_per_client_state() {
        let base = test_server();
        let s1 = base.clone_for_session(ToolProfile::Full);
        let s2 = base.clone_for_session(ToolProfile::Worker);

        s1.subscriptions.subscribe("query://tasks/all");
        assert!(s1.subscriptions.has_subscriptions());
        assert!(!s2.subscriptions.has_subscriptions());

        assert!(Arc::ptr_eq(&s1.tool_handler, &s2.tool_handler));
        assert!(Arc::ptr_eq(&s1.event_notify, &s2.event_notify));
        assert!(!Arc::ptr_eq(&s1.level_filter, &s2.level_filter));
        assert_eq!(s1.profile, ToolProfile::Full);
        assert_eq!(s2.profile, ToolProfile::Worker);
    }

    /// Minimal HTTP/1.1 client over `TcpStream` (`Connection: close`) for router tests.
    async fn raw_http(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            method,
            path,
            addr,
            body.len()
        );
        for (k, v) in headers {
            req.push_str(&format!("{}: {}\r\n", k, v));
        }
        req.push_str("\r\n");
        req.push_str(body);
        stream.write_all(req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let raw = String::from_utf8_lossy(&buf).into_owned();
        let (head, rest) = raw.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, head.to_string(), rest.to_string())
    }

    #[tokio::test]
    async fn http_router_auth_and_directives_endpoints() {
        let server = test_server();
        let app = build_http_router(server, Some("topsecret".to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // /health is unauthenticated.
        let (st, _, body) = raw_http(addr, "GET", "/health", &[], "").await;
        assert_eq!(st, 200);
        assert_eq!(body, "ok");

        // Protected endpoints reject missing or wrong bearer token.
        for (m, p) in [
            ("GET", "/api/directives"),
            ("GET", "/api/wait?timeout_s=0"),
            ("POST", "/mcp"),
            ("POST", "/mcp/worker"),
        ] {
            let (st, _, _) = raw_http(addr, m, p, &[], "").await;
            assert_eq!(st, 401, "{} {} without token", m, p);
            let (st_bad, _, _) =
                raw_http(addr, m, p, &[("Authorization", "Bearer wrong")], "").await;
            assert_eq!(st_bad, 401, "{} {} with wrong token", m, p);
        }

        // Valid token syncs directives idempotently and lists them back.
        let auth = &[
            ("Authorization", "Bearer topsecret"),
            ("Content-Type", "application/json"),
        ];
        let payload = r#"{"schema":1,"directives":[{"target":"*","pool":"antigravity_gemini","action":"STAND_DOWN","reason":"1%"}]}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/directives/sync", auth, payload).await;
        assert_eq!(st, 200, "body={}", body);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["changed"], 1);

        let (st, _, body) = raw_http(addr, "POST", "/api/directives/sync", auth, payload).await;
        assert_eq!(st, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["changed"], 0);

        let (st, _, body) = raw_http(addr, "GET", "/api/directives", auth, "").await;
        assert_eq!(st, 200);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["directives"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["directives"][0]["action"], "STAND_DOWN");

        // Worktree HTTP endpoints require auth and execute bind -> swap -> handoff_ready atomically.
        let (st_unauth, _, _) = raw_http(addr, "GET", "/api/worktrees", &[], "").await;
        assert_eq!(st_unauth, 401);

        let (st, _, _) = raw_http(
            addr,
            "POST",
            "/api/worktrees",
            auth,
            r#"{"worker_id":"gem-1","worktree":"buildbox:/srv/dv/slot1","pool":"antigravity_gemini"}"#,
        )
        .await;
        assert_eq!(st, 200);
        let (st, _, _) = raw_http(
            addr,
            "POST",
            "/api/worktrees",
            auth,
            r#"{"worker_id":"opus-1","worktree":"buildbox:/srv/dv/slot1","pool":"claude"}"#,
        )
        .await;
        assert_eq!(st, 200);

        // Worker profiles: the poller's model and effort update existing seats only, idempotently.
        let (st_unauth, _, _) = raw_http(addr, "POST", "/api/workers/profiles", &[], "[]").await;
        assert_eq!(st_unauth, 401);
        let profiles = r#"{"profiles":[{"name":"gem-1","model":"gemini-4-neon","effort":"high"},{"name":"ghost-9","model":"claude-opus-5-5","effort":"max"},{"worker_id":"opus-1","model":"claude-opus-5-5","effort":"?"}]}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/workers/profiles", auth, profiles).await;
        assert_eq!(st, 200, "profiles body={}", body);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["updated"], json!(["gem-1", "opus-1"]));
        assert_eq!(parsed["unknown"], json!(["ghost-9"]));
        let (st, _, body) = raw_http(addr, "POST", "/api/workers/profiles", auth, profiles).await;
        assert_eq!(st, 200);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["updated"], json!([]));
        assert_eq!(parsed["unchanged"], json!(["gem-1", "opus-1"]));

        // Its context too; with nobody to tell, or no warning asked for, it is only kept.
        let ctx =
            r#"{"profiles":[{"name":"gem-1","context_used":9,"context_limit":10,"context_at":5}]}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/workers/profiles", auth, ctx).await;
        assert_eq!(st, 200, "context body={}", body);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["updated"], json!(["gem-1"]));
        assert_eq!(parsed["context_warned"], json!([]));

        // Seats: one list - auth, each seat's tree, model and effort, a down flag.
        let (st_unauth, _, _) = raw_http(addr, "GET", "/api/seats", &[], "").await;
        assert_eq!(st_unauth, 401);
        let (st, _, body) = raw_http(addr, "GET", "/api/seats", auth, "").await;
        assert_eq!(st, 200, "seats body={}", body);
        let parsed: Value = serde_json::from_str(&body).unwrap();
        let gem = parsed["seats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["worker"] == "gem-1")
            .expect("gem-1 listed")
            .clone();
        assert_eq!(gem["machine"], "buildbox");
        assert_eq!(gem["tree"], "/srv/dv/slot1");
        assert_eq!(gem["model"], "gemini-4-neon");
        assert_eq!(gem["effort"], "high");
        assert_eq!(gem["role"], "worker");
        assert_eq!(gem["down"], json!(false));
        assert!(parsed["projects"].is_array());

        // Notices: a known seat gets one, an unknown name none; its wait sees it, another seat's does not.
        let (st, _, body) = raw_http(addr, "GET", "/api/wait?timeout_s=0", auth, "").await;
        assert_eq!(st, 200);
        let wc = serde_json::from_str::<Value>(&body).unwrap()["worker_event_cursor"]
            .as_i64()
            .unwrap();
        let notice = r#"{"to":["gem-1","ghost-9"],"from":"ai-memory","text":"ai_memory changed: abc1234 test\nsecond line"}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/notices", auth, notice).await;
        assert_eq!(st, 200, "notice body={}", body);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["sent_to"],
            json!(["gem-1"])
        );
        let (st, _, body) = raw_http(
            addr,
            "GET",
            &format!("/api/wait?timeout_s=0&since_worker_event_id={}&worker_ids=gem-1&include_handoffs=false&include_stale=false", wc),
            auth,
            "",
        )
        .await;
        assert_eq!(st, 200);
        let events = serde_json::from_str::<Value>(&body).unwrap()["events"].clone();
        assert_eq!(events.as_array().unwrap().len(), 1, "events={}", events);
        assert!(
            events[0]
                .as_str()
                .unwrap()
                .contains("notice to=gem-1 from=ai-memory — ai_memory changed: abc1234 test")
        );
        let (st, _, body) = raw_http(
            addr,
            "GET",
            &format!(
                "/api/wait?timeout_s=0&since_worker_event_id={}&worker_ids=opus-1",
                wc
            ),
            auth,
            "",
        )
        .await;
        assert_eq!(st, 200);
        assert!(
            !body.contains("notice"),
            "a worker's own wait must not see another seat's notice: {}",
            body
        );

        let (st, _, body) = raw_http(
            addr,
            "POST",
            "/api/worktrees/swap",
            auth,
            r#"{"worktree":"buildbox:/srv/dv/slot1","to_pool":"claude","reason":"swap test"}"#,
        )
        .await;
        assert_eq!(st, 200, "swap body={}", body);
        let swap_val: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(swap_val["state"], "requested");
        let msg = swap_val["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("switching") && msg.contains("requested") && !msg.contains("switched"),
            "graceful swap reply must say switching ... requested, not switched: {}",
            body
        );

        let (st, _, body) = raw_http(
            addr,
            "POST",
            "/api/worktrees/handoff",
            auth,
            r#"{"worker_id":"gem-1","note":"ready for opus"}"#,
        )
        .await;
        assert_eq!(st, 200, "handoff body={}", body);
        let handoff_val: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(handoff_val["handoff"]["to_worker_id"], "opus-1");
        assert_eq!(handoff_val["handoff"]["lease_epoch"], 2);

        // S2: unknown well-formed mcp-session-id with a valid bearer token revives transparently
        // on both /mcp and /mcp/worker (POST tools/list, a second request on the same id, and GET SSE).
        let stale_headers = &[
            ("Authorization", "Bearer topsecret"),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("mcp-session-id", "00000000-0000-0000-0000-000000000000"),
        ];
        for (p, expected_tool) in [("/mcp", "list_tasks"), ("/mcp/worker", "my_task")] {
            let (st1, _, body1) = raw_http(
                addr,
                "POST",
                p,
                stale_headers,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            )
            .await;
            assert_eq!(st1, 200, "revived POST on {} must return 200: {}", p, body1);
            assert!(
                body1.contains("\"tools\"") && body1.contains(expected_tool),
                "revived POST on {} must return tools/list with {}: {}",
                p,
                expected_tool,
                body1
            );

            // A second request on the same revived session ID also succeeds.
            let (st2, _, body2) = raw_http(
                addr,
                "POST",
                p,
                stale_headers,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            )
            .await;
            assert_eq!(st2, 200, "second POST on {} must return 200: {}", p, body2);
            assert!(
                body2.contains("\"tools\"") && body2.contains(expected_tool),
                "second POST on {} must return tools/list: {}",
                p,
                body2
            );

            // GET (standalone SSE) with a never-seen well-formed session ID revives and answers 200.
            let sse_headers = &[
                ("Authorization", "Bearer topsecret"),
                ("Accept", "text/event-stream"),
                ("mcp-session-id", "11111111-2222-3333-4444-555555555555"),
            ];
            let (st_sse, sse_head) = {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let mut req = format!("GET {} HTTP/1.1\r\nHost: {}\r\n", p, addr);
                for (k, v) in sse_headers {
                    req.push_str(&format!("{}: {}\r\n", k, v));
                }
                req.push_str("\r\n");
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut buf = vec![0u8; 2048];
                let n =
                    tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
                        .await
                        .expect("SSE response timed out")
                        .unwrap();
                let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                let status: u16 = text
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("0")
                    .parse()
                    .unwrap_or(0);
                (status, text)
            };
            assert_eq!(
                st_sse, 200,
                "revived GET SSE on {} must return 200: {}",
                p, sse_head
            );
            assert!(
                sse_head.to_ascii_lowercase().contains("text/event-stream"),
                "GET SSE on {} must return text/event-stream: {}",
                p,
                sse_head
            );

            // Malformed session ID still gets 404 (not revived).
            let bad_id_headers = &[
                ("Authorization", "Bearer topsecret"),
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
                ("mcp-session-id", "not-a-well-formed-id"),
            ];
            let (st_bad, _, _) = raw_http(
                addr,
                "POST",
                p,
                bad_id_headers,
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#,
            )
            .await;
            assert_eq!(st_bad, 404, "malformed session id on {} must return 404", p);

            // Missing bearer token with a well-formed mcp-session-id still returns 401.
            let (st_noauth, _, _) = raw_http(
                addr,
                "POST",
                p,
                &stale_headers[1..],
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            )
            .await;
            assert_eq!(
                st_noauth, 401,
                "unauth stale session on {} must return 401",
                p
            );
        }

        // Unmatched OAuth discovery / DCR routes return 404, not 401.
        for p in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server",
            "/register",
        ] {
            let (st_nf, _, _) = raw_http(addr, "GET", p, &[], "").await;
            assert_eq!(st_nf, 404, "unmatched {} must return 404", p);
        }
    }

    #[tokio::test]
    async fn post_notice_at_schedules_lists_and_cancels() {
        let server = test_server();
        {
            let handler = server.tool_handler.load();
            let ids_cfg = &handler.config.ids;
            handler
                .db
                .register_worker(
                    Some("orc-beta".to_string()),
                    vec!["coordinator".to_string()],
                    true,
                    ids_cfg,
                    None,
                    vec![],
                    None,
                )
                .unwrap();
        }
        let app = build_http_router(server, Some("topsecret".to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let auth = &[
            ("Authorization", "Bearer topsecret"),
            ("Content-Type", "application/json"),
        ];

        // `at` keeps it for later: nothing is sent now.
        let payload = r#"{"to":["orc-beta"],"from":"orc8","text":"start the ASan run","at":"+2h","repeat":"daily"}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/notices", auth, payload).await;
        assert_eq!(st, 200, "body={}", body);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["scheduled"]["status"], "scheduled", "{}", body);
        assert_eq!(v["scheduled"]["repeat"], "daily");
        assert!(v.get("sent_to").is_none(), "not sent now: {}", body);
        let id = v["scheduled"]["id"].as_i64().unwrap();

        let (st, _, body) = raw_http(addr, "GET", "/api/notices/scheduled", auth, "").await;
        assert_eq!(st, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["count"], 1);

        let (st, _, body) = raw_http(
            addr,
            "DELETE",
            &format!("/api/notices/scheduled/{}", id),
            auth,
            "",
        )
        .await;
        assert_eq!(st, 200, "body={}", body);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["cancelled"]["status"],
            "cancelled"
        );
        let (_, _, body) = raw_http(addr, "GET", "/api/notices/scheduled", auth, "").await;
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["count"], 0);

        // A bad time is refused.
        let bad = r#"{"to":["orc-beta"],"from":"orc8","text":"x","at":"whenever"}"#;
        let (st, _, _) = raw_http(addr, "POST", "/api/notices", auth, bad).await;
        assert_eq!(st, 400);
    }

    #[tokio::test]
    async fn a_first_wait_tells_of_a_task_dealt_before_it() {
        let server = test_server();
        let handler = server.tool_handler.load_full();
        let ctx = task_graph_mcp::tools::ToolContext::new(Logger::new());
        for (tool, args) in [
            ("connect", json!({ "worker_id": "gem-1" })),
            ("create", json!({ "id": "t-1", "title": "First" })),
            (
                "update",
                json!({ "worker_id": "orc-a", "task": "t-1", "assignee": "gem-1" }),
            ),
        ] {
            handler.call_tool(tool, args, &ctx).await.unwrap();
        }
        let app = build_http_router(server, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let wait = |more: String| async move {
            let path = format!("/api/wait?timeout_s=0&worker_ids=gem-1{more}");
            let (st, _, body) = raw_http(addr, "GET", &path, &[], "").await;
            assert_eq!(st, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        };
        let first = wait("&heartbeat_worker=gem-1".into()).await;
        let line = first["events"][0].as_str().unwrap_or_default();
        assert!(line.starts_with("[dealt] t-1 \"First\""), "{first}");
        // Told once: the next wait has a cursor. Somebody only watching the seat is not told.
        let next = wait(format!(
            "&heartbeat_worker=gem-1&since_id={}",
            first["cursor"]
        ))
        .await;
        assert_eq!(next["events"], json!([]), "{next}");
        let watcher = wait(String::new()).await;
        assert_eq!(watcher["events"], json!([]), "{watcher}");
    }

    #[tokio::test]
    async fn post_notice_except_excludes_named_coordinators() {
        let server = test_server();
        {
            let handler = server.tool_handler.load();
            let ids_cfg = &handler.config.ids;
            for (id, tags) in [
                ("orc-a", vec!["coordinator".to_string()]),
                ("orc-b", vec!["coordinator".to_string()]),
                ("worker-1", vec!["claude".to_string()]),
            ] {
                handler
                    .db
                    .register_worker(
                        Some(id.to_string()),
                        tags,
                        true,
                        ids_cfg,
                        None,
                        vec![],
                        None,
                    )
                    .unwrap();
            }
        }
        let app = build_http_router(server, Some("topsecret".to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let auth = &[
            ("Authorization", "Bearer topsecret"),
            ("Content-Type", "application/json"),
        ];

        let (st, _, body) = raw_http(addr, "GET", "/api/wait?timeout_s=0", auth, "").await;
        assert_eq!(st, 200);
        let wc = serde_json::from_str::<Value>(&body).unwrap()["worker_event_cursor"]
            .as_i64()
            .unwrap();

        // With `except`: orc-a is excluded, orc-b gets the notice, worker-1 is untouched.
        let payload = r#"{"to":["coordinators"],"except":["orc-a"],"from":"ai-memory","text":"ai_memory changed: push1"}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/notices", auth, payload).await;
        assert_eq!(st, 200, "body={}", body);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["sent_to"],
            json!(["orc-b"])
        );

        let (_, _, body_a) = raw_http(
            addr,
            "GET",
            &format!(
                "/api/wait?timeout_s=0&since_worker_event_id={}&worker_ids=orc-a&include_handoffs=false&include_stale=false",
                wc
            ),
            auth,
            "",
        )
        .await;
        assert!(
            !body_a.contains("push1"),
            "excluded coordinator must get no notice: {}",
            body_a
        );

        let (_, _, body_b) = raw_http(
            addr,
            "GET",
            &format!(
                "/api/wait?timeout_s=0&since_worker_event_id={}&worker_ids=orc-b&include_handoffs=false&include_stale=false",
                wc
            ),
            auth,
            "",
        )
        .await;
        assert!(
            body_b.contains("notice to=orc-b from=ai-memory"),
            "other coordinator must receive notice: {}",
            body_b
        );

        // Without `except`: both coordinators receive the notice.
        let payload_all =
            r#"{"to":["coordinators"],"from":"ai-memory","text":"ai_memory changed: push2"}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/notices", auth, payload_all).await;
        assert_eq!(st, 200, "body={}", body);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["sent_to"],
            json!(["orc-a", "orc-b"])
        );
    }

    #[tokio::test]
    async fn project_wait_sees_only_its_seats_and_coordinators_project_notice() {
        let server = test_server();
        let handler = server.tool_handler.load_full();
        let call = |name: &str, args: Value| handler.call_tool_sync(name, args).unwrap();
        for id in ["orc-alpha", "orc-beta"] {
            call(
                "connect",
                json!({ "worker_id": id, "tags": ["coordinator"], "max_claims": 0 }),
            );
        }
        let app = build_http_router(server, Some("topsecret".to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let auth = &[
            ("Authorization", "Bearer topsecret"),
            ("Content-Type", "application/json"),
        ];
        let (_, _, body) = raw_http(addr, "GET", "/api/wait?timeout_s=0", auth, "").await;
        let v: Value = serde_json::from_str(&body).unwrap();
        let (c, wc) = (
            v["cursor"].as_i64().unwrap(),
            v["worker_event_cursor"].as_i64().unwrap(),
        );

        // Two projects' seats join and each finishes a task.
        for (seat, task) in [("worker2-alpha", "t-alpha"), ("worker1-beta", "beta-x")] {
            call("connect", json!({ "worker_id": seat }));
            call("create", json!({ "id": task, "title": task }));
            call(
                "update",
                json!({ "worker_id": seat, "task": task, "status": "working" }),
            );
            call(
                "update",
                json!({ "worker_id": seat, "task": task, "status": "completed" }),
            );
        }
        // A notice to one project's coordinators reaches that project's alone.
        let payload =
            r#"{"to":["coordinators:beta"],"from":"ai-memory","text":"projects: beta only"}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/notices", auth, payload).await;
        assert_eq!(st, 200, "body={}", body);
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["sent_to"],
            json!(["orc-beta"])
        );

        let wait = |q: String| async move {
            let (st, _, body) = raw_http(addr, "GET", &q, auth, "").await;
            assert_eq!(st, 200);
            serde_json::from_str::<Value>(&body).unwrap()["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e.as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let task_lines = wait(format!(
            "/api/wait?timeout_s=0&since_id={}&since_worker_event_id={}&seat=orc-alpha&heartbeat_worker=orc-alpha&project=alpha",
            c, wc
        ))
        .await;
        let joined = task_lines.join("\n");
        assert!(joined.contains("t-alpha completed"), "{}", joined);
        assert!(joined.contains("worker worker2-alpha joined"), "{}", joined);
        assert!(!joined.contains("beta"), "nothing of beta: {}", joined);

        let beta_lines = wait(format!(
            "/api/wait?timeout_s=0&since_id={}&since_worker_event_id={}&seat=orc-beta&heartbeat_worker=orc-beta&project=beta",
            c, wc
        ))
        .await;
        let joined = beta_lines.join("\n");
        assert!(joined.contains("beta-x completed"), "{}", joined);
        assert!(joined.contains("worker worker1-beta joined"), "{}", joined);
        assert!(joined.contains("projects: beta only"), "{}", joined);
        assert!(!joined.contains("t-alpha"), "nothing of task: {}", joined);

        // Without a project an --all wait still sees both.
        let all_lines = wait(format!(
            "/api/wait?timeout_s=0&since_id={}&since_worker_event_id={}",
            c, wc
        ))
        .await;
        let joined = all_lines.join("\n");
        assert!(
            joined.contains("t-alpha completed") && joined.contains("beta-x completed"),
            "{}",
            joined
        );
    }

    #[tokio::test]
    async fn all_wait_with_seat_sees_only_own_notices() {
        let server = test_server();
        {
            let handler = server.tool_handler.load();
            let ids_cfg = &handler.config.ids;
            for id in ["orc-a", "orc-b"] {
                handler
                    .db
                    .register_worker(
                        Some(id.to_string()),
                        vec!["coordinator".to_string()],
                        true,
                        ids_cfg,
                        None,
                        vec![],
                        None,
                    )
                    .unwrap();
            }
        }
        let app = build_http_router(server, Some("topsecret".to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let auth = &[
            ("Authorization", "Bearer topsecret"),
            ("Content-Type", "application/json"),
        ];

        let (st, _, body) = raw_http(addr, "GET", "/api/wait?timeout_s=0", auth, "").await;
        assert_eq!(st, 200);
        let wc = serde_json::from_str::<Value>(&body).unwrap()["worker_event_cursor"]
            .as_i64()
            .unwrap();

        let payload =
            r#"{"to":["coordinators"],"from":"ai-memory","text":"ai_memory changed: both"}"#;
        let (st, _, body) = raw_http(addr, "POST", "/api/notices", auth, payload).await;
        assert_eq!(st, 200, "body={}", body);

        // --all wait with seat=orc-a sees only the line addressed to orc-a.
        let (st, _, body_a) = raw_http(
            addr,
            "GET",
            &format!(
                "/api/wait?timeout_s=0&since_worker_event_id={}&seat=orc-a&include_handoffs=false&include_stale=false",
                wc
            ),
            auth,
            "",
        )
        .await;
        assert_eq!(st, 200);
        let ev_a = serde_json::from_str::<Value>(&body_a).unwrap()["events"].clone();
        let arr_a = ev_a.as_array().unwrap();
        assert_eq!(
            arr_a.len(),
            1,
            "expected 1 notice for orc-a, got {:?}",
            arr_a
        );
        assert!(
            arr_a[0].as_str().unwrap().contains("to=orc-a"),
            "{:?}",
            arr_a
        );

        // --all wait without seat still sees both notices.
        let (st, _, body_all) = raw_http(
            addr,
            "GET",
            &format!(
                "/api/wait?timeout_s=0&since_worker_event_id={}&include_handoffs=false&include_stale=false",
                wc
            ),
            auth,
            "",
        )
        .await;
        assert_eq!(st, 200);
        let ev_all = serde_json::from_str::<Value>(&body_all).unwrap()["events"].clone();
        assert_eq!(
            ev_all.as_array().unwrap().len(),
            2,
            "expected 2 notices without seat, got {:?}",
            ev_all
        );
    }
}

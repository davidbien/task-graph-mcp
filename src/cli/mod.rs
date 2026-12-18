//! CLI command definitions for task-graph-mcp
//!
//! This module defines the CLI structure using clap's derive macros.
//! The main entry point is the `Cli` struct which contains subcommands.

pub mod agent;
pub mod diff;
pub mod export;
pub mod import;
pub mod migrate;

use agent::AgentArgs;
use clap::{Parser, Subcommand, ValueEnum};
use diff::DiffArgs;
use export::ExportArgs;
use import::ImportArgs;
use migrate::MigrateArgs;

/// UI mode for the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum UiMode {
    /// No UI, MCP server only (default)
    #[default]
    None,
    /// Enable web dashboard UI
    Web,
}

/// MCP tool profile exposed to connected clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Profile {
    /// Full coordinator toolset (default)
    #[default]
    Full,
    /// Slim 4-tool worker profile (my_task, report, files, ask)
    Worker,
}

/// Default port for the web dashboard.
pub const DEFAULT_UI_PORT: u16 = 31994;

/// Default bind address for the Streamable HTTP MCP server.
pub const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:31995";

/// Task Graph MCP Server and CLI tools
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Path to configuration file
    #[arg(short, long, global = true)]
    pub config: Option<String>,

    /// Path to database file (overrides config)
    #[arg(short, long, global = true)]
    pub database: Option<String>,

    /// Path to media directory (overrides config)
    #[arg(short, long, global = true)]
    pub media_dir: Option<String>,

    /// Path to log directory (overrides config)
    #[arg(long, global = true)]
    pub log_dir: Option<String>,

    /// Enable verbose logging
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Logging output: 0/off, 1/stdout, 2/stderr (default), or filename
    #[arg(short, long, default_value = "2", global = true)]
    pub log: String,

    /// UI mode: none (MCP only) or web (enable dashboard)
    #[arg(long, value_enum, global = true)]
    pub ui: Option<UiMode>,

    /// Port for the web dashboard (default: 31994)
    #[arg(long, global = true)]
    pub ui_port: Option<u16>,

    /// Start MCP server on stdio (required when no subcommand is given).
    /// This flag is required to explicitly start the MCP server, preventing
    /// accidental invocation that would block waiting for MCP input.
    #[arg(long)]
    pub stdio: bool,

    /// Start MCP server over Streamable HTTP at the given address (default: 127.0.0.1:31995).
    /// Exposes `/mcp` (full), `/mcp/worker` (slim 4-tool context-saving profile sharing the same token),
    /// `/api/wait`, `/api/directives`, and `/health`.
    /// Non-loopback bind addresses require `--http-token` / `TASK_GRAPH_TOKEN` unless `--allow-unauthenticated-http` is set.
    #[arg(long, value_name = "ADDR", num_args = 0..=1, default_missing_value = DEFAULT_HTTP_ADDR, global = true)]
    pub http: Option<String>,

    /// Bearer token required in `Authorization: Bearer <token>` on `/mcp`, `/mcp/worker`, `/api/wait`, and `/api/directives*`.
    /// Required when binding `--http` to a non-loopback address unless `--allow-unauthenticated-http` is passed.
    /// Can also be supplied via the `TASK_GRAPH_TOKEN` environment variable.
    #[arg(long, value_name = "TOKEN", env = "TASK_GRAPH_TOKEN", global = true)]
    pub http_token: Option<String>,

    /// Explicitly allow binding `--http` to a non-loopback address without a bearer token (unsafe on untrusted networks).
    #[arg(long, default_value_t = false, global = true)]
    pub allow_unauthenticated_http: bool,

    /// Tool profile exposed on `/mcp` (or stdio): full (default) or worker (4 slim tools for context savings; not an auth boundary).
    #[arg(long, value_enum, default_value_t = Profile::Full, global = true)]
    pub profile: Profile,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Available subcommands
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start the MCP server (default if no subcommand given)
    Serve,

    /// Export task database to structured JSON format
    Export(ExportArgs),

    /// Import task data from a structured JSON export file
    Import(ImportArgs),

    /// Compare snapshot files or snapshot against database
    Diff(DiffArgs),

    /// Migrate from deprecated .task-graph/ to task-graph/ directory
    Migrate(MigrateArgs),

    /// Agent commands for background workers without MCP access
    Agent(AgentArgs),
}

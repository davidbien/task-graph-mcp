//! MCP tools for managing quota and coordination directives.

use super::{get_bool, get_string, make_tool};
use crate::db::Database;
use crate::db::directives::DirectiveInput;
use crate::error::ToolError;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};

/// Return the MCP tool definitions for directive management.
pub fn get_tools() -> Vec<Tool> {
    vec![
        make_tool(
            "set_directive",
            "Set or clear a quota/coordination directive (e.g. WIND_DOWN, STAND_DOWN, WAIT, SWITCH_POOL, STAND_UP, or CLEAR/OK).",
            json!({
                "action": {
                    "type": "string",
                    "description": "Directive action: WIND_DOWN, STAND_DOWN, WAIT, SWITCH_POOL, STAND_UP, or CLEAR/OK to deactivate."
                },
                "target": {
                    "type": "string",
                    "description": "Worker ID or '*' for all workers (default '*'). A WIND_DOWN naming a worker seat is refused, and one to '*' reaches coordinators only: a worker never hears a wind-down."
                },
                "pool": {
                    "type": "string",
                    "description": "Quota pool name (e.g. claude, antigravity_gemini, antigravity_claude_gpt) or '*' (default '*')."
                },
                "reason": {
                    "type": "string",
                    "description": "Optional human-readable reason."
                },
                "until": {
                    "type": "string",
                    "description": "Optional ISO-8601 reset/expiry timestamp."
                },
                "to": {
                    "type": "string",
                    "description": "Optional replacement pool (for SWITCH_POOL)."
                }
            }),
            vec!["action"],
        ),
        make_tool(
            "list_directives",
            "List active (or all) quota/coordination directives, optionally filtered by target worker or pool.",
            json!({
                "target": { "type": "string", "description": "Filter to directives matching this worker ID or '*'." },
                "pool": { "type": "string", "description": "Filter to directives matching this pool or '*'." },
                "include_inactive": { "type": "boolean", "description": "Include historical deactivated directives (default false)." }
            }),
            vec![],
        ),
    ]
}

/// Handle `set_directive`.
pub fn set_directive(db: &Database, args: Value) -> Result<Value> {
    let action = get_string(&args, "action").ok_or_else(|| ToolError::missing_field("action"))?;
    let input = DirectiveInput {
        target: get_string(&args, "target").unwrap_or_else(|| "*".to_string()),
        pool: get_string(&args, "pool").unwrap_or_else(|| "*".to_string()),
        action,
        reason: get_string(&args, "reason"),
        until: get_string(&args, "until"),
        switch_to: get_string(&args, "to").or_else(|| get_string(&args, "switch_to")),
    };

    match db.set_directive(&input)? {
        Some(d) => Ok(json!({ "ok": true, "directive": d })),
        None => {
            Ok(json!({ "ok": true, "cleared": true, "target": input.target, "pool": input.pool }))
        }
    }
}

/// Handle `list_directives`.
pub fn list_directives(db: &Database, args: Value) -> Result<Value> {
    let target = get_string(&args, "target");
    let pool = get_string(&args, "pool");
    let include_inactive = get_bool(&args, "include_inactive").unwrap_or(false);
    let list = db.list_directives(target.as_deref(), pool.as_deref(), include_inactive)?;
    Ok(json!({ "directives": list }))
}

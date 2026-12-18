//! Scheduled notices ( N1 ): `schedule_notice` keeps a notice for a time, `scheduled_notices` lists or cancels
//! them. The server posts each at its time as an ordinary notice, which wakes the addressee's `tg-wait`.
//! See `db::scheduled_notices`.

use super::{get_bool, get_i64, get_string, get_string_or_array, make_tool};
use crate::db::Database;
use crate::db::now_ms;
use crate::db::scheduled_notices::parse_due;
use crate::error::ToolError;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};

pub fn get_tools() -> Vec<Tool> {
    vec![
        make_tool(
            "schedule_notice",
            "Schedule a notice: the server posts it at `at` as an ordinary notice, waking each addressee's tg-wait ( e.g. a coordinator told at 03:00 to start the night's sanitizer run ). repeat=\"daily\" posts it every day at that local time. A notice due while the server was down goes out when it is back, marked late. List or cancel with scheduled_notices.",
            json!({
                "worker_id": { "type": "string", "description": "Your seat: the notice comes from it." },
                "to": { "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "Seat ID(s), or \"coordinators\" for every seat tagged coordinator." },
                "text": { "type": "string", "description": "The notice, one line: what the seat is to do when it wakes." },
                "at": { "type": "string", "description": "When: HH:MM ( local, next occurrence ), YYYY-MM-DD HH:MM ( local ), RFC 3339, or +N with m or h ( +90m )." },
                "repeat": { "type": "string", "enum": ["none", "daily"], "description": "daily: post it every day at the same local time until cancelled. Default none." },
                "except": { "type": "array", "items": { "type": "string" }, "description": "Seats left out after expanding `to`." },
                "hold": { "type": "boolean", "description": "Hold it for a seat that holds a task until that seat is idle ( H1 ). A notice must not interrupt a working seat: use hold=true for a worker." }
            }),
            vec!["worker_id", "to", "text", "at"],
        ),
        make_tool(
            "scheduled_notices",
            "List scheduled notices ( soonest first; all=true includes sent and cancelled ), or cancel one with cancel=<id>.",
            json!({
                "all": { "type": "boolean", "description": "Include sent and cancelled notices." },
                "cancel": { "type": "integer", "description": "The id of a notice to cancel." },
                "worker_id": { "type": "string", "description": "Your seat ( kept for the log )." }
            }),
            vec![],
        ),
    ]
}

pub fn schedule_notice(db: &Database, args: Value) -> Result<Value> {
    let from =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let to = get_string_or_array(&args, "to").ok_or_else(|| ToolError::missing_field("to"))?;
    let text = get_string(&args, "text").ok_or_else(|| ToolError::missing_field("text"))?;
    let at = get_string(&args, "at").ok_or_else(|| ToolError::missing_field("at"))?;
    let except = get_string_or_array(&args, "except").unwrap_or_default();
    let hold = get_bool(&args, "hold").unwrap_or(false);
    let repeat = get_string(&args, "repeat");
    let due = parse_due(&at, now_ms())?;
    let n = db.schedule_notice(&to, &except, &from, &text, hold, due, repeat.as_deref())?;
    Ok(json!({ "scheduled": n }))
}

pub fn scheduled_notices(db: &Database, args: Value) -> Result<Value> {
    if let Some(id) = get_i64(&args, "cancel") {
        let n = db.cancel_scheduled_notice(id)?;
        return Ok(json!({ "cancelled": n }));
    }
    let all = get_bool(&args, "all").unwrap_or(false);
    let rows = db.list_scheduled_notices(all)?;
    Ok(json!({ "notices": rows, "count": rows.len() }))
}

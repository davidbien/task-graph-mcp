//! `collaborate`, `group_post`, `group_read`: seats which work together and talk directly ( `db::groups` ).

use super::{get_bool, get_i64, get_string, get_string_array, get_string_or_array, make_tool};
use crate::db::Database;
use crate::db::groups::GroupChange;
use crate::error::ToolError;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};

pub fn get_tools() -> Vec<Tool> {
    vec![
        make_tool(
            "collaborate",
            "For coordinators: put two or more seats in a group which talks directly, without you in the middle, e.g. two or three on one reading or design, or one who repairs and one it can ask. You decide all of it: who, what each does and may do ( edit or only read, own tree or shared, who reports to you ), and what they do together. Each member is told by notice, one not started yet when it connects. Every message is kept. With the id of a group that is there: changes only what you give; end=true ends it.",
            json!({
                "worker_id": { "type": "string", "description": "Your seat." },
                "group": { "type": "string", "description": "The group's id. New: yours to choose ( default group-<n> ). Existing: that one is changed." },
                "kind": { "type": "string", "description": "In your words, e.g. collaborative reading, collaborative design, doer and adviser." },
                "brief": { "type": "string", "description": "What all of them are told: the aim, how they are to work together, what comes out at the end and who reports it." },
                "members": { "type": "array", "items": { "type": "object", "properties": { "seat": { "type": "string" }, "part": { "type": "string", "description": "What this one does and may do." } }, "required": ["seat"] }, "description": "Members to add, or whose part changes." },
                "remove": { "type": "array", "items": { "type": "string" }, "description": "Seats to take out." },
                "tasks": { "type": "array", "items": { "type": "string" }, "description": "The task(s) it is about: their pages link to what was said." },
                "report_every": { "type": "integer", "description": "Tell you after every so many messages; 0 or left out: never." },
                "end": { "type": "boolean", "description": "End the group." },
                "reason": { "type": "string", "description": "With end: why, or what came of it." }
            }),
            vec!["worker_id"],
        ),
        make_tool(
            "group_post",
            "Send a message to the others in your group ( see collaborate ): it wakes each of them, not you and not your coordinator, and is kept.",
            json!({
                "worker_id": { "type": "string", "description": "Your seat." },
                "text": { "type": "string", "description": "The message." },
                "to": { "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "Only these members. Left out: all the others." },
                "group": { "type": "string", "description": "The group's id; needed only if you are in more than one." }
            }),
            vec!["worker_id", "text"],
        ),
        make_tool(
            "group_read",
            "Read a group: its brief, who does what, and what was said. With no group: the groups worker_id is in, or every live group.",
            json!({
                "group": { "type": "string", "description": "The group's id." },
                "worker_id": { "type": "string", "description": "Your seat." },
                "since": { "type": "integer", "description": "Only messages after this number." },
                "limit": { "type": "integer", "description": "At most this many, the last ones ( default 100 )." }
            }),
            vec![],
        ),
    ]
}

fn seat(args: &Value) -> Result<String> {
    Ok(get_string(args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?)
}

pub fn collaborate(db: &Database, args: Value) -> Result<Value> {
    let by = seat(&args)?;
    let id = get_string(&args, "group");
    if get_bool(&args, "end").unwrap_or(false) {
        let id = id.ok_or_else(|| ToolError::missing_field("group"))?;
        return Ok(
            json!({ "ended": db.end_group(&by, &id, get_string(&args, "reason").as_deref())? }),
        );
    }
    let mut members = Vec::new();
    for m in args
        .get("members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = m
            .as_str()
            .map(String::from)
            .or_else(|| get_string(m, "seat"));
        let name = name.ok_or_else(|| ToolError::invalid_value("members", "each needs a seat"))?;
        members.push((name, get_string(m, "part")));
    }
    let change = GroupChange {
        kind: get_string(&args, "kind"),
        brief: get_string(&args, "brief"),
        members,
        remove: get_string_array(&args, "remove").unwrap_or_default(),
        tasks: get_string_array(&args, "tasks"),
        report_every: get_i64(&args, "report_every"),
    };
    Ok(json!({ "group": db.collaborate(&by, id.as_deref(), &change)? }))
}

pub fn group_post(db: &Database, args: Value) -> Result<Value> {
    let text = get_string(&args, "text").ok_or_else(|| ToolError::missing_field("text"))?;
    let to = get_string_or_array(&args, "to").unwrap_or_default();
    let p = db.group_post(
        &seat(&args)?,
        get_string(&args, "group").as_deref(),
        &to,
        &text,
    )?;
    Ok(json!({ "posted": p }))
}

pub fn group_read(db: &Database, args: Value) -> Result<Value> {
    let Some(id) = get_string(&args, "group") else {
        let groups = match get_string(&args, "worker_id") {
            Some(w) => db.groups_of(&w)?,
            None => db.groups(true)?,
        };
        return Ok(json!({ "groups": groups }));
    };
    let g = db
        .group(&id)?
        .ok_or_else(|| ToolError::invalid_value("group", "no such group"))?;
    let limit = get_i64(&args, "limit").unwrap_or(100).clamp(1, 1000);
    let mut messages = serde_json::to_value(db.group_messages(
        &id,
        get_i64(&args, "since").unwrap_or(0),
        limit,
    )?)?;
    for m in messages.as_array_mut().into_iter().flatten() {
        m["at"] = json!(crate::types::ms_to_iso(m["at"].as_i64().unwrap_or(0)));
    }
    Ok(json!({ "group": g, "messages": messages }))
}

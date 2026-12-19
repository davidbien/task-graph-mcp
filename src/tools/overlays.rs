//! Registered overlays ( V020 ): a project's coordinator registers its overlay from its own repo
//! ( `<root>/task-graph-mcp/overlay-<name>.yaml` ) with `set_overlay` or `POST /api/overlays`; every lookup of an
//! overlay by name takes the registered one first, then the server's own overlay files and the built-in ones.

use super::make_tool_with_prompts;
use crate::config::Prompts;
use crate::config::workflows::WorkflowsConfig;
use crate::db::Database;
use crate::error::ToolError;
use crate::tools::get_string;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

pub fn get_tools(prompts: &Prompts) -> Vec<Tool> {
    vec![make_tool_with_prompts(
        "set_overlay",
        "Register a project's overlay ( its gates and prompts ) from the project's own repo: the YAML of \
         <root>/task-graph-mcp/overlay-<name>.yaml. Accepted only from a coordinator seat; from any other seat the \
         call is ignored. The server uses the last overlay registered under a name before its own overlay files. \
         A seat whose name's last word is <name> ( linux1-<name> ) carries it from connect on, unasked. Usually done for you by the session-start hook or \
         tg-overlay.",
        json!({
            "worker_id": { "type": "string", "description": "Your seat name ( a coordinator )." },
            "name": { "type": "string", "description": "The overlay's name: the file's overlay-<name>.yaml, usually the project ( e.g. alpha )." },
            "yaml": { "type": "string", "description": "The overlay file's whole text." }
        }),
        vec!["worker_id", "name", "yaml"],
        prompts,
    )]
}

/// Parsed registered overlays, kept while their text is unchanged ( a lookup runs on every tool call of a seat
/// with overlays; the text is re-read each time, the YAML parsed only when it changed ).
static PARSED: LazyLock<Mutex<HashMap<String, (String, Arc<WorkflowsConfig>)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn parse(name: &str, yaml: &str) -> Result<WorkflowsConfig> {
    let mut overlay: WorkflowsConfig = serde_yaml::from_str(yaml)
        .map_err(|e| anyhow::anyhow!("overlay '{}' is not valid overlay YAML: {}", name, e))?;
    if overlay.name.is_none() {
        overlay.name = Some(name.to_string());
    }
    Ok(overlay)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// The overlay `name`: the one registered, else the server's own ( files, built-in ).
pub fn lookup(
    db: &Database,
    named: &HashMap<String, Arc<WorkflowsConfig>>,
    name: &str,
) -> Option<Arc<WorkflowsConfig>> {
    if let Ok(Some(reg)) = db.registered_overlay(name) {
        let mut cache = PARSED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((text, parsed)) = cache.get(name)
            && *text == reg.yaml
        {
            return Some(Arc::clone(parsed));
        }
        if let Ok(parsed) = parse(name, &reg.yaml) {
            let parsed = Arc::new(parsed);
            cache.insert(name.to_string(), (reg.yaml, Arc::clone(&parsed)));
            return Some(parsed);
        }
    }
    named.get(name).map(Arc::clone)
}

/// Every overlay name: the server's own and the registered ones.
pub fn names(db: &Database, named: &HashMap<String, Arc<WorkflowsConfig>>) -> Vec<String> {
    let mut out: Vec<String> = named.keys().cloned().collect();
    for r in db.registered_overlays().unwrap_or_default() {
        if !out.contains(&r.name) {
            out.push(r.name);
        }
    }
    out.sort();
    out
}

/// `set_overlay`: store a coordinator's overlay. A seat that is not a coordinator is answered `ignored`, not an
/// error: the session-start hook tries on every seat, and only a coordinator's registration counts.
pub fn set_overlay(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let name = get_string(&args, "name").ok_or_else(|| ToolError::missing_field("name"))?;
    let yaml = get_string(&args, "yaml").ok_or_else(|| ToolError::missing_field("yaml"))?;
    let name = name.trim().to_string();
    if !valid_name(&name) {
        return Err(ToolError::invalid_value(
            "name",
            "an overlay name is lowercase letters, digits, '-' and '_' ( the file's overlay-<name>.yaml )",
        )
        .into());
    }
    let coordinator = db
        .get_worker(&worker_id)?
        .map(|w| w.tags.iter().any(|t| t == "coordinator"))
        .unwrap_or(false);
    if !coordinator {
        return Ok(json!({
            "ok": true,
            "ignored": "not a coordinator: only a project's coordinator registers its overlay",
            "name": name,
        }));
    }
    let parsed = parse(&name, &yaml)?;
    if let Some(n) = parsed.name.as_deref()
        && n != name
    {
        return Err(ToolError::invalid_value(
            "yaml",
            &format!(
                "the file says name: {} but it is registered as '{}'",
                n, name
            ),
        )
        .into());
    }
    let changed = db.set_registered_overlay(&name, &yaml, &worker_id)?;
    let gates = parsed.gates.values().map(|g| g.len()).sum::<usize>();
    Ok(json!({ "ok": true, "name": name, "changed": changed, "gates": gates }))
}

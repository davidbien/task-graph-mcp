//! Long-poll event waiting tool for low-token coordinator wakeups.
//!
//! Reads monotonic `task_sequence` rows starting after `since_id` and waits on
//! an in-process `tokio::sync::Notify` (with a 1-second fallback poll so writes
//! from external stdio/CLI/dashboard processes also wake the caller).

use super::{get_bool, get_i64, get_string_array, make_tool};
use crate::db::Database;
use crate::db::directives::Directive;
use crate::types::TaskSequenceEvent;
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Default statuses watched when `states` is omitted.
pub const DEFAULT_WATCH_STATES: &[&str] = &["completed", "failed", "consult"];

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 600;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const DEFAULT_STALE_TIMEOUT_S: i64 = 300;
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);
const STALE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const REASON_MAX_CHARS: usize = 120;
const COMMIT_MAX_CHARS: usize = 12;

/// Parsed options for [`wait_for_events_raw`].
#[derive(Debug, Clone)]
pub struct WaitOptions {
    pub since_id: Option<i64>,
    pub since_directive_id: Option<i64>,
    pub timeout_s: u64,
    pub states: Option<HashSet<String>>,
    pub match_all_states: bool,
    pub task_ids: Option<HashSet<String>>,
    pub worker_ids: Option<HashSet<String>>,
    pub include_stale: bool,
    pub include_directives: bool,
    pub stale_timeout_s: i64,
    pub include_phases: bool,
    pub limit: usize,
    pub disconnect_state: String,
}

impl WaitOptions {
    pub fn from_args(args: &Value, disconnect_state: String) -> Self {
        let since_id = get_i64(args, "since_id").filter(|&id| id >= 0);
        let since_directive_id = get_i64(args, "since_directive_id").filter(|&id| id >= 0);
        let timeout_s = get_i64(args, "timeout_s")
            .map(|t| t.clamp(0, MAX_TIMEOUT_S as i64) as u64)
            .unwrap_or(DEFAULT_TIMEOUT_S);

        let raw_states = get_string_array(args, "states");
        let (match_all_states, states) = match raw_states {
            Some(list) if list.iter().any(|s| s == "*") => (true, None),
            Some(list) => (false, Some(list.into_iter().collect())),
            None => (
                false,
                Some(DEFAULT_WATCH_STATES.iter().map(|s| s.to_string()).collect()),
            ),
        };

        let task_ids = get_string_array(args, "task_ids")
            .filter(|v| !v.is_empty())
            .map(|v| v.into_iter().collect());
        let worker_ids = get_string_array(args, "worker_ids")
            .filter(|v| !v.is_empty())
            .map(|v| v.into_iter().collect());

        let include_stale = get_bool(args, "include_stale").unwrap_or(true);
        let include_directives = get_bool(args, "include_directives").unwrap_or(true);
        let stale_timeout_s = get_i64(args, "stale_timeout_s")
            .filter(|&t| t >= 0)
            .unwrap_or(DEFAULT_STALE_TIMEOUT_S);
        let include_phases = get_bool(args, "include_phases").unwrap_or(false);
        let limit = get_i64(args, "limit")
            .map(|n| n.clamp(1, MAX_LIMIT as i64) as usize)
            .unwrap_or(DEFAULT_LIMIT);

        Self {
            since_id,
            since_directive_id,
            timeout_s,
            states,
            match_all_states,
            task_ids,
            worker_ids,
            include_stale,
            include_directives,
            stale_timeout_s,
            include_phases,
            limit,
            disconnect_state,
        }
    }
}

/// Return the MCP tool definition for `wait_for_events`.
pub fn get_tools() -> Vec<Tool> {
    vec![make_tool(
        "wait_for_events",
        "Long-poll until matching task state transitions or stale-worker evictions occur, then return compact one-line summaries and the next `cursor`. Costs no tokens while blocked.",
        json!({
            "since_id": {
                "type": "integer",
                "description": "Sequence cursor from the previous call. Omit to wait only for new events starting from now."
            },
            "since_directive_id": {
                "type": "integer",
                "description": "Directive cursor from the previous call. Omit to wait only for new directives starting from now."
            },
            "timeout_s": {
                "type": "integer",
                "description": "Maximum seconds to wait before returning empty (default 120, max 600, 0 for immediate drain)."
            },
            "states": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Statuses to match (default: [\"completed\", \"failed\", \"consult\"]). Pass [\"*\"] for all status transitions."
            },
            "task_ids": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional list of task IDs to filter by."
            },
            "worker_ids": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional list of worker IDs to filter by."
            },
            "include_stale": {
                "type": "boolean",
                "description": "Emit events when stale workers are evicted or tasks are stale-released (default true)."
            },
            "include_directives": {
                "type": "boolean",
                "description": "Emit events when new quota/coordination directives are issued (default true)."
            },
            "stale_timeout_s": {
                "type": "integer",
                "description": "Heartbeat timeout in seconds for stale-worker eviction checks (default 300)."
            },
            "include_phases": {
                "type": "boolean",
                "description": "Also include phase-only transitions (default false)."
            },
            "limit": {
                "type": "integer",
                "description": "Maximum events to return per call (default 50, max 200)."
            }
        }),
        vec![],
    )]
}

/// MCP tool entry point for `wait_for_events`.
pub async fn wait_for_events(
    db: Arc<Database>,
    event_notify: Arc<Notify>,
    disconnect_state: String,
    args: Value,
) -> Result<Value> {
    let opts = WaitOptions::from_args(&args, disconnect_state);
    wait_for_events_raw(db, event_notify, opts).await
}

/// Shared implementation usable by both the MCP tool and HTTP handlers.
pub async fn wait_for_events_raw(
    db: Arc<Database>,
    event_notify: Arc<Notify>,
    opts: WaitOptions,
) -> Result<Value> {
    let mut cursor = match opts.since_id {
        Some(id) => id,
        None => {
            let db_clone = Arc::clone(&db);
            tokio::task::spawn_blocking(move || db_clone.get_max_sequence_id())
                .await
                .map_err(|e| anyhow::anyhow!("Task join error: {}", e))??
        }
    };

    let mut directive_cursor = match opts.since_directive_id {
        Some(id) => id,
        None => {
            let db_clone = Arc::clone(&db);
            tokio::task::spawn_blocking(move || db_clone.get_max_directive_id())
                .await
                .map_err(|e| anyhow::anyhow!("Task join error: {}", e))??
        }
    };

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_s);
    let mut last_stale_check: Option<Instant> = None;

    loop {
        // Register the waiter BEFORE querying SQLite so a mutation occurring
        // between the query and `.await` cannot be missed.
        let notified = event_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let do_stale_check = opts.include_stale
            && last_stale_check
                .map(|t| t.elapsed() >= STALE_CHECK_INTERVAL)
                .unwrap_or(true);
        if do_stale_check {
            last_stale_check = Some(Instant::now());
        }

        let db_clone = Arc::clone(&db);
        let opts_clone = opts.clone();
        let current_cursor = cursor;
        let current_dir_cursor = directive_cursor;

        let (new_cursor, new_dir_cursor, lines) = tokio::task::spawn_blocking(move || {
            collect_events(
                &db_clone,
                current_cursor,
                current_dir_cursor,
                &opts_clone,
                do_stale_check,
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))??;

        cursor = new_cursor;
        directive_cursor = new_dir_cursor;

        if !lines.is_empty() {
            return Ok(json!({
                "cursor": cursor,
                "directive_cursor": directive_cursor,
                "events": lines,
                "timed_out": false
            }));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(json!({
                "cursor": cursor,
                "directive_cursor": directive_cursor,
                "events": [],
                "timed_out": true
            }));
        }

        let sleep_for = remaining.min(FALLBACK_POLL_INTERVAL);
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(sleep_for) => {}
        }
    }
}

fn collect_events(
    db: &Database,
    mut cursor: i64,
    mut directive_cursor: i64,
    opts: &WaitOptions,
    do_stale_check: bool,
) -> Result<(i64, i64, Vec<String>)> {
    let mut idle_stale_lines = Vec::new();

    if do_stale_check
        && let Ok(summary) = db.cleanup_stale_workers(opts.stale_timeout_s, &opts.disconnect_state)
        && summary.workers_evicted > 0
        && summary.tasks_released == 0
    {
        for wid in summary.evicted_worker_ids {
            if opts
                .worker_ids
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&wid))
            {
                idle_stale_lines.push(format!("worker {} went stale", wid));
            }
        }
    }

    let mut lines = Vec::new();
    let fetch_batch = (opts.limit.max(50) as i64).min(200);

    loop {
        let rows = db.get_sequence_events_since(cursor, fetch_batch)?;
        if rows.is_empty() {
            break;
        }
        let fetched = rows.len() as i64;
        for row in rows {
            cursor = row.id;
            let resolved_worker = resolve_worker(db, &row);
            if matches_event(&row, resolved_worker.as_deref(), opts) {
                lines.push(format_event(db, &row, resolved_worker.as_deref()));
                if lines.len() >= opts.limit {
                    return Ok((cursor, directive_cursor, lines));
                }
            }
        }
        if fetched < fetch_batch {
            break;
        }
    }

    if opts.include_directives {
        for d in db.get_active_directives_since(directive_cursor)? {
            directive_cursor = d.id;
            let target_matches = d.target == "*"
                || opts
                    .worker_ids
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(&d.target));
            if target_matches {
                lines.push(format_directive(&d));
                if lines.len() >= opts.limit {
                    return Ok((cursor, directive_cursor, lines));
                }
            }
        }
    }

    for stale_line in idle_stale_lines {
        if lines.len() >= opts.limit {
            break;
        }
        lines.push(stale_line);
    }

    Ok((cursor, directive_cursor, lines))
}

fn format_directive(d: &Directive) -> String {
    let mut line = format!(
        "[D#{}] directive {} pool={} target={}",
        d.id, d.action, d.pool, d.target
    );
    if let Some(ref to) = d.switch_to {
        line.push_str(" to=");
        line.push_str(to);
    }
    if let Some(ref until) = d.until {
        line.push_str(" until=");
        line.push_str(until);
    }
    if let Some(ref reason) = d.reason {
        let short = first_line_truncated(reason, REASON_MAX_CHARS);
        if !short.is_empty() {
            line.push_str(" — ");
            line.push_str(&short);
        }
    }
    line
}

fn resolve_worker(db: &Database, ev: &TaskSequenceEvent) -> Option<String> {
    if let Some(ref wid) = ev.worker_id {
        return Some(wid.clone());
    }
    db.get_previous_worker_for_task(&ev.task_id, ev.id)
        .ok()
        .flatten()
}

fn matches_event(ev: &TaskSequenceEvent, worker: Option<&str>, opts: &WaitOptions) -> bool {
    if let Some(ref allowed_tasks) = opts.task_ids
        && !allowed_tasks.contains(&ev.task_id)
    {
        return false;
    }

    if let Some(ref allowed_workers) = opts.worker_ids {
        match worker {
            Some(wid) if allowed_workers.contains(wid) => {}
            _ => return false,
        }
    }

    if ev.reason.as_deref() == Some("stale_release") {
        return opts.include_stale;
    }

    if let Some(ref status) = ev.status {
        if opts.match_all_states {
            return true;
        }
        return opts
            .states
            .as_ref()
            .is_some_and(|allowed| allowed.contains(status));
    }

    if ev.phase.is_some() {
        return opts.include_phases;
    }

    false
}

fn format_event(db: &Database, ev: &TaskSequenceEvent, worker: Option<&str>) -> String {
    let worker = worker.unwrap_or("unknown");

    if ev.reason.as_deref() == Some("stale_release") {
        return format!("[#{}] {} stale_release (was {})", ev.id, ev.task_id, worker);
    }

    if let Some(ref status) = ev.status {
        let mut line = format!("[#{}] {} {} by {}", ev.id, ev.task_id, status, worker);
        if let Ok(Some(commit)) = db.get_latest_attachment_content(&ev.task_id, "commit") {
            let short: String = commit
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(COMMIT_MAX_CHARS)
                .collect();
            if !short.is_empty() {
                line.push_str(", commit ");
                line.push_str(&short);
            }
        }
        if let Some(ref reason) = ev.reason {
            let short = first_line_truncated(reason, REASON_MAX_CHARS);
            if !short.is_empty() {
                line.push_str(" — ");
                line.push_str(&short);
            }
        }
        return line;
    }

    if let Some(ref phase) = ev.phase {
        return format!("[#{}] {} phase:{} by {}", ev.id, ev.task_id, phase, worker);
    }

    format!("[#{}] {} updated by {}", ev.id, ev.task_id, worker)
}

fn first_line_truncated(s: &str, max_chars: usize) -> String {
    let trimmed = s.lines().next().unwrap_or("").trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

//! Long-poll event waiting tool for low-token coordinator and standby-seat wakeups.
//!
//! Reads monotonic `task_sequence`, `directives`, and `worker_events` rows starting
//! after their respective cursors and waits on an in-process `tokio::sync::Notify`
//! (with a 1-second fallback poll so writes from external stdio/CLI/dashboard
//! processes also wake the caller).

use super::{get_bool, get_i64, get_string, get_string_array, make_tool};
use crate::db::Database;
use crate::db::agents::WorkerEventRecord;
use crate::db::agents::seat_in_project;
use crate::db::directives::Directive;
use crate::types::TaskSequenceEvent;
use anyhow::Result;
use rmcp::model::Tool;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Default statuses watched when `states` is omitted.
/// `testing`: a seat put a finding down in test ( task-GATES-1 ), which is its report.
pub const DEFAULT_WATCH_STATES: &[&str] = &["completed", "testing", "failed", "consult"];

/// Also watched by default when the wait names seats ( `worker_ids` ): a task dealt to the seat.
pub const SEAT_WAKE_STATE: &str = "assigned";

const DEFAULT_TIMEOUT_S: u64 = 120;
const MAX_TIMEOUT_S: u64 = 600;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const DEFAULT_STALE_TIMEOUT_S: i64 = crate::types::SEAT_DROP_AFTER_S;
const MIN_STALE_TIMEOUT_S: i64 = 30;
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);
const STALE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const COMMIT_MAX_CHARS: usize = 12;

/// Parsed options for [`wait_for_events_raw`].
#[derive(Debug, Clone)]
pub struct WaitOptions {
    pub since_id: Option<i64>,
    pub since_directive_id: Option<i64>,
    pub since_worker_event_id: Option<i64>,
    pub timeout_s: u64,
    pub states: Option<HashSet<String>>,
    pub match_all_states: bool,
    pub task_ids: Option<HashSet<String>>,
    pub worker_ids: Option<HashSet<String>>,
    /// When set, `notice` events are delivered only if addressed to this seat (`wev.worker_id == seat`).
    pub seat: Option<String>,
    /// A coordinator's wait for one project ( P1 ): only seats named `<project>` or
    /// `...-<project>` count ( their task events, joins, stale evictions, hand-offs, directives ).
    pub project: Option<String>,
    pub heartbeat_worker: Option<String>,
    pub include_stale: bool,
    pub include_directives: bool,
    pub include_handoffs: bool,
    /// Deliver `joined` lines ( a seat registered ) to --all waits ( default true ).
    pub include_joins: bool,
    pub stale_timeout_s: i64,
    pub include_phases: bool,
    pub limit: usize,
    pub disconnect_state: String,
}

impl WaitOptions {
    pub fn from_args(args: &Value, disconnect_state: String) -> Self {
        let since_id = get_i64(args, "since_id").filter(|&id| id >= 0);
        let since_directive_id = get_i64(args, "since_directive_id").filter(|&id| id >= 0);
        let since_worker_event_id = get_i64(args, "since_worker_event_id").filter(|&id| id >= 0);
        let timeout_s = get_i64(args, "timeout_s")
            .map(|t| t.clamp(0, MAX_TIMEOUT_S as i64) as u64)
            .unwrap_or(DEFAULT_TIMEOUT_S);

        let raw_states = get_string_array(args, "states");
        let default_states = raw_states.is_none();
        let (match_all_states, mut states): (bool, Option<HashSet<String>>) = match raw_states {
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
        let worker_ids: Option<HashSet<String>> = get_string_array(args, "worker_ids")
            .filter(|v| !v.is_empty())
            .map(|v| v.into_iter().collect());
        // A seat's own wait also wakes when a task is dealt to it ( T3, 2026-12-17: dealing never woke the seat ).
        // Only by default and only for a seat's wait: a coordinator's --all wait is not woken by its own deals.
        if default_states
            && worker_ids.is_some()
            && let Some(s) = states.as_mut()
        {
            s.insert(SEAT_WAKE_STATE.to_string());
        }
        let seat = get_string(args, "seat")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let project = get_string(args, "project")
            .map(|s| s.trim().trim_start_matches('-').to_string())
            .filter(|s| !s.is_empty());
        let heartbeat_worker = get_string(args, "heartbeat_worker")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let include_stale = get_bool(args, "include_stale").unwrap_or(true);
        let include_directives = get_bool(args, "include_directives").unwrap_or(true);
        let include_handoffs = get_bool(args, "include_handoffs").unwrap_or(true);
        let include_joins = get_bool(args, "include_joins").unwrap_or(true);
        let stale_timeout_s = get_i64(args, "stale_timeout_s")
            .map(|t| t.max(MIN_STALE_TIMEOUT_S))
            .unwrap_or(DEFAULT_STALE_TIMEOUT_S);
        let include_phases = get_bool(args, "include_phases").unwrap_or(false);
        let limit = get_i64(args, "limit")
            .map(|n| n.clamp(1, MAX_LIMIT as i64) as usize)
            .unwrap_or(DEFAULT_LIMIT);

        Self {
            since_id,
            since_directive_id,
            since_worker_event_id,
            timeout_s,
            states,
            match_all_states,
            task_ids,
            worker_ids,
            seat,
            project,
            heartbeat_worker,
            include_stale,
            include_directives,
            include_handoffs,
            include_joins,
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
        "Long-poll until matching task state transitions, worktree handoffs, quota directive changes, or stale-worker evictions occur, then return compact one-line summaries and the next cursors. Costs no tokens while blocked.",
        json!({
            "since_id": {
                "type": "integer",
                "description": "Task sequence cursor from the previous call. Omit to wait only for new events starting from now."
            },
            "since_directive_id": {
                "type": "integer",
                "description": "Directive cursor from the previous call. Omit to wait only for new directives starting from now."
            },
            "since_worker_event_id": {
                "type": "integer",
                "description": "Worker/handoff event cursor from the previous call. Omit to wait only for new worker/handoff events starting from now."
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
            "project": {
                "type": "string",
                "description": "Only this project's seats ( named <project> or ending -<project>, e.g. alpha for orc-alpha ): their task events, joins, stale evictions, hand-offs and directives. Notices still follow `seat`."
            },
            "include_stale": {
                "type": "boolean",
                "description": "Emit events when stale workers are evicted or tasks are stale-released (default true)."
            },
            "include_directives": {
                "type": "boolean",
                "description": "Emit events when quota/coordination directives are issued or cleared (default true)."
            },
            "include_handoffs": {
                "type": "boolean",
                "description": "Emit events when worktree hot-swap handoffs are requested, ready, forced, or assumed (default true)."
            },
            "include_joins": {
                "type": "boolean",
                "description": "Emit an event when a seat joins (registers new, or comes back after a stale eviction) on --all waits, i.e. without worker_ids (default true). A seat's own wait never sees its own join."
            },
            "stale_timeout_s": {
                "type": "integer",
                "description": "Heartbeat timeout in seconds for stale-worker eviction checks (default 1800, min 30)."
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
    wait_for_events_cancellable(db, event_notify, None, opts).await
}

/// Long-poll implementation with optional server-shutdown cancellation token.
pub async fn wait_for_events_cancellable(
    db: Arc<Database>,
    event_notify: Arc<Notify>,
    shutdown_token: Option<CancellationToken>,
    opts: WaitOptions,
) -> Result<Value> {
    let (mut cursor, mut directive_cursor, mut worker_event_cursor) = {
        let db_clone = Arc::clone(&db);
        let s_id = opts.since_id;
        let d_id = opts.since_directive_id;
        let w_id = opts.since_worker_event_id;
        tokio::task::spawn_blocking(move || -> Result<(i64, i64, i64)> {
            let c = match s_id {
                Some(id) => id,
                None => db_clone.get_max_sequence_id()?,
            };
            let dc = match d_id {
                Some(id) => id,
                None => db_clone.get_max_directive_id()?,
            };
            let wc = match w_id {
                Some(id) => id,
                None => db_clone.get_max_worker_event_id()?,
            };
            Ok((c, dc, wc))
        })
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))??
    };

    let deadline = Instant::now() + Duration::from_secs(opts.timeout_s);
    let mut last_stale_check: Option<Instant> = None;

    loop {
        // Register the waiter BEFORE querying SQLite so a mutation occurring
        // between the query and `.await` cannot be missed.
        let notified = event_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let do_stale_check = last_stale_check
            .map(|t| t.elapsed() >= STALE_CHECK_INTERVAL)
            .unwrap_or(true);
        if do_stale_check {
            last_stale_check = Some(Instant::now());
        }

        let db_clone = Arc::clone(&db);
        let opts_clone = opts.clone();
        let current_cursor = cursor;
        let current_dir_cursor = directive_cursor;
        let current_wev_cursor = worker_event_cursor;

        let (new_cursor, new_dir_cursor, new_wev_cursor, lines) =
            tokio::task::spawn_blocking(move || {
                collect_events(
                    &db_clone,
                    current_cursor,
                    current_dir_cursor,
                    current_wev_cursor,
                    &opts_clone,
                    do_stale_check,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("Task join error: {}", e))??;

        cursor = new_cursor;
        directive_cursor = new_dir_cursor;
        worker_event_cursor = new_wev_cursor;

        if !lines.is_empty() {
            return Ok(json!({
                "cursor": cursor,
                "directive_cursor": directive_cursor,
                "worker_event_cursor": worker_event_cursor,
                "events": lines,
                "timed_out": false
            }));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || shutdown_token.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Ok(json!({
                "cursor": cursor,
                "directive_cursor": directive_cursor,
                "worker_event_cursor": worker_event_cursor,
                "events": [],
                "timed_out": true
            }));
        }

        let sleep_for = remaining.min(FALLBACK_POLL_INTERVAL);
        match &shutdown_token {
            Some(token) => {
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(sleep_for) => {}
                    _ = token.cancelled() => {}
                }
            }
            None => {
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
    }
}

/// A wait's seat is not registered ( V021 ): bring it back from `seat_memory` and say so, or, for a seat that once
/// joined and is not remembered, say loudly that it must connect. A name that never joined stays silent.
fn seat_not_registered_line(db: &Database, wid: &str) -> Option<String> {
    use crate::db::agents::SeatRevival;
    let hm = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_else(|| "?".into())
    };
    match db.revive_seat(wid) {
        Ok(SeatRevival::Revived {
            last_heartbeat,
            dropped_at,
            held,
        }) => Some(format!(
            "[seat] {wid} had been dropped at {} ( no heartbeat since {} ): this wait registered it again, its tags \
             kept; tasks it held were released, so claim again what you were working on{}",
            hm(dropped_at),
            hm(last_heartbeat),
            if held > 0 {
                format!("; {held} notice(s) held for it follow")
            } else {
                String::new()
            }
        )),
        Ok(SeatRevival::Unknown) if db.seat_ever_joined(wid).unwrap_or(false) => Some(format!(
            "[seat] {wid} is NOT CONNECTED and the server does not remember it: its notices are held and it is dealt \
             nothing. connect(worker_id=\"{wid}\", force=true, tags=[...]) now"
        )),
        _ => None,
    }
}

fn collect_events(
    db: &Database,
    mut cursor: i64,
    mut directive_cursor: i64,
    mut worker_event_cursor: i64,
    opts: &WaitOptions,
    do_stale_check: bool,
) -> Result<(i64, i64, i64, Vec<String>)> {
    // Said by the wait itself about its own seat, before any event ( V021 ).
    let mut seat_lines = Vec::new();
    if do_stale_check {
        if let Some(ref wid) = opts.heartbeat_worker {
            if let Ok(false) = db.touch_worker_heartbeat(wid) {
                seat_lines.extend(seat_not_registered_line(db, wid));
            }
        }
        if opts.include_stale {
            let _ = db.cleanup_stale_workers(opts.stale_timeout_s, &opts.disconnect_state);
        }
        let _ = db.escalate_expired_handoffs();
    }

    db.with_conn(|conn| {
        let mut lines = seat_lines;
        let mut quota = QuotaTail::new(conn, opts);
        let fetch_batch = (opts.limit.max(50) as i64).min(200);

        loop {
            let rows = query_sequence_events_since(conn, cursor, fetch_batch)?;
            if rows.is_empty() {
                break;
            }
            let fetched = rows.len() as i64;
            for row in rows {
                cursor = row.id;
                let resolved_worker = resolve_worker_conn(conn, &row);
                if matches_event(&row, resolved_worker.as_deref(), opts) {
                    let mut line = format_event_conn(conn, &row, resolved_worker.as_deref());
                    quota.add(conn, &mut line, resolved_worker.as_deref());
                    lines.push(line);
                    if lines.len() >= opts.limit {
                        return Ok((cursor, directive_cursor, worker_event_cursor, lines));
                    }
                }
            }
            if fetched < fetch_batch {
                break;
            }
        }

        if opts.include_directives {
            // A worker's wait never hears the quota poller's directives: its coordinator passes them on, or not
            // ( David, 2026-12-19 ). A wait with no seat named ( a dashboard ) hears them all.
            // A wait that names no seat but watches given seats ( `worker_ids`, e.g. a worker's wait run with
            // --no-heartbeat ) counts as a coordinator's only if every seat it watches is one.
            let waiter = opts.seat.as_deref().or(opts.heartbeat_worker.as_deref());
            let waiter_is_coordinator = match (waiter, opts.worker_ids.as_ref()) {
                (Some(w), _) => crate::db::directives::seat_is_coordinator(conn, w),
                (None, Some(ids)) => ids
                    .iter()
                    .all(|w| crate::db::directives::seat_is_coordinator(conn, w)),
                (None, None) => true,
            };
            for d in query_directive_events_since(conn, directive_cursor)? {
                directive_cursor = d.id;
                if !crate::db::directives::directive_reaches(&d, waiter_is_coordinator) {
                    continue;
                }
                let target_matches = d.target == "*"
                    || (opts
                        .worker_ids
                        .as_ref()
                        .is_none_or(|allowed| allowed.contains(&d.target))
                        && in_project(opts, Some(&d.target)));
                if target_matches {
                    let mut line = format_directive(&d);
                    // The pool is well again: say which directives coordinators passed on are still in force,
                    // since nothing lifts those but the coordinator ( V023 ).
                    if d.source == crate::db::directives::SOURCE_POLLER
                        && (d.action == "STAND_UP" || d.action == "CLEARED")
                    {
                        let left = passed_on_still_active(conn, &d.pool);
                        if !left.is_empty() {
                            line.push_str(&format!(
                                " | still passed on by a coordinator: {} - lift with set_directive( target, pool, action=\"CLEAR\" )",
                                left.join(", ")
                            ));
                        }
                    }
                    lines.push(line);
                    if lines.len() >= opts.limit {
                        return Ok((cursor, directive_cursor, worker_event_cursor, lines));
                    }
                }
            }
        }

        // Worker events are always read: notices are delivered whatever the stale/handoff filters say.
        {
            loop {
                let wevs = query_worker_events_since(conn, worker_event_cursor, fetch_batch)?;
                if wevs.is_empty() {
                    break;
                }
                let fetched = wevs.len() as i64;
                for wev in wevs {
                    worker_event_cursor = wev.id;
                    if let Some(mut line) = format_matching_worker_event(&wev, opts) {
                        let seat = match wev.event_type.as_str() {
                            "notice" => wev.peer_worker_id.as_deref(),
                            _ => Some(wev.worker_id.as_str()),
                        };
                        quota.add(conn, &mut line, seat);
                        lines.push(line);
                        if lines.len() >= opts.limit {
                            return Ok((cursor, directive_cursor, worker_event_cursor, lines));
                        }
                    }
                }
                if fetched < fetch_batch {
                    break;
                }
            }
        }

        Ok((cursor, directive_cursor, worker_event_cursor, lines))
    })
}

/// Adds to what a coordinator's wait brings from a seat how much is left of that seat's 5-hour quota and how fast it
/// falls ( David, 2026-12-31 ). A worker's wait never hears of quota.
struct QuotaTail {
    /// The coordinator which waits; None: nothing is added.
    waiter: Option<String>,
    /// The poller's status, read when first needed.
    last: Option<Value>,
    told: HashSet<String>,
}

impl QuotaTail {
    fn new(conn: &Connection, opts: &WaitOptions) -> Self {
        let waiter = opts.seat.clone().or_else(|| opts.heartbeat_worker.clone());
        Self {
            waiter: waiter.filter(|w| crate::db::directives::seat_is_coordinator(conn, w)),
            last: None,
            told: HashSet::new(),
        }
    }

    fn add(&mut self, conn: &Connection, line: &mut String, seat: Option<&str>) {
        let (Some(waiter), Some(seat)) = (&self.waiter, seat) else {
            return;
        };
        if waiter == seat {
            return;
        }
        type Row = (Option<String>, Option<String>, Option<String>);
        let Ok((model, link, stored)) = conn.query_row(
            "SELECT model_kind, remote_url, pool FROM workers WHERE id = ?1",
            params![seat],
            |r| -> rusqlite::Result<Row> { Ok((r.get(0)?, r.get(1)?, r.get(2)?)) },
        ) else {
            return;
        };
        let mut pool =
            crate::remote_links::pool_name(model.as_deref(), link.as_deref(), stored.as_deref());
        // Its link tells the company's account only once its machine has been looked at; the seat's own row knows it.
        if pool == Some("claude") && stored.as_deref() == Some("claude_company") {
            pool = Some("claude_company");
        }
        let Some(pool) = pool else { return };
        let last = self.last.get_or_insert_with(crate::quota_now::read);
        let now_s = crate::db::now_ms() / 1000;
        if let Some(q) = crate::quota_now::five_hour_line(last, pool, now_s) {
            // Whole once in a batch: the second line of the same pool would only repeat it.
            let q = if self.told.insert(pool.to_string()) {
                q
            } else {
                format!("{pool} 5h: as above")
            };
            line.push_str(&format!(" [{q}]"));
        }
    }
}

fn query_sequence_events_since(
    conn: &Connection,
    since_id: i64,
    limit: i64,
) -> Result<Vec<TaskSequenceEvent>> {
    let mut stmt = conn.prepare(
        "SELECT id, task_id, worker_id, status, phase, reason, timestamp, end_timestamp, concurrency
         FROM task_sequence
         WHERE id > ?1
         ORDER BY id ASC
         LIMIT ?2",
    )?;
    let events = stmt
        .query_map(params![since_id, limit], |row| {
            Ok(TaskSequenceEvent {
                id: row.get(0)?,
                task_id: row.get(1)?,
                worker_id: row.get(2)?,
                status: row.get(3)?,
                phase: row.get(4)?,
                reason: row.get(5)?,
                timestamp: row.get(6)?,
                end_timestamp: row.get(7)?,
                concurrency: row.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(events)
}

/// The active directives coordinators set for `pool` ( or for every pool ), as `ACTION target`: what a coordinator
/// must lift itself once the poller says the pool is well again.
fn passed_on_still_active(conn: &Connection, pool: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT action, target FROM directives
         WHERE active = 1 AND source = 'coordinator' AND action IN ('WIND_DOWN', 'STAND_DOWN', 'WAIT')
           AND ( pool = ?1 OR pool = '*' OR ?1 = '*' )
         ORDER BY id",
    ) {
        if let Ok(rows) = stmt.query_map(params![pool], |r| {
            Ok(format!("{} {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn query_directive_events_since(conn: &Connection, since_id: i64) -> Result<Vec<Directive>> {
    let mut stmt = conn.prepare(
        "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at, source
         FROM directives
         WHERE (active = 1 OR action = 'CLEARED') AND id > ?1
         ORDER BY id ASC",
    )?;
    let rows = stmt
        .query_map(params![since_id], |row| {
            Ok(Directive {
                id: row.get(0)?,
                target: row.get(1)?,
                pool: row.get(2)?,
                action: row.get(3)?,
                reason: row.get(4)?,
                until: row.get(5)?,
                switch_to: row.get(6)?,
                active: row.get::<_, i64>(7)? != 0,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
                source: row.get(10)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn query_worker_events_since(
    conn: &Connection,
    since_id: i64,
    limit: i64,
) -> Result<Vec<WorkerEventRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, worker_id, peer_worker_id, worktree_id, event_type, details, timestamp
         FROM worker_events
         WHERE id > ?1
         ORDER BY id ASC
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(params![since_id, limit], |row| {
            Ok(WorkerEventRecord {
                id: row.get(0)?,
                worker_id: row.get(1)?,
                peer_worker_id: row.get(2)?,
                worktree_id: row.get(3)?,
                event_type: row.get(4)?,
                details: row.get(5)?,
                timestamp: row.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// No project on the wait, or the seat is the project's.
fn in_project(opts: &WaitOptions, seat: Option<&str>) -> bool {
    match (&opts.project, seat) {
        (None, _) => true,
        (Some(p), Some(s)) => seat_in_project(s, p),
        (Some(_), None) => false,
    }
}

fn format_matching_worker_event(wev: &WorkerEventRecord, opts: &WaitOptions) -> Option<String> {
    if wev.event_type == "notice" {
        // A notice to one seat (e.g. "ai_memory changed" to a coordinator): when `seat` is set,
        // only deliver notices addressed to that seat; otherwise match `worker_ids` (or any for --all).
        if let Some(ref seat) = opts.seat
            && wev.worker_id != *seat
        {
            return None;
        }
        let matches_worker = opts
            .worker_ids
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&wev.worker_id));
        if !matches_worker {
            return None;
        }
        let from = wev.peer_worker_id.as_deref().unwrap_or("-");
        let text = wev.details.as_deref().map(whole).unwrap_or_default();
        return Some(format!(
            "[N#{}] notice to={} from={} — {}",
            wev.id, wev.worker_id, from, text
        ));
    }

    if wev.event_type == "joined" {
        return format_join(wev, opts);
    }

    if wev.event_type == "stale_evicted" {
        if !opts.include_stale {
            return None;
        }
        let matches_worker = opts
            .worker_ids
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&wev.worker_id))
            && in_project(opts, Some(&wev.worker_id));
        if matches_worker {
            return Some(format!("worker {} went stale", wev.worker_id));
        }
        return None;
    }

    if wev.event_type.starts_with("handoff_") {
        if !opts.include_handoffs {
            return None;
        }
        let matches_worker = opts.worker_ids.as_ref().is_none_or(|allowed| {
            allowed.contains(&wev.worker_id)
                || wev
                    .peer_worker_id
                    .as_deref()
                    .is_some_and(|p| allowed.contains(p))
        });
        if !matches_worker
            || !(in_project(opts, Some(&wev.worker_id))
                || in_project(opts, wev.peer_worker_id.as_deref()))
        {
            return None;
        }
        let wt = wev.worktree_id.as_deref().unwrap_or("unknown");
        let peer = wev.peer_worker_id.as_deref().unwrap_or("-");
        let mut line = match wev.event_type.as_str() {
            "handoff_requested" => format!(
                "[H#{}] handoff_requested worktree={} from={} to={}",
                wev.id, wt, peer, wev.worker_id
            ),
            "handoff_ready" => format!(
                "[H#{}] handoff_ready worktree={} from={} to={}",
                wev.id, wt, peer, wev.worker_id
            ),
            "handoff_forced" => format!(
                "[H#{}] handoff_forced worktree={} from={} to={}",
                wev.id, wt, peer, wev.worker_id
            ),
            "handoff_assumed" => format!(
                "[H#{}] handoff_assumed worktree={} by={} (from={})",
                wev.id, wt, wev.worker_id, peer
            ),
            other => format!(
                "[H#{}] {} worktree={} worker={}",
                wev.id, other, wt, wev.worker_id
            ),
        };
        if let Some(ref det) = wev.details {
            let short = whole(det);
            if !short.is_empty() {
                line.push_str(" — ");
                line.push_str(&short);
            }
        }
        return Some(line);
    }

    None
}

/// A `joined` line, for --all waits only: a seat's wait ( `worker_ids` ) does not get joins, and a
/// wait never gets the join of the seat it waits as ( `seat` / `heartbeat_worker` ).
fn format_join(wev: &WorkerEventRecord, opts: &WaitOptions) -> Option<String> {
    if !opts.include_joins || opts.worker_ids.is_some() {
        return None;
    }
    let me = wev.worker_id.as_str();
    if opts.seat.as_deref() == Some(me) || opts.heartbeat_worker.as_deref() == Some(me) {
        return None;
    }
    if !in_project(opts, Some(me)) {
        return None;
    }
    let details: Value = wev
        .details
        .as_deref()
        .and_then(|d| serde_json::from_str(d).ok())
        .unwrap_or(Value::Null);
    let field = |k: &str| {
        details
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut line = format!("[J#{}] worker {} joined", wev.id, wev.worker_id);
    if let Some(m) = field("model") {
        line.push_str(&format!(" model={}", m));
    }
    if let Some(e) = field("effort") {
        line.push_str(&format!(" effort={}", e));
    }
    let tags: Vec<&str> = details
        .get("tags")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !tags.is_empty() {
        line.push_str(&format!(" tags={}", tags.join(",")));
    }
    if let Some(ref wt) = wev.worktree_id {
        line.push_str(&format!(" worktree={}", wt));
    }
    if let Some(p) = field("project") {
        line.push_str(&format!(" project={}", p));
    }
    Some(line)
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
        let short = whole(reason);
        if !short.is_empty() {
            line.push_str(" — ");
            line.push_str(&short);
        }
    }
    line
}

fn resolve_worker_conn(conn: &Connection, ev: &TaskSequenceEvent) -> Option<String> {
    if let Some(ref wid) = ev.worker_id {
        return Some(wid.clone());
    }
    conn.query_row(
        "SELECT worker_id FROM task_sequence
         WHERE task_id = ?1 AND id < ?2 AND worker_id IS NOT NULL
         ORDER BY id DESC LIMIT 1",
        params![&ev.task_id, ev.id],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

fn latest_commit_for_event(conn: &Connection, task_id: &str, timestamp: i64) -> Option<String> {
    conn.query_row(
        "SELECT content FROM attachments
         WHERE task_id = ?1 AND attachment_type = 'commit' AND file_path IS NULL AND created_at <= ?2
         ORDER BY sequence DESC LIMIT 1",
        params![task_id, timestamp],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .or_else(|| {
        conn.query_row(
            "SELECT content FROM attachments
             WHERE task_id = ?1 AND attachment_type = 'commit' AND file_path IS NULL
             ORDER BY sequence DESC LIMIT 1",
            params![task_id],
            |row| row.get::<_, String>(0),
        )
        .ok()
    })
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

    // A project's wait: the event's seat is the project's, or ( no seat ) the task's id is `<project>-...`.
    if let Some(ref project) = opts.project {
        let ours = match worker {
            Some(wid) => seat_in_project(wid, project),
            None => ev.task_id.starts_with(&format!("{}-", project)),
        };
        if !ours {
            return false;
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

    if ev
        .reason
        .as_deref()
        .is_some_and(|r| r.starts_with("question:"))
    {
        return true;
    }

    // A report attached: for a coordinator's wait ( no seat filter ), never the seat's own.
    if ev
        .reason
        .as_deref()
        .is_some_and(|r| r.starts_with(crate::db::state_transitions::REPORT_EVENT))
    {
        return opts.worker_ids.is_none();
    }

    false
}

fn format_event_conn(conn: &Connection, ev: &TaskSequenceEvent, worker: Option<&str>) -> String {
    let worker = worker.unwrap_or("unknown");

    if ev.reason.as_deref() == Some("stale_release") {
        return format!("[#{}] {} stale_release (was {})", ev.id, ev.task_id, worker);
    }

    if let Some(ref status) = ev.status {
        let mut line = format!("[#{}] {} {} by {}", ev.id, ev.task_id, status, worker);
        if let Some(commit) = latest_commit_for_event(conn, &ev.task_id, ev.timestamp) {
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
            let formatted = whole(reason);
            if !formatted.is_empty() {
                line.push_str(" — ");
                line.push_str(&formatted);
            }
        }
        return line;
    }

    if let Some(ref phase) = ev.phase {
        return format!("[#{}] {} phase:{} by {}", ev.id, ev.task_id, phase, worker);
    }

    if let Some(ref reason) = ev.reason {
        let short = whole(reason);
        if !short.is_empty() {
            return format!("[#{}] {} {} by {}", ev.id, ev.task_id, short, worker);
        }
    }

    format!("[#{}] {} updated by {}", ev.id, ev.task_id, worker)
}

/// A message's text, whole ( task-NO-TRUNCATE-1: no message is ever cut short; keeping it short is
/// the sender's job ). Only the ends' white space goes.
fn whole(s: &str) -> String {
    s.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_coordinator_hears_the_five_hour_quota_of_the_seat_a_worker_does_not() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            for (id, tags, model) in [
                ("orc-x", r#"["coordinator"]"#, "claude-opus-5-6"),
                ("neon1-x", "[]", "gemini-neon"),
                ("opus1-x", "[]", "claude-opus-5-6"),
            ] {
                conn.execute(
                    "INSERT INTO workers ( id, tags, registered_at, last_heartbeat, model_kind ) VALUES ( ?1, ?2, 0, 0, ?3 )",
                    params![id, tags, model],
                )?;
            }
            let mut last = crate::quota_now::tests::sample();
            last["pools"]["antigravity_gemini"] = last["pools"]["claude_company"].clone();
            let tail = |waiter: &str, seats: &[&str]| -> Vec<String> {
                let args = json!({ "heartbeat_worker": waiter });
                let mut q = QuotaTail::new(conn, &WaitOptions::from_args(&args, "pending".into()));
                q.last = Some(last.clone());
                (seats.iter())
                    .map(|s| {
                        let mut line = String::new();
                        q.add(conn, &mut line, Some(s));
                        line
                    })
                    .collect()
            };
            let got = tail("orc-x", &["neon1-x", "neon1-x", "opus1-x", "orc-x", "nobody"]);
            assert!(got[0].starts_with(" [antigravity_gemini 5h: "), "{got:?}");
            assert_eq!(got[1], " [antigravity_gemini 5h: as above]");
            assert_eq!(got[2..], ["", "", ""]);     // no 5-hour window; the coordinator itself; no seat
            assert_eq!(tail("neon1-x", &["neon1-x", "orc-x"]), ["", ""]);
            conn.execute("UPDATE workers SET pool = 'claude_company' WHERE id = 'opus1-x'", [])?;
            assert!(tail("orc-x", &["opus1-x"])[0].starts_with(" [claude_company 5h: "));
            Ok(())
        })
        .unwrap();
    }
}

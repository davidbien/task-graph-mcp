//! Quota and coordination directives storage.
//!
//! Matches the `directives` schema of the quota poller's `status.json` ( quota/ ):
//! `target` (`"*"` or worker ID), `pool` (`"*"` or pool name), `action`
//! (`"WIND_DOWN"`, `"STAND_DOWN"`, `"WAIT"`, `"SWITCH_POOL"`, `"STAND_UP"`),
//! optional `reason`, `until` (ISO-8601), and `to` (`switch_to`).

use super::{Database, now_ms};
use crate::error::ToolError;
use anyhow::Result;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Allowed directive action values accepted by `set_directive` and `sync_directives`.
pub const VALID_DIRECTIVE_ACTIONS: &[&str] = &[
    "WIND_DOWN",
    "STAND_DOWN",
    "WAIT",
    "SWITCH_POOL",
    "STAND_UP",
    "CLEAR",
    "OK",
];

/// Mutually-exclusive pool lifecycle states for a `(target, pool)` pair.
/// (`SWITCH_POOL` may coexist alongside `WIND_DOWN` / `STAND_DOWN` / `WAIT`.)
const LIFECYCLE_ACTIONS: &[&str] = &["WIND_DOWN", "STAND_DOWN", "WAIT", "STAND_UP"];

/// A stored directive row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directive {
    pub id: i64,
    pub target: String,
    pub pool: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(rename = "to", skip_serializing_if = "Option::is_none")]
    pub switch_to: Option<String>,
    pub active: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// Where it came from: `poller` ( the quota poller's sync: coordinators only ) or `coordinator` ( set by a
    /// coordinator for its seats: reaches its target ). V023, David 2026-12-19.
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_source() -> String {
    SOURCE_COORDINATOR.to_string()
}

/// A directive from the quota poller's sync: delivered to coordinator seats only.
pub const SOURCE_POLLER: &str = "poller";
/// A directive a coordinator set ( `set_directive` ): delivered to its target, workers included.
pub const SOURCE_COORDINATOR: &str = "coordinator";

/// Whether `worker_id` is a coordinator seat: tagged `coordinator`, or a registered project's coordinator. Such a
/// seat receives the quota poller's directives; any other seat only those a coordinator set ( David, 2026-12-19:
/// a coordinator decides what reaches its workers, and can override ).
pub fn seat_is_coordinator(conn: &rusqlite::Connection, worker_id: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS ( SELECT 1 FROM workers w, json_each(COALESCE(w.tags, '[]')) j
                         WHERE w.id = ?1 AND j.value = 'coordinator' )
             OR EXISTS ( SELECT 1 FROM projects WHERE coordinator = ?1 )",
        params![worker_id],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

impl Database {
    /// Each connected worker seat with a task it works on, one line a seat, and when it last asked something of its
    /// task ( 0: never ). Not one which waits rightly: `tg-cpus` runs or queues something for it, or its last word on
    /// a task says that it waits ( linux-invalid, 2026-12-28: nine false alarms in 45 minutes ).
    pub fn seats_at_work(&self) -> Result<Vec<(String, String, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT w.id, MIN(t.id), COALESCE(MAX((SELECT MAX(a.created_at) FROM attachments a
                     WHERE a.task_id = t.id AND a.attachment_type = 'question')), 0)
                 FROM workers w JOIN tasks t ON t.worker_id = w.id
                 WHERE t.status = 'working' AND t.deleted_at IS NULL
                     AND NOT EXISTS (SELECT 1 FROM cpu_reservations c
                         WHERE c.worker_id = w.id AND c.status IN ('waiting', 'held'))
                 GROUP BY w.id
                 HAVING MAX(COALESCE(t.current_thought, '') LIKE '%wait%') = 0
                 ORDER BY w.id",
            )?;
            let all = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<(String, String, i64)>>>()?;
            Ok(all
                .into_iter()
                .filter(|(id, _, _)| !seat_is_coordinator(conn, id))
                .collect())
        })
    }

    /// The connected coordinators, each with its last heartbeat.
    pub fn coordinator_heartbeats(&self) -> Result<Vec<(String, i64)>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT id, last_heartbeat FROM workers ORDER BY id")?;
            let all = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(String, i64)>>>()?;
            Ok(all
                .into_iter()
                .filter(|(id, _)| seat_is_coordinator(conn, id))
                .collect())
        })
    }
}

/// Whether a seat may receive directive `d`: a coordinator seat only, whoever set it. A worker has no quota
/// vocabulary ( David, 2026-12-19 ): its coordinator hears the wind-down or stand-down and decides, seat by seat -
/// a hand-off request, or a notice in its own words.
pub fn directive_reaches(_d: &Directive, is_coordinator: bool) -> bool {
    is_coordinator
}

/// Input payload for creating or syncing a directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectiveInput {
    #[serde(default = "default_wildcard")]
    pub target: String,
    #[serde(default = "default_wildcard")]
    pub pool: String,
    pub action: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
    #[serde(rename = "to", alias = "switch_to", default)]
    pub switch_to: Option<String>,
}

fn default_wildcard() -> String {
    "*".to_string()
}

fn normalize_scope(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "*".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Canonical key used to deduplicate directives during sync.
fn directive_key(d: &DirectiveInput) -> (String, String, String) {
    (
        d.target.clone(),
        d.pool.clone(),
        d.action.to_ascii_uppercase(),
    )
}

fn row_to_directive(row: &rusqlite::Row<'_>) -> rusqlite::Result<Directive> {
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
}

impl Database {
    /// Set (insert or update) an active directive for `(target, pool)`.
    /// Passing `action = "CLEAR"` or `"OK"` deactivates all active directives
    /// for `(target, pool)`, records a `CLEARED` event row for waiters if any
    /// active row was cleared, and returns `Ok(None)`.
    pub fn set_directive(&self, input: &DirectiveInput) -> Result<Option<Directive>> {
        let now = now_ms();
        let action = input.action.trim().to_ascii_uppercase();
        if !VALID_DIRECTIVE_ACTIONS.contains(&action.as_str()) {
            return Err(ToolError::invalid_value(
                "action",
                &format!(
                    "Invalid directive action '{}'. Expected one of: {}",
                    input.action,
                    VALID_DIRECTIVE_ACTIONS.join(", ")
                ),
            )
            .into());
        }
        let target = normalize_scope(&input.target);
        let pool = normalize_scope(&input.pool);

        self.with_conn_mut(|conn| {
            // No directive names a worker seat: quota is the coordinator's business, and a worker that met a
            // directive could only guess at it. ( CLEAR is let through, to take off a row set before this rule. )
            if action != "CLEAR" && action != "OK" && target != "*" && !seat_is_coordinator(conn, &target) {
                return Err(ToolError::invalid_value(
                    "target",
                    &format!(
                        "'{}' is not a coordinator seat: a directive is never passed on to a worker. To stop its \
                         work, request a hand-off ( swap_worktree ) or send it a notice in your own words.",
                        target
                    ),
                )
                .into());
            }
            let tx = conn.transaction()?;

            if action == "CLEAR" || action == "OK" {
                let deactivated = tx.execute(
                    "UPDATE directives SET active = 0, updated_at = ?1
                     WHERE target = ?2 AND pool = ?3 AND active = 1 AND source = 'coordinator'",
                    params![now, target, pool],
                )?;
                if deactivated > 0 {
                    tx.execute(
                        "INSERT INTO directives (target, pool, action, reason, until, switch_to, active, created_at, updated_at)
                         VALUES (?1, ?2, 'CLEARED', ?3, NULL, NULL, 0, ?4, ?4)",
                        params![target, pool, input.reason, now],
                    )?;
                }
                tx.commit()?;
                return Ok(None);
            }

            if action == "STAND_UP" {
                // STAND_UP clears all prior active directives (including SWITCH_POOL) for (target, pool).
                tx.execute(
                    "UPDATE directives SET active = 0, updated_at = ?1
                     WHERE target = ?2 AND pool = ?3 AND active = 1 AND source = 'coordinator'",
                    params![now, target, pool],
                )?;
            } else if LIFECYCLE_ACTIONS.contains(&action.as_str()) {
                // WIND_DOWN, STAND_DOWN, and WAIT are mutually exclusive with each other and STAND_UP.
                tx.execute(
                    "UPDATE directives SET active = 0, updated_at = ?1
                     WHERE target = ?2 AND pool = ?3 AND active = 1 AND source = 'coordinator'
                       AND action IN ('WIND_DOWN', 'STAND_DOWN', 'WAIT', 'STAND_UP')",
                    params![now, target, pool],
                )?;
            } else {
                // SWITCH_POOL replaces any prior active SWITCH_POOL (and clears a stale STAND_UP).
                tx.execute(
                    "UPDATE directives SET active = 0, updated_at = ?1
                     WHERE target = ?2 AND pool = ?3 AND active = 1 AND source = 'coordinator'
                       AND action IN (?4, 'STAND_UP')",
                    params![now, target, pool, action],
                )?;
            }

            tx.execute(
                "INSERT INTO directives (target, pool, action, reason, until, switch_to, active, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                params![
                    target,
                    pool,
                    action,
                    input.reason,
                    input.until,
                    input.switch_to,
                    now,
                ],
            )?;

            let id = tx.last_insert_rowid();
            let row = tx.query_row(
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at, source
                 FROM directives WHERE id = ?1",
                params![id],
                row_to_directive,
            )?;

            tx.commit()?;
            Ok(Some(row))
        })
    }

    /// Replace the active directive set with `desired` (idempotent).
    /// Returns the number of active rows inserted or deactivated (0 if unchanged).
    pub fn sync_directives(&self, desired: &[DirectiveInput]) -> Result<usize> {
        let now = now_ms();
        let mut desired_map: HashMap<(String, String, String), DirectiveInput> = HashMap::new();
        for d in desired {
            let mut norm = d.clone();
            norm.action = norm.action.trim().to_ascii_uppercase();
            if norm.action.is_empty() || norm.action == "OK" || norm.action == "CLEAR" {
                continue;
            }
            if !VALID_DIRECTIVE_ACTIONS.contains(&norm.action.as_str()) {
                return Err(ToolError::invalid_value(
                    "action",
                    &format!(
                        "Invalid directive action '{}'. Expected one of: {}",
                        d.action,
                        VALID_DIRECTIVE_ACTIONS.join(", ")
                    ),
                )
                .into());
            }
            norm.target = normalize_scope(&norm.target);
            norm.pool = normalize_scope(&norm.pool);

            // Prevent conflicting lifecycle actions within the same sync payload for (target, pool).
            if LIFECYCLE_ACTIONS.contains(&norm.action.as_str()) {
                for other in LIFECYCLE_ACTIONS {
                    desired_map.remove(&(
                        norm.target.clone(),
                        norm.pool.clone(),
                        (*other).to_string(),
                    ));
                }
            }
            if norm.action == "STAND_UP" {
                desired_map.remove(&(
                    norm.target.clone(),
                    norm.pool.clone(),
                    "SWITCH_POOL".to_string(),
                ));
            }
            desired_map.insert(directive_key(&norm), norm);
        }

        let desired_scopes: HashSet<(String, String)> = desired_map
            .keys()
            .map(|(t, p, _)| (t.clone(), p.clone()))
            .collect();

        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;

            let current: Vec<Directive> = {
                let mut stmt = tx.prepare(
                    "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at, source
                     FROM directives WHERE active = 1 AND source = 'poller'",
                )?;
                stmt.query_map([], row_to_directive)?
                    .collect::<Result<Vec<_>, _>>()?
            };

            let mut changed = 0usize;
            let mut matched_keys = HashSet::new();
            let mut cleared_scopes: BTreeSet<(String, String)> = BTreeSet::new();

            for cur in &current {
                let key = (cur.target.clone(), cur.pool.clone(), cur.action.clone());
                match desired_map.get(&key) {
                    Some(d) if d.switch_to == cur.switch_to => {
                        // The same directive, whatever became of its reason or its end: brought up to date in place,
                        // with no new row, so no wait wakes for it ( David, 2026-12-26 ).
                        if d.reason != cur.reason || d.until != cur.until {
                            tx.execute(
                                "UPDATE directives SET reason = ?1, until = ?2, updated_at = ?3 WHERE id = ?4",
                                params![d.reason, d.until, now, cur.id],
                            )?;
                        }
                        matched_keys.insert(key);
                    }
                    _ => {
                        tx.execute(
                            "UPDATE directives SET active = 0, updated_at = ?1 WHERE id = ?2",
                            params![now, cur.id],
                        )?;
                        changed += 1;
                        let scope = (cur.target.clone(), cur.pool.clone());
                        if !desired_scopes.contains(&scope) {
                            cleared_scopes.insert(scope);
                        }
                    }
                }
            }

            for (key, d) in desired_map {
                if matched_keys.contains(&key) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO directives (target, pool, action, reason, until, switch_to, active, created_at, updated_at, source)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7, 'poller')",
                    params![d.target, d.pool, d.action, d.reason, d.until, d.switch_to, now],
                )?;
                changed += 1;
            }

            // Record an explicit CLEARED row per fully-cleared (target, pool) scope so
            // wait_for_events callers receive a wakeup when directives lift.
            for (target, pool) in cleared_scopes {
                tx.execute(
                    "INSERT INTO directives (target, pool, action, reason, until, switch_to, active, created_at, updated_at, source)
                     VALUES (?1, ?2, 'CLEARED', NULL, NULL, NULL, 0, ?3, ?3, 'poller')",
                    params![target, pool, now],
                )?;
            }

            tx.commit()?;
            Ok(changed)
        })
    }

    /// List directives, optionally filtered by `target` (matches exact or `"*"`)
    /// and `pool` (matches exact or `"*"`).
    pub fn list_directives(
        &self,
        target: Option<&str>,
        pool: Option<&str>,
        include_inactive: bool,
    ) -> Result<Vec<Directive>> {
        self.with_conn(|conn| {
            let mut sql = String::from(
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at, source
                 FROM directives WHERE 1=1",
            );
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if !include_inactive {
                sql.push_str(" AND active = 1");
            }
            if let Some(t) = target {
                sql.push_str(" AND (target = ? OR target = '*')");
                values.push(Box::new(t.to_string()));
            }
            if let Some(p) = pool {
                sql.push_str(" AND (pool = ? OR pool = '*')");
                values.push(Box::new(p.to_string()));
            }
            sql.push_str(" ORDER BY id ASC");

            let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(refs.as_slice(), row_to_directive)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Return the highest `directives.id`, or 0 if empty.
    pub fn get_max_directive_id(&self) -> Result<i64> {
        self.with_conn(|conn| {
            let max_id: i64 =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM directives", [], |r| {
                    r.get(0)
                })?;
            Ok(max_id)
        })
    }

    /// Return active directives inserted strictly after `since_id`, ordered ascending.
    pub fn get_active_directives_since(&self, since_id: i64) -> Result<Vec<Directive>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at, source
                 FROM directives
                 WHERE active = 1 AND id > ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![since_id], row_to_directive)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Return active directives and `CLEARED` transitions strictly after `since_id`, ordered ascending.
    pub fn get_directive_events_since(&self, since_id: i64) -> Result<Vec<Directive>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at, source
                 FROM directives
                 WHERE (active = 1 OR action = 'CLEARED') AND id > ?1
                 ORDER BY id ASC",
            )?;
            let rows = stmt
                .query_map(params![since_id], row_to_directive)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }
}

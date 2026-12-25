//! Worktree designations, lease epoch fencing, and atomic hot-hot AI handoffs (V010).
//!
//! Models a physical standalone clone on a host (`(machine, path)` -> `worktree_id`)
//! shared by two or more persistent AI seats (e.g. a Gemini seat in `antigravity_gemini`
//! and a Claude seat in `claude`), guaranteeing at most one active lease holder at a
//! time via a monotonic `lease_epoch` fence and single-transaction ownership handoffs.

use super::{Database, now_ms};
use crate::error::ToolError;
use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

/// A seat (registered worker) bound to a shared worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSeat {
    pub worker_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_kind: Option<String>,
    pub last_heartbeat: i64,
}

/// A registered machine with a canonical lowercase name and optional aliases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub retired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Input payload for `register_machine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterMachineInput {
    pub name: String,
    #[serde(default)]
    pub aliases: Option<Vec<String>>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub retired: Option<bool>,
}

/// A registered project key and its coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Input payload for `register_project`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterProjectInput {
    pub key: String,
    #[serde(default)]
    pub coordinator: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// Input payload for `register_tree` (registers or updates a tree without a seat).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterTreeInput {
    pub machine: String,
    pub path: String,
    pub project: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub builds_in: Option<String>,
    #[serde(default)]
    pub can_push: Option<bool>,
    #[serde(default)]
    pub note: Option<String>,
}

/// Filter options for `list_worktrees_filtered`.
#[derive(Debug, Clone, Default)]
pub struct ListWorktreesFilter<'a> {
    pub machine: Option<&'a str>,
    pub project: Option<&'a str>,
    pub free: bool,
    pub include_retired: bool,
}

/// Stored worktree designation and current lease state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub id: String,
    pub machine: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builds_in: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_push: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub retired: bool,
    pub active_worker_id: Option<String>,
    pub pending_worker_id: Option<String>,
    pub lease_state: String,
    pub lease_epoch: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_requested_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_timeout_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<WorktreeSeat>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Stored handoff transition record between two seats on a shared worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandoff {
    pub id: i64,
    pub worktree_id: String,
    pub lease_epoch: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_worker_id: Option<String>,
    pub to_worker_id: String,
    pub task_ids: Vec<String>,
    pub status: String,
    pub unclean: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirty_files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub requested_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assumed_at: Option<i64>,
}

/// Piggybacked imperative instruction sent to the outgoing active seat when a swap is hammered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingHandoffNotice {
    pub worktree_id: String,
    pub to_worker: String,
    pub lease_epoch: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub instruction: String,
}

/// Summary of a worker's current worktree lease position (active vs standby vs unbound).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerLeasePosition {
    Unbound,
    Active {
        worktree_id: String,
        lease_epoch: i64,
        pending_handoff: Option<PendingHandoffNotice>,
    },
    Standby {
        worktree_id: String,
        active_worker_id: Option<String>,
        lease_epoch: i64,
    },
}

/// Input payload for binding a worker seat to a worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindWorktreeInput {
    pub worker_id: String,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub machine: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub pool: Option<String>,
    #[serde(default)]
    pub model_kind: Option<String>,
    /// Effort level the seat runs at (e.g. low, medium, high, xhigh, max).
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub make_active: Option<bool>,
}

/// Input payload for coordinator/monitor hot-hot AI swap (`swap_worktree` / `POST /api/worktrees/swap`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapWorktreeInput {
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub from_worker: Option<String>,
    #[serde(default)]
    pub to_worker: Option<String>,
    #[serde(default)]
    pub to_pool: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub timeout_s: Option<i64>,
}

/// Result of `swap_worktree`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapWorktreeResult {
    /// `"requested"` (waiting for outgoing AI's `handoff_ready`) or `"completed"` (flipped immediately).
    pub state: String,
    pub worktree: Worktree,
    pub handoff: WorktreeHandoff,
}

impl SwapWorktreeResult {
    /// Human-readable status line: says "switching ... requested" for a graceful pending hand-off,
    /// and "switched ..." only once the swap has actually flipped (forced or idle worktree).
    pub fn message(&self) -> String {
        let to = &self.handoff.to_worker_id;
        match (self.state.as_str(), self.handoff.from_worker_id.as_deref()) {
            ("requested", Some(from)) => {
                format!(
                    "switching {} ( {} -> {} ) requested",
                    self.worktree.id, from, to
                )
            }
            ("requested", None) => {
                format!("switching {} to {} requested", self.worktree.id, to)
            }
            (_, Some(from)) => {
                format!("switched {} ( {} -> {} )", self.worktree.id, from, to)
            }
            (_, None) => {
                format!("switched {} to {}", self.worktree.id, to)
            }
        }
    }
}

/// Input payload when outgoing AI declares `"I'm ready for handoff"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffReadyInput {
    pub worker_id: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub head_commit: Option<String>,
    #[serde(default)]
    pub dirty_files: Option<Vec<String>>,
    #[serde(default)]
    pub next_step: Option<String>,
}

/// Parse `(id, machine, path)` from flexible `BindWorktreeInput` combinations.
///
/// Accepts either explicit `(machine, path)` or compact `"machine:/abs/path"` /
/// `"winbox:C:\\dv\\alpha"` strings. Bare paths without a host prefix
/// default `machine` to `"local"`.
pub fn parse_worktree_spec(
    worktree: Option<&str>,
    machine: Option<&str>,
    path: Option<&str>,
) -> Result<(String, String, String)> {
    if let (Some(m), Some(p)) = (
        machine.map(str::trim).filter(|s| !s.is_empty()),
        path.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        let id = worktree
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("{}:{}", m, p));
        return Ok((id, m.to_string(), p.to_string()));
    }

    let raw = worktree
        .or(path)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolError::missing_field("worktree (or machine + path)"))?;

    // Distinguish `host:/path` or `host:C:\path` from bare Windows `C:\path` (1-letter drive).
    if let Some((lhs, rhs)) = raw.split_once(':')
        && lhs.len() > 1
        && !lhs.contains('/')
        && !lhs.contains('\\')
        && !rhs.trim().is_empty()
    {
        let m = machine
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(lhs.trim());
        let p = rhs.trim();
        return Ok((format!("{}:{}", m, p), m.to_string(), p.to_string()));
    }

    let m = machine
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local");
    Ok((format!("{}:{}", m, raw), m.to_string(), raw.to_string()))
}

fn row_to_handoff(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorktreeHandoff> {
    let task_ids_json: String = row.get(5)?;
    let dirty_json: Option<String> = row.get(10)?;
    Ok(WorktreeHandoff {
        id: row.get(0)?,
        worktree_id: row.get(1)?,
        lease_epoch: row.get(2)?,
        from_worker_id: row.get(3)?,
        to_worker_id: row.get(4)?,
        task_ids: serde_json::from_str(&task_ids_json).unwrap_or_default(),
        status: row.get(6)?,
        unclean: row.get::<_, i64>(7)? != 0,
        note: row.get(8)?,
        head_commit: row.get(9)?,
        dirty_files: dirty_json.and_then(|s| serde_json::from_str(&s).ok()),
        next_step: row.get(11)?,
        reason: row.get(12)?,
        requested_at: row.get(13)?,
        ready_at: row.get(14)?,
        assumed_at: row.get(15)?,
    })
}

fn row_to_machine(row: &rusqlite::Row<'_>) -> rusqlite::Result<Machine> {
    let aliases_json: String = row.get(1)?;
    Ok(Machine {
        name: row.get(0)?,
        aliases: serde_json::from_str(&aliases_json).unwrap_or_default(),
        retired: row.get::<_, i64>(2)? != 0,
        note: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        key: row.get(0)?,
        coordinator: row.get(1)?,
        note: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

/// Resolve `raw` against registered machines (case-insensitive match on canonical `name` or
/// `aliases`). When no machine is registered at all, returns `raw.trim()` unchanged so installs
/// that do not use the registry keep working as before.
pub(crate) fn resolve_machine_in_tx(conn: &Connection, raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolError::missing_field(field).into());
    }
    let mut stmt = conn.prepare("SELECT name, aliases, retired FROM machines ORDER BY name ASC")?;
    let rows: Vec<(String, Vec<String>, bool)> = stmt
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let aliases_json: String = row.get(1)?;
            let aliases: Vec<String> = serde_json::from_str(&aliases_json).unwrap_or_default();
            let retired = row.get::<_, i64>(2)? != 0;
            Ok((name, aliases, retired))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    if rows.is_empty() {
        return Ok(trimmed.to_string());
    }

    for (name, aliases, _retired) in &rows {
        if name.eq_ignore_ascii_case(trimmed)
            || aliases.iter().any(|a| a.eq_ignore_ascii_case(trimmed))
        {
            return Ok(name.clone());
        }
    }

    let known: Vec<&str> = rows.iter().map(|(name, _, _)| name.as_str()).collect();
    Err(ToolError::invalid_value(
        field,
        &format!(
            "Unknown machine '{}'. Known machines: {}",
            trimmed,
            known.join(", ")
        ),
    )
    .into())
}

/// Resolve `raw` against registered projects (case-insensitive match on `key`).
/// When no project is registered at all, returns `raw.trim()` unchanged.
fn resolve_project_in_tx(conn: &Connection, raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolError::missing_field(field).into());
    }
    let mut stmt = conn.prepare("SELECT key FROM projects ORDER BY key ASC")?;
    let keys: Vec<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    if keys.is_empty() {
        return Ok(trimmed.to_string());
    }

    for key in &keys {
        if key.eq_ignore_ascii_case(trimmed) {
            return Ok(key.clone());
        }
    }

    Err(ToolError::invalid_value(
        field,
        &format!(
            "Unknown project '{}'. Known projects: {}",
            trimmed,
            keys.join(", ")
        ),
    )
    .into())
}

fn load_worktree_in_tx(conn: &Connection, worktree_id: &str) -> Result<Option<Worktree>> {
    let wt_opt = conn
        .query_row(
            "SELECT id, machine, path, project, branch, builds_in, can_push, note, retired,
                    active_worker_id, pending_worker_id, lease_state, lease_epoch,
                    handoff_reason, handoff_requested_at, handoff_timeout_s, created_at, updated_at
             FROM worktrees WHERE id = ?1",
            params![worktree_id],
            |row| {
                let can_push_int: Option<i64> = row.get(6)?;
                Ok(Worktree {
                    id: row.get(0)?,
                    machine: row.get(1)?,
                    path: row.get(2)?,
                    project: row.get(3)?,
                    branch: row.get(4)?,
                    builds_in: row.get(5)?,
                    can_push: can_push_int.map(|v| v != 0),
                    note: row.get(7)?,
                    retired: row.get::<_, i64>(8)? != 0,
                    active_worker_id: row.get(9)?,
                    pending_worker_id: row.get(10)?,
                    lease_state: row.get(11)?,
                    lease_epoch: row.get(12)?,
                    handoff_reason: row.get(13)?,
                    handoff_requested_at: row.get(14)?,
                    handoff_timeout_s: row.get(15)?,
                    seats: Vec::new(),
                    created_at: row.get(16)?,
                    updated_at: row.get(17)?,
                })
            },
        )
        .optional()?;

    let Some(mut wt) = wt_opt else {
        return Ok(None);
    };

    let mut stmt = conn.prepare(
        "SELECT id, pool, model_kind, last_heartbeat
         FROM workers WHERE worktree_id = ?1
         ORDER BY registered_at ASC",
    )?;
    wt.seats = stmt
        .query_map(params![worktree_id], |row| {
            Ok(WorktreeSeat {
                worker_id: row.get(0)?,
                pool: row.get(1)?,
                model_kind: row.get(2)?,
                last_heartbeat: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Some(wt))
}

#[allow(clippy::too_many_arguments)]
fn complete_handoff_in_tx(
    conn: &Connection,
    worktree_id: &str,
    from_worker: Option<&str>,
    to_worker: &str,
    unclean: bool,
    note: Option<&str>,
    head_commit: Option<&str>,
    dirty_files: Option<&[String]>,
    next_step: Option<&str>,
    reason: Option<&str>,
    now: i64,
) -> Result<WorktreeHandoff> {
    let cur_epoch: i64 = conn.query_row(
        "SELECT lease_epoch FROM worktrees WHERE id = ?1",
        params![worktree_id],
        |r| r.get(0),
    )?;
    let new_epoch = cur_epoch + 1;

    // Transfer in-progress non-terminal, non-deleted tasks owned by `from_worker` (or orphaned on this worktree)
    let mut transferred_tasks: Vec<String> = Vec::new();
    if let Some(from) = from_worker
        && from != to_worker
    {
        let owned_tasks: Vec<(String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, status FROM tasks
                 WHERE worker_id = ?1 AND deleted_at IS NULL
                   AND status NOT IN ('completed', 'failed', 'cancelled')",
            )?;
            stmt.query_map(params![from], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?
        };

        let trans_reason = if unclean {
            format!("forced_handoff_from:{}", from)
        } else {
            format!("handoff_from:{}", from)
        };

        for (tid, status) in &owned_tasks {
            let open_transition: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT id, timestamp FROM task_sequence
                     WHERE task_id = ?1 AND end_timestamp IS NULL AND status IS NOT NULL
                     ORDER BY id DESC LIMIT 1",
                    params![tid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok();

            if let Some((open_id, start_ts)) = open_transition {
                conn.execute(
                    "UPDATE task_sequence SET end_timestamp = ?1 WHERE id = ?2",
                    params![now, open_id],
                )?;
                if status == "working" {
                    let elapsed = (now - start_ts).max(0);
                    conn.execute(
                        "UPDATE tasks SET time_actual_ms = COALESCE(time_actual_ms, 0) + ?1 WHERE id = ?2",
                        params![elapsed, tid],
                    )?;
                }
            }

            conn.execute(
                "INSERT INTO task_sequence (task_id, worker_id, status, reason, timestamp, concurrency)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1)",
                params![tid, to_worker, status, &trans_reason, now],
            )?;

            conn.execute(
                "UPDATE tasks SET worker_id = ?1, worktree_id = ?2, claimed_at = ?3, updated_at = ?3
                 WHERE id = ?4",
                params![to_worker, worktree_id, now, tid],
            )?;
            transferred_tasks.push(tid.clone());
        }

        // Transfer advisory file marks & exclusive locks atomically to `to_worker`
        let locked_files: Vec<String> = {
            let mut stmt = conn.prepare("SELECT file_path FROM file_locks WHERE worker_id = ?1")?;
            stmt.query_map(params![from], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        if !locked_files.is_empty() {
            conn.execute(
                "UPDATE claim_sequence SET end_timestamp = ?1
                 WHERE worker_id = ?2 AND end_timestamp IS NULL",
                params![now, from],
            )?;
            for fp in &locked_files {
                conn.execute(
                    "INSERT INTO claim_sequence (file_path, worker_id, event, reason, timestamp)
                     VALUES (?1, ?2, 'claimed', 'worktree_handoff', ?3)",
                    params![fp, to_worker, now],
                )?;
            }
            conn.execute(
                "UPDATE file_locks SET worker_id = ?1, locked_at = ?2 WHERE worker_id = ?3",
                params![to_worker, now, from],
            )?;
        }
    }

    // Flip the worktree lease atomically
    conn.execute(
        "UPDATE worktrees
         SET active_worker_id = ?1,
             pending_worker_id = NULL,
             lease_state = 'active',
             lease_epoch = ?2,
             handoff_reason = NULL,
             handoff_requested_at = NULL,
             handoff_timeout_s = NULL,
             updated_at = ?3
         WHERE id = ?4",
        params![to_worker, new_epoch, now, worktree_id],
    )?;

    let status_str = if unclean { "forced" } else { "ready" };
    let task_ids_json = serde_json::to_string(&transferred_tasks)?;
    let dirty_json = dirty_files.map(serde_json::to_string).transpose()?;

    // Update existing requested handoff row if present, else insert a new one
    let existing_req_id: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT id, reason FROM worktree_handoffs
             WHERE worktree_id = ?1 AND status = 'requested'
             ORDER BY id DESC LIMIT 1",
            params![worktree_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let handoff_id = if let Some((hid, prev_reason)) = existing_req_id {
        let final_reason = reason.map(String::from).or(prev_reason);
        conn.execute(
            "UPDATE worktree_handoffs
             SET lease_epoch = ?1,
                 from_worker_id = COALESCE(?2, from_worker_id),
                 to_worker_id = ?3,
                 task_ids = ?4,
                 status = ?5,
                 unclean = ?6,
                 note = ?7,
                 head_commit = ?8,
                 dirty_files = ?9,
                 next_step = ?10,
                 reason = ?11,
                 ready_at = ?12
             WHERE id = ?13",
            params![
                new_epoch,
                from_worker,
                to_worker,
                task_ids_json,
                status_str,
                i64::from(unclean),
                note,
                head_commit,
                dirty_json,
                next_step,
                final_reason,
                now,
                hid,
            ],
        )?;
        // Cancel any older stale requested rows on this worktree
        conn.execute(
            "UPDATE worktree_handoffs SET status = 'cancelled'
             WHERE worktree_id = ?1 AND status = 'requested' AND id != ?2",
            params![worktree_id, hid],
        )?;
        hid
    } else {
        conn.execute(
            "INSERT INTO worktree_handoffs (
                worktree_id, lease_epoch, from_worker_id, to_worker_id, task_ids,
                status, unclean, note, head_commit, dirty_files, next_step, reason,
                requested_at, ready_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
            params![
                worktree_id,
                new_epoch,
                from_worker,
                to_worker,
                task_ids_json,
                status_str,
                i64::from(unclean),
                note,
                head_commit,
                dirty_json,
                next_step,
                reason,
                now,
            ],
        )?;
        conn.last_insert_rowid()
    };

    let ev_type = if unclean {
        "handoff_forced"
    } else {
        "handoff_ready"
    };
    let ev_details = note.or(reason);
    conn.execute(
        "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![to_worker, from_worker, worktree_id, ev_type, ev_details, now],
    )?;

    let row = conn.query_row(
        "SELECT id, worktree_id, lease_epoch, from_worker_id, to_worker_id, task_ids,
                status, unclean, note, head_commit, dirty_files, next_step, reason,
                requested_at, ready_at, assumed_at
         FROM worktree_handoffs WHERE id = ?1",
        params![handoff_id],
        row_to_handoff,
    )?;

    Ok(row)
}

impl Database {
    /// Register or update a canonical machine name and its aliases (V022).
    pub fn register_machine(&self, input: &RegisterMachineInput) -> Result<Machine> {
        let name = input.name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err(ToolError::missing_field("name").into());
        }

        let normalized_aliases: Option<Vec<String>> = input.aliases.as_ref().map(|list| {
            let mut out = Vec::new();
            for raw in list {
                let a = raw.trim().to_ascii_lowercase();
                if !a.is_empty() && a != name && !out.contains(&a) {
                    out.push(a);
                }
            }
            out
        });

        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            // Check that none of the new aliases collide with another machine's canonical name or aliases.
            if let Some(ref aliases) = normalized_aliases
                && !aliases.is_empty()
            {
                let mut stmt = tx.prepare("SELECT name, aliases FROM machines WHERE name != ?1")?;
                let others: Vec<(String, Vec<String>)> = stmt
                    .query_map(params![&name], |r| {
                        let oname: String = r.get(0)?;
                        let ajson: String = r.get(1)?;
                        let oaliases: Vec<String> =
                            serde_json::from_str(&ajson).unwrap_or_default();
                        Ok((oname, oaliases))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                for a in aliases {
                    for (oname, oaliases) in &others {
                        if oname.eq_ignore_ascii_case(a)
                            || oaliases.iter().any(|oa| oa.eq_ignore_ascii_case(a))
                        {
                            return Err(ToolError::invalid_value(
                                "aliases",
                                &format!("Alias '{}' is already used by machine '{}'", a, oname),
                            )
                            .into());
                        }
                    }
                }
            }

            let existing: Option<Machine> = tx
                .query_row(
                    "SELECT name, aliases, retired, note, created_at, updated_at
                     FROM machines WHERE name = ?1",
                    params![&name],
                    row_to_machine,
                )
                .optional()?;

            if let Some(prev) = existing {
                let aliases_vec = normalized_aliases.unwrap_or(prev.aliases);
                let aliases_json = serde_json::to_string(&aliases_vec)?;
                let retired = input.retired.unwrap_or(prev.retired);
                let note = match input.note.as_deref() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => prev.note,
                };
                tx.execute(
                    "UPDATE machines
                     SET aliases = ?1, retired = ?2, note = ?3, updated_at = ?4
                     WHERE name = ?5",
                    params![aliases_json, i64::from(retired), note, now, &name],
                )?;
            } else {
                let aliases_vec = normalized_aliases.unwrap_or_default();
                let aliases_json = serde_json::to_string(&aliases_vec)?;
                let retired = input.retired.unwrap_or(false);
                let note = input
                    .note
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                tx.execute(
                    "INSERT INTO machines (name, aliases, retired, note, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![&name, aliases_json, i64::from(retired), note, now],
                )?;
            }

            let machine = tx.query_row(
                "SELECT name, aliases, retired, note, created_at, updated_at
                 FROM machines WHERE name = ?1",
                params![&name],
                row_to_machine,
            )?;
            tx.commit()?;
            Ok(machine)
        })
    }

    /// List registered machines (excluding retired machines unless `include_retired` is true).
    pub fn list_machines(&self, include_retired: bool) -> Result<Vec<Machine>> {
        self.with_conn(|conn| {
            let sql = if include_retired {
                "SELECT name, aliases, retired, note, created_at, updated_at
                 FROM machines ORDER BY name ASC"
            } else {
                "SELECT name, aliases, retired, note, created_at, updated_at
                 FROM machines WHERE retired = 0 ORDER BY name ASC"
            };
            let mut stmt = conn.prepare(sql)?;
            let list = stmt
                .query_map([], row_to_machine)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(list)
        })
    }

    /// Register or update a project key and its coordinator (V022).
    pub fn register_project(&self, input: &RegisterProjectInput) -> Result<Project> {
        let key = input.key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(ToolError::missing_field("key").into());
        }
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<Project> = tx
                .query_row(
                    "SELECT key, coordinator, note, created_at, updated_at
                     FROM projects WHERE key = ?1",
                    params![&key],
                    row_to_project,
                )
                .optional()?;

            if let Some(prev) = existing {
                let coordinator = match input.coordinator.as_deref() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => prev.coordinator,
                };
                let note = match input.note.as_deref() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => prev.note,
                };
                tx.execute(
                    "UPDATE projects SET coordinator = ?1, note = ?2, updated_at = ?3
                     WHERE key = ?4",
                    params![coordinator, note, now, &key],
                )?;
            } else {
                let coordinator = input
                    .coordinator
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let note = input
                    .note
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                tx.execute(
                    "INSERT INTO projects (key, coordinator, note, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?4)",
                    params![&key, coordinator, note, now],
                )?;
            }

            let project = tx.query_row(
                "SELECT key, coordinator, note, created_at, updated_at
                 FROM projects WHERE key = ?1",
                params![&key],
                row_to_project,
            )?;
            tx.commit()?;
            Ok(project)
        })
    }

    /// List all registered projects ordered by key.
    pub fn list_projects(&self) -> Result<Vec<Project>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT key, coordinator, note, created_at, updated_at
                 FROM projects ORDER BY key ASC",
            )?;
            let list = stmt
                .query_map([], row_to_project)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(list)
        })
    }

    /// Register a tree without binding any seat, or update its facts if `(machine, path)` already
    /// exists (V022). Validates `machine` and `project` against their registries once populated.
    pub fn register_tree(&self, input: &RegisterTreeInput) -> Result<Worktree> {
        let path = input.path.trim();
        if path.is_empty() {
            return Err(ToolError::missing_field("path").into());
        }
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let machine = resolve_machine_in_tx(&tx, &input.machine, "machine")?;
            let project = resolve_project_in_tx(&tx, &input.project, "project")?;
            let default_id = format!("{}:{}", machine, path);

            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM worktrees WHERE id = ?1 OR (machine = ?2 AND path = ?3) LIMIT 1",
                    params![&default_id, &machine, path],
                    |r| r.get(0),
                )
                .optional()?;

            let final_id = if let Some(eid) = existing_id {
                let prev = load_worktree_in_tx(&tx, &eid)?
                    .ok_or_else(|| anyhow!("Worktree '{}' disappeared during update", eid))?;
                let branch = match input.branch.as_deref() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => prev.branch,
                };
                let builds_in = match input.builds_in.as_deref() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => prev.builds_in,
                };
                let can_push = input.can_push.or(prev.can_push);
                let note = match input.note.as_deref() {
                    Some(s) => {
                        let t = s.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => prev.note,
                };
                tx.execute(
                    "UPDATE worktrees
                     SET project = ?1, branch = ?2, builds_in = ?3, can_push = ?4,
                         note = ?5, retired = 0, updated_at = ?6
                     WHERE id = ?7",
                    params![
                        &project,
                        branch,
                        builds_in,
                        can_push.map(i64::from),
                        note,
                        now,
                        &eid
                    ],
                )?;
                eid
            } else {
                let branch = input
                    .branch
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let builds_in = input
                    .builds_in
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let note = input
                    .note
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                tx.execute(
                    "INSERT INTO worktrees (
                        id, machine, path, project, branch, builds_in, can_push, note, retired,
                        active_worker_id, lease_state, lease_epoch, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, 'idle', 1, ?9, ?9)",
                    params![
                        &default_id,
                        &machine,
                        path,
                        &project,
                        branch,
                        builds_in,
                        input.can_push.map(i64::from),
                        note,
                        now
                    ],
                )?;
                default_id
            };

            let wt = load_worktree_in_tx(&tx, &final_id)?
                .ok_or_else(|| anyhow!("Worktree disappeared after register_tree"))?;
            tx.commit()?;
            Ok(wt)
        })
    }

    /// Take a tree out of service (`retired = 1`). Refused while any seat holds its lease
    /// (active or pending).
    pub fn retire_tree(&self, worktree: &str) -> Result<Worktree> {
        let spec = worktree.trim();
        if spec.is_empty() {
            return Err(ToolError::missing_field("worktree").into());
        }
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let mut row: Option<(String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT id, active_worker_id, pending_worker_id FROM worktrees WHERE id = ?1",
                    params![spec],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            if row.is_none()
                && let Ok((_, raw_machine, path)) = parse_worktree_spec(Some(spec), None, None)
            {
                let canonical = resolve_machine_in_tx(&tx, &raw_machine, "machine")?;
                let canonical_id = format!("{}:{}", canonical, path);
                row = tx
                    .query_row(
                        "SELECT id, active_worker_id, pending_worker_id FROM worktrees
                         WHERE id = ?1 OR (machine = ?2 AND path = ?3) LIMIT 1",
                        params![&canonical_id, &canonical, &path],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
            }

            let Some((wt_id, active, pending)) = row else {
                return Err(ToolError::invalid_value(
                    "worktree",
                    &format!("Worktree '{}' not found", spec),
                )
                .into());
            };

            if let Some(holder) = active.as_deref().or(pending.as_deref()) {
                return Err(ToolError::invalid_value(
                    "worktree",
                    &format!(
                        "Cannot retire worktree '{}': lease is currently held by '{}'",
                        wt_id, holder
                    ),
                )
                .into());
            }

            tx.execute(
                "UPDATE worktrees SET retired = 1, updated_at = ?1 WHERE id = ?2",
                params![now, &wt_id],
            )?;

            let wt = load_worktree_in_tx(&tx, &wt_id)?
                .ok_or_else(|| anyhow!("Worktree disappeared after retire_tree"))?;
            tx.commit()?;
            Ok(wt)
        })
    }

    /// Bind a worker seat to a shared worktree (auto-registering the worker and worktree if needed).
    /// If the worktree currently has no `active_worker_id` (and `make_active` is not `Some(false)`),
    /// this worker becomes the initial active holder; otherwise it joins as a parked standby seat.
    pub fn bind_worktree(&self, input: &BindWorktreeInput) -> Result<Worktree> {
        let wid = input.worker_id.trim();
        if wid.is_empty() {
            return Err(ToolError::missing_field("worker_id").into());
        }
        let (parsed_wt_id, raw_machine, path) = parse_worktree_spec(
            input.worktree.as_deref(),
            input.machine.as_deref(),
            input.path.as_deref(),
        )?;
        // A dropped seat comes back as it was, not with a bare row ( V021 ).
        self.revive_seat(wid)?;
        let pool = input
            .pool
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let model_kind = input
            .model_kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let effort = input
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_project = input
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let now = now_ms();

        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let machine = resolve_machine_in_tx(&tx, &raw_machine, "machine")?;
            let project: Option<String> = match raw_project {
                Some(p) => Some(resolve_project_in_tx(&tx, p, "project")?),
                None => None,
            };
            let wt_id = if parsed_wt_id == format!("{}:{}", raw_machine, path) {
                format!("{}:{}", machine, path)
            } else {
                parsed_wt_id
            };

            let initial_seq: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(id), 0) + 1 FROM claim_sequence",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(1);

            // A seat whose row this bind creates has joined ( recorded below, once bound ).
            let joined = !super::agents::seat_is_live(&tx, wid, now)?;

            tx.execute(
                "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat, last_claim_sequence, pool, model_kind, effort)
                 VALUES (?1, '[]', 1, ?2, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                     last_heartbeat = excluded.last_heartbeat,
                     pool = COALESCE(excluded.pool, workers.pool),
                     model_kind = COALESCE(excluded.model_kind, workers.model_kind),
                     effort = COALESCE(excluded.effort, workers.effort)",
                params![wid, now, initial_seq, pool, model_kind, effort],
            )?;

            // Resolve canonical worktree ID if (machine, path) already exists under an explicit slug
            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM worktrees WHERE id = ?1 OR (machine = ?2 AND path = ?3) LIMIT 1",
                    params![&wt_id, &machine, &path],
                    |r| r.get(0),
                )
                .optional()?;

            let final_wt_id = existing_id.unwrap_or(wt_id);

            tx.execute(
                "INSERT INTO worktrees (id, machine, path, project, active_worker_id, lease_state, lease_epoch, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, 'idle', 1, ?5, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                     project = COALESCE(excluded.project, worktrees.project),
                     updated_at = excluded.updated_at",
                params![&final_wt_id, &machine, &path, project, now],
            )?;

            tx.execute(
                "UPDATE workers SET worktree_id = ?1 WHERE id = ?2",
                params![&final_wt_id, wid],
            )?;

            let current_active: Option<String> = tx.query_row(
                "SELECT active_worker_id FROM worktrees WHERE id = ?1",
                params![&final_wt_id],
                |r| r.get(0),
            )?;

            let should_activate = match input.make_active {
                Some(true) => current_active.is_none() || current_active.as_deref() == Some(wid),
                Some(false) => false,
                None => current_active.is_none(),
            };

            if should_activate && current_active.as_deref() != Some(wid) {
                tx.execute(
                    "UPDATE worktrees SET active_worker_id = ?1, lease_state = 'active', updated_at = ?2
                     WHERE id = ?3",
                    params![wid, now, &final_wt_id],
                )?;
            }

            if joined {
                super::agents::insert_joined_event(&tx, wid, now)?;
            }

            let wt = load_worktree_in_tx(&tx, &final_wt_id)?
                .ok_or_else(|| anyhow!("Worktree disappeared after bind"))?;
            tx.commit()?;
            Ok(wt)
        })
    }

    /// List registered worktrees (optionally filtered by `machine` or `project`; excludes retired).
    pub fn list_worktrees(
        &self,
        machine: Option<&str>,
        project: Option<&str>,
    ) -> Result<Vec<Worktree>> {
        self.list_worktrees_filtered(&ListWorktreesFilter {
            machine,
            project,
            free: false,
            include_retired: false,
        })
    }

    /// List registered worktrees with full registry filtering (`machine`, `project`, `free`,
    /// `include_retired`). Validates `machine` and `project` filters against the registries when
    /// populated.
    pub fn list_worktrees_filtered(
        &self,
        filter: &ListWorktreesFilter<'_>,
    ) -> Result<Vec<Worktree>> {
        self.with_conn(|conn| {
            let mut sql = String::from("SELECT id FROM worktrees WHERE 1=1");
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if let Some(m) = filter.machine.map(str::trim).filter(|s| !s.is_empty()) {
                let canonical = resolve_machine_in_tx(conn, m, "machine")?;
                sql.push_str(" AND machine = ?");
                values.push(Box::new(canonical));
            }
            if let Some(p) = filter.project.map(str::trim).filter(|s| !s.is_empty()) {
                let canonical = resolve_project_in_tx(conn, p, "project")?;
                sql.push_str(" AND project = ?");
                values.push(Box::new(canonical));
            }
            if filter.free {
                sql.push_str(
                    " AND retired = 0 AND active_worker_id IS NULL AND pending_worker_id IS NULL",
                );
            } else if !filter.include_retired {
                sql.push_str(" AND retired = 0");
            }
            sql.push_str(" ORDER BY id ASC");

            let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v.as_ref()).collect();
            let mut stmt = conn.prepare(&sql)?;
            let ids: Vec<String> = stmt
                .query_map(refs.as_slice(), |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;

            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(wt) = load_worktree_in_tx(conn, &id)? {
                    out.push(wt);
                }
            }
            Ok(out)
        })
    }

    /// Return the filesystem path of the worktree `worker_id` is bound to, if any.
    pub fn get_worker_worktree_path(&self, worker_id: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let path: Option<String> = conn
                .query_row(
                    "SELECT wt.path FROM workers w
                     INNER JOIN worktrees wt ON w.worktree_id = wt.id
                     WHERE w.id = ?1",
                    params![worker_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(path)
        })
    }

    /// Return the quota `pool` configured on `worker_id`, if any.
    pub fn get_worker_pool(&self, worker_id: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let pool: Option<Option<String>> = conn
                .query_row(
                    "SELECT pool FROM workers WHERE id = ?1",
                    params![worker_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(pool.flatten())
        })
    }

    /// The seat asking takes the tree it is bound to when nobody holds it and nobody is promised it. A seat bound
    /// while the tree's last holder was still registered stands by; when that one left, nothing gave it the tree, and
    /// it stood idle on "standby, active holder: none" ( neon8-linux-invalid, 2026-12-25 ).
    pub fn take_free_worktree(&self, worker_id: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let taken = conn.execute(
                "UPDATE worktrees SET active_worker_id = ?1, lease_state = 'active', updated_at = ?2
                 WHERE id = (SELECT worktree_id FROM workers WHERE id = ?1)
                   AND active_worker_id IS NULL AND pending_worker_id IS NULL AND lease_state = 'idle'
                   AND retired = 0",
                params![worker_id, now_ms()],
            )?;
            Ok(taken > 0)
        })
    }

    /// Inspect `worker_id`'s current lease position (unbound, active, or standby).
    pub fn get_worker_lease_position(&self, worker_id: &str) -> Result<WorkerLeasePosition> {
        struct LeaseQueryRow {
            wt_id: String,
            active: Option<String>,
            pending: Option<String>,
            state: String,
            epoch: i64,
            reason: Option<String>,
        }

        self.with_conn(|conn| {
            let row: Option<LeaseQueryRow> = conn
                .query_row(
                    "SELECT wt.id, wt.active_worker_id, wt.pending_worker_id, wt.lease_state,
                            wt.lease_epoch, wt.handoff_reason
                     FROM workers w
                     INNER JOIN worktrees wt ON w.worktree_id = wt.id
                     WHERE w.id = ?1",
                    params![worker_id],
                    |r| {
                        Ok(LeaseQueryRow {
                            wt_id: r.get(0)?,
                            active: r.get(1)?,
                            pending: r.get(2)?,
                            state: r.get(3)?,
                            epoch: r.get(4)?,
                            reason: r.get(5)?,
                        })
                    },
                )
                .optional()?;

            let Some(LeaseQueryRow {
                wt_id,
                active,
                pending,
                state,
                epoch,
                reason,
            }) = row
            else {
                return Ok(WorkerLeasePosition::Unbound);
            };

            if active.as_deref() == Some(worker_id) {
                let pending_handoff = if state == "handoff_pending" {
                    let to = pending.unwrap_or_else(|| "standby".to_string());
                    Some(PendingHandoffNotice {
                        worktree_id: wt_id.clone(),
                        to_worker: to.clone(),
                        lease_epoch: epoch,
                        reason,
                        instruction: format!(
                            "Hot-swap requested to '{}': stop edits/builds now, call report(task_id=..., handoff_ready=true, summary='<dirty files, last gate, next step>'), then arm your waiter.",
                            to
                        ),
                    })
                } else {
                    None
                };
                Ok(WorkerLeasePosition::Active {
                    worktree_id: wt_id,
                    lease_epoch: epoch,
                    pending_handoff,
                })
            } else {
                Ok(WorkerLeasePosition::Standby {
                    worktree_id: wt_id,
                    active_worker_id: active,
                    lease_epoch: epoch,
                })
            }
        })
    }

    /// Enforce that `worker_id` is allowed to mutate worktree-scoped state.
    /// Returns `Err(ToolError::WorktreeNotActiveHolder)` if bound to a worktree held by another seat,
    /// or `Ok(Some(PendingHandoffNotice))` if active while a swap is pending.
    pub fn check_worker_write_fence(
        &self,
        worker_id: &str,
    ) -> Result<Option<PendingHandoffNotice>> {
        self.take_free_worktree(worker_id)?;
        match self.get_worker_lease_position(worker_id)? {
            WorkerLeasePosition::Unbound => Ok(None),
            WorkerLeasePosition::Active {
                pending_handoff, ..
            } => Ok(pending_handoff),
            WorkerLeasePosition::Standby {
                worktree_id,
                active_worker_id,
                lease_epoch,
            } => Err(ToolError::worktree_not_active(
                &worktree_id,
                active_worker_id.as_deref(),
                lease_epoch,
            )
            .into()),
        }
    }

    /// Initiate (or force-complete) a zero-negotiation hot-hot AI swap on a worktree.
    pub fn swap_worktree(&self, input: &SwapWorktreeInput) -> Result<SwapWorktreeResult> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            // 1. Resolve target worktree by explicit `worktree` ID or `from_worker`'s binding
            let wt_id: String = if let Some(ref w) = input
                .worktree
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tx.query_row(
                    "SELECT id FROM worktrees WHERE id = ?1",
                    params![w],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| ToolError::invalid_value("worktree", &format!("Worktree '{}' not found", w)))?
            } else if let Some(ref fw) = input
                .from_worker
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                tx.query_row(
                    "SELECT worktree_id FROM workers WHERE id = ?1 AND worktree_id IS NOT NULL",
                    params![fw],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    ToolError::invalid_value(
                        "from_worker",
                        &format!("Worker '{}' is not bound to any worktree", fw),
                    )
                })?
            } else {
                return Err(ToolError::missing_field("worktree or from_worker").into());
            };

            let current_active: Option<String> = tx.query_row(
                "SELECT active_worker_id FROM worktrees WHERE id = ?1",
                params![&wt_id],
                |r| r.get(0),
            )?;

            if let Some(ref expected_from) = input
                .from_worker
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && current_active.as_deref() != Some(*expected_from)
                && !input.force
            {
                return Err(ToolError::invalid_value(
                    "from_worker",
                    &format!(
                        "Worktree '{}' active holder is '{:?}', not '{}'",
                        wt_id, current_active, expected_from
                    ),
                )
                .into());
            }

            // 2. Resolve incoming `to_worker` (explicit ID or standby seat matching `to_pool`)
            let to_worker: String = if let Some(tw) = input
                .to_worker
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                // Auto-register and bind `tw` to this worktree if not yet bound
                let initial_seq: i64 = tx
                    .query_row(
                        "SELECT COALESCE(MAX(id), 0) + 1 FROM claim_sequence",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                let pool_hint = input
                    .to_pool
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                tx.execute(
                    "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat, last_claim_sequence, worktree_id, pool)
                     VALUES (?1, '[]', 1, ?2, ?2, ?3, ?4, ?5)
                     ON CONFLICT(id) DO UPDATE SET
                         worktree_id = excluded.worktree_id,
                         pool = COALESCE(excluded.pool, workers.pool)",
                    params![tw, now, initial_seq, &wt_id, pool_hint],
                )?;
                tw.to_string()
            } else if let Some(pool) = input
                .to_pool
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let exclude = current_active.as_deref().unwrap_or("");
                tx.query_row(
                    "SELECT id FROM workers
                     WHERE worktree_id = ?1 AND pool = ?2 AND id != ?3
                     ORDER BY last_heartbeat DESC LIMIT 1",
                    params![&wt_id, pool, exclude],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    ToolError::invalid_value(
                        "to_pool",
                        &format!(
                            "No standby worker bound to worktree '{}' with pool '{}'",
                            wt_id, pool
                        ),
                    )
                })?
            } else {
                return Err(ToolError::missing_field("to_worker or to_pool").into());
            };

            if current_active.as_deref() == Some(to_worker.as_str()) {
                return Err(ToolError::invalid_value(
                    "to_worker",
                    &format!("Worker '{}' is already the active holder of '{}'", to_worker, wt_id),
                )
                .into());
            }

            // 3. Immediate flip if idle (`current_active` is None) or `force == true`
            if current_active.is_none() || input.force {
                let unclean = input.force && current_active.is_some();
                let handoff = complete_handoff_in_tx(
                    &tx,
                    &wt_id,
                    current_active.as_deref(),
                    &to_worker,
                    unclean,
                    None,
                    None,
                    None,
                    None,
                    input.reason.as_deref(),
                    now,
                )?;
                let wt = load_worktree_in_tx(&tx, &wt_id)?
                    .ok_or_else(|| anyhow!("Worktree missing after swap"))?;
                tx.commit()?;
                return Ok(SwapWorktreeResult {
                    state: "completed".to_string(),
                    worktree: wt,
                    handoff,
                });
            }

            // 4. Graceful hammered request: transition worktree to `handoff_pending`
            let from = current_active.as_deref();
            let cur_epoch: i64 = tx.query_row(
                "SELECT lease_epoch FROM worktrees WHERE id = ?1",
                params![&wt_id],
                |r| r.get(0),
            )?;
            let timeout_s = input.timeout_s.filter(|&t| t > 0);

            tx.execute(
                "UPDATE worktrees
                 SET pending_worker_id = ?1,
                     lease_state = 'handoff_pending',
                     handoff_reason = ?2,
                     handoff_requested_at = ?3,
                     handoff_timeout_s = ?4,
                     updated_at = ?3
                 WHERE id = ?5",
                params![&to_worker, &input.reason, now, timeout_s, &wt_id],
            )?;

            // Cancel any superseded requested rows on this worktree
            tx.execute(
                "UPDATE worktree_handoffs SET status = 'cancelled'
                 WHERE worktree_id = ?1 AND status = 'requested'",
                params![&wt_id],
            )?;

            tx.execute(
                "INSERT INTO worktree_handoffs (
                    worktree_id, lease_epoch, from_worker_id, to_worker_id, task_ids,
                    status, unclean, reason, requested_at
                 ) VALUES (?1, ?2, ?3, ?4, '[]', 'requested', 0, ?5, ?6)",
                params![&wt_id, cur_epoch, from, &to_worker, &input.reason, now],
            )?;
            let hid = tx.last_insert_rowid();

            tx.execute(
                "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
                 VALUES (?1, ?2, ?3, 'handoff_requested', ?4, ?5)",
                params![&to_worker, from, &wt_id, &input.reason, now],
            )?;

            let handoff = tx.query_row(
                "SELECT id, worktree_id, lease_epoch, from_worker_id, to_worker_id, task_ids,
                        status, unclean, note, head_commit, dirty_files, next_step, reason,
                        requested_at, ready_at, assumed_at
                 FROM worktree_handoffs WHERE id = ?1",
                params![hid],
                row_to_handoff,
            )?;
            let wt = load_worktree_in_tx(&tx, &wt_id)?
                .ok_or_else(|| anyhow!("Worktree missing after swap request"))?;

            tx.commit()?;
            Ok(SwapWorktreeResult {
                state: "requested".to_string(),
                worktree: wt,
                handoff,
            })
        })
    }

    /// Complete a hot-hot handoff when the outgoing active worker declares `"I'm ready for handoff"`.
    /// Atomically bumps `lease_epoch`, flips `active_worker_id`, transfers active tasks & file marks,
    /// stores the transition summary, and emits `handoff_ready` to wake the incoming seat.
    pub fn complete_worktree_handoff(&self, input: &HandoffReadyInput) -> Result<WorktreeHandoff> {
        let now = now_ms();
        let wid = input.worker_id.trim();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let wt_row: Option<(String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT wt.id, wt.active_worker_id, wt.pending_worker_id
                     FROM workers w
                     INNER JOIN worktrees wt ON w.worktree_id = wt.id
                     WHERE w.id = ?1",
                    params![wid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            let Some((wt_id, active, pending)) = wt_row else {
                return Err(ToolError::invalid_value(
                    "worker_id",
                    &format!("Worker '{}' is not bound to any worktree", wid),
                )
                .into());
            };

            if active.as_deref() != Some(wid) {
                let epoch: i64 = tx.query_row(
                    "SELECT lease_epoch FROM worktrees WHERE id = ?1",
                    params![&wt_id],
                    |r| r.get(0),
                )?;
                return Err(
                    ToolError::worktree_not_active(&wt_id, active.as_deref(), epoch).into(),
                );
            }

            // Target is `pending_worker_id` if a swap was requested, else the sole/most-recent standby peer
            let to_worker: String = match pending {
                Some(pw) => pw,
                None => tx
                    .query_row(
                        "SELECT id FROM workers
                         WHERE worktree_id = ?1 AND id != ?2
                         ORDER BY last_heartbeat DESC LIMIT 1",
                        params![&wt_id, wid],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        ToolError::invalid_value(
                            "handoff_ready",
                            &format!(
                                "No pending or standby peer worker is bound to worktree '{}'",
                                wt_id
                            ),
                        )
                    })?,
            };

            let handoff = complete_handoff_in_tx(
                &tx,
                &wt_id,
                Some(wid),
                &to_worker,
                false,
                input.note.as_deref(),
                input.head_commit.as_deref(),
                input.dirty_files.as_deref(),
                input.next_step.as_deref(),
                None,
                now,
            )?;

            tx.commit()?;
            Ok(handoff)
        })
    }

    /// Atomically mark any unassumed `'ready'`/`'forced'` handoff for `worker_id` as `'assumed'`
    /// and return its takeover package so the incoming AI starts with full transition context.
    pub fn assume_pending_handoff(&self, worker_id: &str) -> Result<Option<WorktreeHandoff>> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let handoff_opt = tx
                .query_row(
                    "SELECT h.id, h.worktree_id, h.lease_epoch, h.from_worker_id, h.to_worker_id,
                            h.task_ids, h.status, h.unclean, h.note, h.head_commit, h.dirty_files,
                            h.next_step, h.reason, h.requested_at, h.ready_at, h.assumed_at
                     FROM worktree_handoffs h
                     INNER JOIN worktrees wt ON wt.id = h.worktree_id
                     WHERE h.to_worker_id = ?1
                       AND h.status IN ('ready', 'forced')
                       AND wt.active_worker_id = ?1
                     ORDER BY h.id DESC LIMIT 1",
                    params![worker_id],
                    row_to_handoff,
                )
                .optional()?;

            let Some(mut handoff) = handoff_opt else {
                return Ok(None);
            };

            tx.execute(
                "UPDATE worktree_handoffs
                 SET status = 'assumed', assumed_at = ?1
                 WHERE worktree_id = ?2 AND to_worker_id = ?3 AND status IN ('ready', 'forced')",
                params![now, &handoff.worktree_id, worker_id],
            )?;

            tx.execute(
                "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
                 VALUES (?1, ?2, ?3, 'handoff_assumed', ?4, ?5)",
                params![
                    worker_id,
                    &handoff.from_worker_id,
                    &handoff.worktree_id,
                    &handoff.note,
                    now
                ],
            )?;

            handoff.status = "assumed".to_string();
            handoff.assumed_at = Some(now);
            tx.commit()?;
            Ok(Some(handoff))
        })
    }

    /// Auto-escalate any `handoff_pending` worktrees whose `handoff_timeout_s` has elapsed
    /// into an immediate forced swap (`unclean = true`).
    pub fn escalate_expired_handoffs(&self) -> Result<usize> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let expired: Vec<(String, Option<String>, String, Option<String>)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, active_worker_id, pending_worker_id, handoff_reason
                     FROM worktrees
                     WHERE lease_state = 'handoff_pending'
                       AND pending_worker_id IS NOT NULL
                       AND handoff_timeout_s IS NOT NULL
                       AND handoff_requested_at IS NOT NULL
                       AND (handoff_requested_at + handoff_timeout_s * 1000) <= ?1",
                )?;
                stmt.query_map(params![now], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
            };

            let count = expired.len();
            for (wt_id, from_w, to_w, reason) in expired {
                let timeout_reason = match reason {
                    Some(r) => format!("{} (handoff timeout escalated)", r),
                    None => "handoff timeout escalated".to_string(),
                };
                complete_handoff_in_tx(
                    &tx,
                    &wt_id,
                    from_w.as_deref(),
                    &to_w,
                    true,
                    None,
                    None,
                    None,
                    None,
                    Some(&timeout_reason),
                    now,
                )?;
            }
            tx.commit()?;
            Ok(count)
        })
    }
}

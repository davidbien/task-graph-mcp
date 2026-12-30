//! Worker CRUD operations.

use super::{Database, now_ms};
use crate::config::IdsConfig;
use crate::types::{CleanupSummary, DisconnectSummary, Worker};
use anyhow::{Result, anyhow};
use petname::{Generator, Petnames};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Immutable lifecycle or handoff event recorded in `worker_events` (V010).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WorkerEventRecord {
    pub id: i64,
    pub worker_id: String,
    pub peer_worker_id: Option<String>,
    pub worktree_id: Option<String>,
    pub event_type: String,
    pub details: Option<String>,
    pub timestamp: i64,
}

/// Maximum length for worker IDs (4-word petnames can be ~50 chars).
pub const MAX_WORKER_ID_LEN: usize = 64;

/// Generate a petname-based agent ID using the large wordlist with configured case style.
/// With 4 words from a large wordlist, collisions are extremely unlikely.
fn generate_agent_id(ids_config: &IdsConfig) -> String {
    let words = ids_config.agent_id_words;
    let case = ids_config.agent_id_case;

    // Generate with hyphen separator first (petname's default format)
    let base = Petnames::medium()
        .generate_one(words, "-")
        .unwrap_or_else(|| format!("worker-{}", now_ms()));

    // Convert to desired case
    case.convert(&base)
}

/// Parse overlays JSON from DB (nullable TEXT column) into Vec<String>.
fn parse_overlays(overlays_json: &Option<String>) -> Vec<String> {
    overlays_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

/// Insert a `joined` worker event for `worker_id`, its details a JSON object of the seat's
/// `model`, `effort`, `tags` and bound worktree's `project` ( the worktree goes in `worktree_id` ).
/// Does nothing when the seat has no row.
pub(crate) fn insert_joined_event(conn: &Connection, worker_id: &str, now: i64) -> Result<()> {
    type JoinRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<JoinRow> = conn
        .query_row(
            "SELECT w.tags, w.model_kind, w.effort, w.worktree_id, wt.project
             FROM workers w LEFT JOIN worktrees wt ON wt.id = w.worktree_id
             WHERE w.id = ?1",
            params![worker_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((tags_json, model, effort, worktree_id, project)) = row else {
        return Ok(());
    };
    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
    let details = serde_json::json!({
        "model": model,
        "effort": effort,
        "tags": tags,
        "project": project,
    });
    conn.execute(
        "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
         VALUES (?1, NULL, ?2, 'joined', ?3, ?4)",
        params![worker_id, worktree_id, details.to_string(), now],
    )?;
    Ok(())
}

/// Whether `worker_id` has a row that is live, for deciding whether a (re)registration is a join:
/// `false` when there is no row ( a new seat, or one evicted ) or its heartbeat is older than
/// [`SEAT_DOWN_AFTER_MS`] ( a down seat kept bound to its tree, coming back, e.g. after a reboot ).
pub(crate) fn seat_is_live(conn: &Connection, worker_id: &str, now: i64) -> Result<bool> {
    let hb: Option<i64> = conn
        .query_row(
            "SELECT last_heartbeat FROM workers WHERE id = ?1",
            params![worker_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(hb.is_some_and(|hb| now - hb <= crate::types::SEAT_DOWN_AFTER_MS))
}

/// Internal helper to get a worker using an existing connection (avoids deadlock).
fn get_worker_internal(conn: &Connection, worker_id: &str) -> Result<Option<Worker>> {
    let mut stmt = conn.prepare(
        "SELECT id, tags, max_claims, registered_at, last_heartbeat, last_status, last_phase, last_task_id, workflow, overlays
         FROM workers WHERE id = ?1",
    )?;

    let result = stmt.query_row(params![worker_id], |row| {
        let id: String = row.get(0)?;
        let tags_json: String = row.get(1)?;
        let max_claims: i32 = row.get(2)?;
        let registered_at: i64 = row.get(3)?;
        let last_heartbeat: i64 = row.get(4)?;
        let last_status: Option<String> = row.get(5)?;
        let last_phase: Option<String> = row.get(6)?;
        let last_task_id: Option<String> = row.get(7)?;
        let workflow: Option<String> = row.get(8)?;
        let overlays_json: Option<String> = row.get(9)?;

        Ok((
            id,
            tags_json,
            max_claims,
            registered_at,
            last_heartbeat,
            last_status,
            last_phase,
            last_task_id,
            workflow,
            overlays_json,
        ))
    });

    match result {
        Ok((
            id,
            tags_json,
            max_claims,
            registered_at,
            last_heartbeat,
            last_status,
            last_phase,
            last_task_id,
            workflow,
            overlays_json,
        )) => {
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let overlays = parse_overlays(&overlays_json);
            Ok(Some(Worker {
                id,
                tags,
                max_claims,
                registered_at,
                last_heartbeat,
                last_status,
                last_phase,
                last_task_id,
                workflow,
                overlays,
            }))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Database {
    /// Register a new worker.
    ///
    /// If `worker_id` is provided, it must be at most 36 characters.
    /// If not provided, a human-readable petname will be generated (e.g., "happy-turtle").
    /// If `force` is true and the worker already exists, it will be re-registered
    /// (useful for stuck worker recovery).
    /// If `workflow` is provided, the worker will use that named workflow (e.g., "swarm" for workflow-swarm.yaml).
    /// If `overlays` is provided, those overlays will be applied on top of the workflow.
    #[allow(clippy::too_many_arguments)]
    pub fn register_worker(
        &self,
        worker_id: Option<String>,
        tags: Vec<String>,
        force: bool,
        ids_config: &IdsConfig,
        workflow: Option<String>,
        overlays: Vec<String>,
        max_claims: Option<i32>,
    ) -> Result<Worker> {
        self.register_worker_created(
            worker_id, tags, force, ids_config, workflow, overlays, max_claims,
        )
        .map(|(worker, _)| worker)
    }

    /// As [`Database::register_worker`], also saying whether the seat joined: its row was created, or it was down
    /// ( `true`: a new seat, or one back after a stale eviction deleted its row ) or only
    /// refreshed by a `force` reconnect of a seat that is still registered ( `false` ).
    #[allow(clippy::too_many_arguments)]
    pub fn register_worker_created(
        &self,
        worker_id: Option<String>,
        tags: Vec<String>,
        force: bool,
        ids_config: &IdsConfig,
        workflow: Option<String>,
        overlays: Vec<String>,
        max_claims: Option<i32>,
    ) -> Result<(Worker, bool)> {
        // Validate user-provided ID upfront (before acquiring connection)
        let provided_id = match worker_id {
            Some(id) => {
                if id.len() > MAX_WORKER_ID_LEN {
                    return Err(anyhow!(
                        "Worker ID must be at most {} characters, got {}",
                        MAX_WORKER_ID_LEN,
                        id.len()
                    ));
                }
                if id.is_empty() {
                    return Err(anyhow!("Worker ID cannot be empty"));
                }
                Some(id)
            }
            None => None,
        };
        let now = now_ms();
        let max_claims = match max_claims {
            Some(0) => i32::MAX, // 0 means unlimited
            Some(n) => n,
            None => 1, // Default to 1 concurrent claim
        };
        let tags_json = serde_json::to_string(&tags)?;
        let overlays_json = if overlays.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&overlays)?)
        };

        self.with_conn(|conn| {
            // Generate ID (with 4+ words from a large wordlist, collisions are extremely unlikely)
            let id = match provided_id {
                Some(id) => id,
                None => generate_agent_id(ids_config),
            };

            // Check if worker ID already exists
            let exists: bool = conn
                .query_row("SELECT 1 FROM workers WHERE id = ?1", params![&id], |_| Ok(true))
                .unwrap_or(false);
            // A join: no row, or a row whose seat was down ( back after a reboot )
            let joined = !seat_is_live(conn, &id, now)?;

            // Get current max claim sequence + 1 to initialize poll position.
            // This ensures first poll returns empty (no events since registration).
            // The +1 is needed because we now query with `id >= last_seq`.
            let current_max_sequence: i64 = conn
                .query_row("SELECT COALESCE(MAX(id), 0) FROM claim_sequence", [], |row| row.get(0))
                .unwrap_or(0);
            let initial_sequence = current_max_sequence + 1;

            if exists {
                if force {
                    // Force reconnection: update existing worker and reset poll position, including workflow and overlays
                    conn.execute(
                        "UPDATE workers SET tags = ?1, max_claims = ?2, last_heartbeat = ?3, last_claim_sequence = ?4, workflow = ?5, overlays = ?6 WHERE id = ?7",
                        params![tags_json, max_claims, now, initial_sequence, &workflow, &overlays_json, &id],
                    )?;
                } else {
                    return Err(anyhow!("Worker ID '{}' already registered. Use force=true to reconnect.", id));
                }
            } else {
                conn.execute(
                    "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat, last_claim_sequence, workflow, overlays)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![&id, tags_json, max_claims, now, now, initial_sequence, &workflow, &overlays_json],
                )?;
            }

            Ok((
                Worker {
                    id,
                    tags,
                    max_claims,
                    registered_at: now,
                    last_heartbeat: now,
                    last_status: None,
                    last_phase: None,
                    last_task_id: None,
                    workflow,
                    overlays,
                },
                joined,
            ))
        })
    }

    /// Record that a seat joined: a `joined` row in `worker_events`, carrying the seat's model,
    /// effort, tags and the worktree/project it is bound to. Call it once, when the seat's row was
    /// created ( see [`Database::register_worker_created`] ), not on a reconnect of a live seat.
    pub fn record_worker_joined(&self, worker_id: &str) -> Result<()> {
        self.with_conn(|conn| insert_joined_event(conn, worker_id, now_ms()))
    }

    /// Get a worker by ID.
    pub fn get_worker(&self, worker_id: &str) -> Result<Option<Worker>> {
        self.with_conn(|conn| get_worker_internal(conn, worker_id))
    }

    /// Check if a worker exists. Returns error if not found.
    pub fn require_worker(&self, worker_id: &str) -> Result<Worker> {
        self.get_worker(worker_id)?
            .ok_or_else(|| anyhow::anyhow!("Worker {} not found", worker_id))
    }

    /// Update a worker.
    pub fn update_worker(
        &self,
        worker_id: &str,
        tags: Option<Vec<String>>,
        max_claims: Option<i32>,
    ) -> Result<Worker> {
        self.with_conn(|conn| {
            let worker =
                get_worker_internal(conn, worker_id)?.ok_or_else(|| anyhow!("Worker not found"))?;

            let new_tags = tags.unwrap_or(worker.tags.clone());
            let new_max_claims = max_claims.unwrap_or(worker.max_claims);
            let tags_json = serde_json::to_string(&new_tags)?;

            conn.execute(
                "UPDATE workers SET tags = ?1, max_claims = ?2 WHERE id = ?3",
                params![tags_json, new_max_claims, worker_id],
            )?;

            Ok(Worker {
                id: worker_id.to_string(),
                tags: new_tags,
                max_claims: new_max_claims,
                registered_at: worker.registered_at,
                last_heartbeat: worker.last_heartbeat,
                last_status: worker.last_status,
                last_phase: worker.last_phase,
                last_task_id: worker.last_task_id,
                workflow: worker.workflow,
                overlays: worker.overlays,
            })
        })
    }

    /// Update only the overlays for a worker.
    pub fn update_worker_overlays(&self, worker_id: &str, overlays: Vec<String>) -> Result<Worker> {
        let overlays_json = if overlays.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&overlays)?)
        };

        self.with_conn(|conn| {
            let updated = conn.execute(
                "UPDATE workers SET overlays = ?1 WHERE id = ?2",
                params![overlays_json, worker_id],
            )?;

            if updated == 0 {
                return Err(anyhow!("Worker not found"));
            }

            get_worker_internal(conn, worker_id)?
                .ok_or_else(|| anyhow!("Worker not found after update"))
        })
    }

    /// Update worker's last seen state (status and phase) for transition prompt tracking.
    /// Returns the previous state (old_status, old_phase) for prompt calculation.
    pub fn update_worker_state(
        &self,
        worker_id: &str,
        new_status: Option<&str>,
        new_phase: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<(Option<String>, Option<String>)> {
        self.with_conn(|conn| {
            // Get current state
            let (old_status, old_phase): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT last_status, last_phase FROM workers WHERE id = ?1",
                    params![worker_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => anyhow!("Worker not found"),
                    e => e.into(),
                })?;

            // Update to new state (including last_task_id for per-task tracking)
            conn.execute(
                "UPDATE workers SET last_status = ?1, last_phase = ?2, last_task_id = ?3 WHERE id = ?4",
                params![new_status, new_phase, task_id, worker_id],
            )?;

            Ok((old_status, old_phase))
        })
    }

    /// Update worker heartbeat.
    pub fn heartbeat(
        &self,
        worker_id: &str,
        states_config: &crate::config::StatesConfig,
    ) -> Result<i32> {
        let now = now_ms();

        self.with_conn(|conn| {
            let updated = conn.execute(
                "UPDATE workers SET last_heartbeat = ?1 WHERE id = ?2",
                params![now, worker_id],
            )?;

            if updated == 0 {
                return Err(anyhow!("Worker not found"));
            }

            // Return current claim count (all timed states)
            get_claim_count_internal(conn, worker_id, states_config)
        })
    }

    /// Lightweight heartbeat update for a registered worker (e.g. while parked in `/api/wait`).
    /// Does not register unknown workers; returns `true` if a row was updated.
    pub fn touch_worker_heartbeat(&self, worker_id: &str) -> Result<bool> {
        let now = now_ms();
        self.with_conn(|conn| {
            let updated = conn.execute(
                "UPDATE workers SET last_heartbeat = ?1 WHERE id = ?2",
                params![now, worker_id],
            )?;
            Ok(updated > 0)
        })
    }

    /// Atomically register `worker_id` if absent or refresh `last_heartbeat` if already registered.
    /// Optionally updates `pool` when supplied.
    /// A seat whose row this creates has joined: a `joined` worker event is recorded, carrying
    /// `model` and `effort` when given. Returns `true` when the row was created.
    pub fn ensure_worker_registered(&self, worker_id: &str, pool: Option<&str>) -> Result<bool> {
        self.ensure_worker_registered_with_profile(worker_id, pool, None, None)
    }

    /// As [`Database::ensure_worker_registered`], also setting the seat's model and effort
    /// when given ( before the `joined` event is recorded, so it carries them ).
    pub fn ensure_worker_registered_with_profile(
        &self,
        worker_id: &str,
        pool: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool> {
        if worker_id.trim().is_empty() {
            return Err(anyhow!("Worker ID cannot be empty"));
        }
        if worker_id.len() > MAX_WORKER_ID_LEN {
            return Err(anyhow!(
                "Worker ID must be at most {} characters, got {}",
                MAX_WORKER_ID_LEN,
                worker_id.len()
            ));
        }
        // A dropped seat comes back as it was, not with a bare row ( V021 ).
        self.revive_seat(worker_id)?;
        let now = now_ms();
        let model = model.map(str::trim).filter(|s| !s.is_empty());
        let effort = effort.map(str::trim).filter(|s| !s.is_empty());
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let joined = !seat_is_live(&tx, worker_id, now)?;
            let initial_sequence: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(id), 0) + 1 FROM claim_sequence",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            tx.execute(
                "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat, last_claim_sequence, pool)
                 VALUES (?1, '[]', 1, ?2, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET
                     last_heartbeat = excluded.last_heartbeat,
                     pool = COALESCE(excluded.pool, workers.pool)",
                params![worker_id, now, initial_sequence, pool],
            )?;
            if model.is_some() || effort.is_some() {
                tx.execute(
                    "UPDATE workers SET model_kind = COALESCE(?2, model_kind), effort = COALESCE(?3, effort)
                     WHERE id = ?1",
                    params![worker_id, model, effort],
                )?;
            }
            if joined {
                insert_joined_event(&tx, worker_id, now)?;
            }
            tx.commit()?;
            Ok(joined)
        })
        .and_then(|joined| {
            // Notices sent while it was not registered go out now ( task-NOTICE-DROP-1 ).
            self.release_absent_notices(worker_id)?;
            Ok(joined)
        })
    }

    /// What a wait under a seat's name found, when the seat was not registered ( V021 ): brought back from
    /// `seat_memory` as it was when dropped, or not known there.
    pub fn revive_seat(&self, worker_id: &str) -> Result<SeatRevival> {
        let now = now_ms();
        let revived = self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let live: bool = tx
                .query_row("SELECT 1 FROM workers WHERE id = ?1", params![worker_id], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if live {
                return Ok(None);
            }
            let mem: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT last_heartbeat, dropped_at FROM seat_memory WHERE id = ?1",
                    params![worker_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((last_heartbeat, dropped_at)) = mem else {
                return Ok(Some(None));
            };
            let initial_sequence: i64 = tx
                .query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM claim_sequence", [], |r| r.get(0))
                .unwrap_or(1);
            tx.execute(
                "INSERT INTO workers (id, tags, max_claims, registered_at, last_heartbeat, last_claim_sequence,
                     workflow, overlays, pool, model_kind, effort, remote_url)
                 SELECT id, tags, max_claims, ?2, ?2, ?3, workflow, overlays, pool, model_kind, effort, remote_url
                 FROM seat_memory WHERE id = ?1",
                params![worker_id, now, initial_sequence],
            )?;
            tx.execute("DELETE FROM seat_memory WHERE id = ?1", params![worker_id])?;
            insert_joined_event(&tx, worker_id, now)?;
            tx.commit()?;
            Ok(Some(Some((last_heartbeat, dropped_at))))
        })?;
        match revived {
            None => Ok(SeatRevival::Live),
            Some(None) => Ok(SeatRevival::Unknown),
            Some(Some((last_heartbeat, dropped_at))) => {
                let held = self.release_absent_notices(worker_id)?;
                Ok(SeatRevival::Revived {
                    last_heartbeat,
                    dropped_at,
                    held,
                })
            }
        }
    }

    /// Whether a seat of this name has ever joined ( a `joined` worker event ).
    pub fn seat_ever_joined(&self, worker_id: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM worker_events WHERE worker_id = ?1 AND event_type = 'joined' LIMIT 1",
                    params![worker_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false))
        })
    }

    /// Deliver the notices held for a seat while it was not registered ( task-NOTICE-DROP-1 ), as `notice` worker
    /// events, once. Cheap when there are none.
    pub fn release_absent_notices(&self, worker_id: &str) -> Result<usize> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let rows: Vec<(i64, String, String, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, from_id, text, created_at FROM held_notices
                     WHERE worker_id = ?1 AND delivered_at IS NULL AND absent = 1 ORDER BY id",
                )?;
                stmt.query_map(params![worker_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
            };
            for (id, from, text, created_at) in &rows {
                let text = held_late_text(text, *created_at, now);
                tx.execute(
                    "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
                     VALUES (?1, ?2, NULL, 'notice', ?3, ?4)",
                    params![worker_id, from, text, now],
                )?;
                tx.execute(
                    "UPDATE held_notices SET delivered_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
            tx.commit()?;
            Ok(rows.len())
        })
    }

    /// Unregister a worker (releases all claims on non-deleted tasks).
    /// Returns a summary of released tasks and files.
    pub fn unregister_worker(
        &self,
        worker_id: &str,
        final_status: &str,
    ) -> Result<DisconnectSummary> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;

            let held: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, status FROM tasks WHERE worker_id = ?1 AND deleted_at IS NULL",
                )?;
                stmt.query_map(params![worker_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?
            };
            for (task_id, prev_status) in &held {
                if prev_status != final_status {
                    record_release(
                        &tx,
                        task_id,
                        prev_status,
                        worker_id,
                        final_status,
                        "disconnect",
                        now,
                    )?;
                }
            }

            // Release active (non-deleted) task claims, setting them to final_status
            let tasks_released = tx.execute(
                "UPDATE tasks SET worker_id = NULL, claimed_at = NULL, status = ?2, updated_at = ?3
                 WHERE worker_id = ?1 AND deleted_at IS NULL",
                params![worker_id, final_status, now],
            )? as i32;

            // Clear dangling worker_id on soft-deleted tasks without altering their status
            tx.execute(
                "UPDATE tasks SET worker_id = NULL, claimed_at = NULL
                 WHERE worker_id = ?1 AND deleted_at IS NOT NULL",
                params![worker_id],
            )?;

            // Close open claim_sequence entries and remove file locks
            tx.execute(
                "UPDATE claim_sequence SET end_timestamp = ?1
                 WHERE worker_id = ?2 AND end_timestamp IS NULL",
                params![now, worker_id],
            )?;
            let files_released = tx.execute(
                "DELETE FROM file_locks WHERE worker_id = ?1",
                params![worker_id],
            )? as i32;

            // Reset any worktree where this worker was the active holder back to idle
            tx.execute(
                "UPDATE worktrees SET active_worker_id = NULL, lease_state = 'idle', updated_at = ?1
                 WHERE active_worker_id = ?2",
                params![now, worker_id],
            )?;

            // Remove worker; a disconnect is meant, so the seat is not remembered for a wait to bring back ( V021 )
            tx.execute("DELETE FROM workers WHERE id = ?1", params![worker_id])?;
            tx.execute("DELETE FROM seat_memory WHERE id = ?1", params![worker_id])?;

            tx.commit()?;
            Ok(DisconnectSummary {
                tasks_released,
                files_released,
                final_status: final_status.to_string(),
            })
        })
    }

    /// List all workers.
    pub fn list_workers(&self) -> Result<Vec<Worker>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, tags, max_claims, registered_at, last_heartbeat, last_status, last_phase, last_task_id, workflow, overlays
                 FROM workers ORDER BY registered_at DESC",
            )?;

            let workers = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let tags_json: String = row.get(1)?;
                    let max_claims: i32 = row.get(2)?;
                    let registered_at: i64 = row.get(3)?;
                    let last_heartbeat: i64 = row.get(4)?;
                    let last_status: Option<String> = row.get(5)?;
                    let last_phase: Option<String> = row.get(6)?;
                    let last_task_id: Option<String> = row.get(7)?;
                    let workflow: Option<String> = row.get(8)?;
                    let overlays_json: Option<String> = row.get(9)?;

                    Ok((
                        id,
                        tags_json,
                        max_claims,
                        registered_at,
                        last_heartbeat,
                        last_status,
                        last_phase,
                        last_task_id,
                        workflow,
                        overlays_json,
                    ))
                })?
                .filter_map(|r| r.ok())
                .map(
                    |(
                        id,
                        tags_json,
                        max_claims,
                        registered_at,
                        last_heartbeat,
                        last_status,
                        last_phase,
                        last_task_id,
                        workflow,
                        overlays_json,
                    )| {
                        let tags: Vec<String> =
                            serde_json::from_str(&tags_json).unwrap_or_default();
                        let overlays = parse_overlays(&overlays_json);
                        Worker {
                            id,
                            tags,
                            max_claims,
                            registered_at,
                            last_heartbeat,
                            last_status,
                            last_phase,
                            last_task_id,
                            workflow,
                            overlays,
                        }
                    },
                )
                .collect();

            Ok(workers)
        })
    }

    /// List all workers with extended info (claim count, current thought).
    pub fn list_workers_info(
        &self,
        states_config: &crate::config::StatesConfig,
    ) -> Result<Vec<crate::types::WorkerInfo>> {
        self.with_conn(|conn| {
            let timed_states = states_config.timed_state_names();
            let (status_in, status_in_thought) = if timed_states.is_empty() {
                ("status = '__none__'".to_string(), "status = '__none__'".to_string())
            } else {
                let quoted: Vec<String> = timed_states.iter().map(|s| format!("'{}'", s)).collect();
                let clause = format!("status IN ({})", quoted.join(", "));
                (clause.clone(), clause)
            };

            let sql = format!(
                "SELECT w.id, w.tags, w.max_claims, w.registered_at, w.last_heartbeat,
                        (SELECT COUNT(*) FROM tasks WHERE worker_id = w.id AND {}) as claim_count,
                        (SELECT current_thought FROM tasks WHERE worker_id = w.id AND {} AND current_thought IS NOT NULL LIMIT 1) as current_thought,
                        w.last_status, w.last_phase, w.last_task_id, w.workflow, w.overlays,
                        w.pool, w.model_kind, w.effort, w.worktree_id,
                        CASE WHEN w.worktree_id IS NULL THEN NULL
                             WHEN wt.active_worker_id = w.id THEN 'active'
                             WHEN wt.pending_worker_id = w.id THEN 'pending'
                             ELSE 'standby' END as lease_role,
                        w.context_used, w.context_limit, w.context_at
                 FROM workers w LEFT JOIN worktrees wt ON wt.id = w.worktree_id
                 ORDER BY w.registered_at DESC",
                status_in, status_in_thought
            );

            let mut stmt = conn.prepare(&sql)?;

            let workers = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let tags_json: String = row.get(1)?;
                let max_claims: i32 = row.get(2)?;
                let registered_at: i64 = row.get(3)?;
                let last_heartbeat: i64 = row.get(4)?;
                let claim_count: i32 = row.get(5)?;
                let current_thought: Option<String> = row.get(6)?;
                let last_status: Option<String> = row.get(7)?;
                let last_phase: Option<String> = row.get(8)?;
                let last_task_id: Option<String> = row.get(9)?;
                let workflow: Option<String> = row.get(10)?;
                let overlays_json: Option<String> = row.get(11)?;
                let profile = WorkerProfileCols {
                    pool: row.get(12)?,
                    model_kind: row.get(13)?,
                    effort: row.get(14)?,
                    worktree_id: row.get(15)?,
                    lease_role: row.get(16)?,
                    context: crate::types::ContextUse::from_columns(row.get(17)?, row.get(18)?, row.get(19)?),
                };

                Ok((id, tags_json, max_claims, registered_at, last_heartbeat, claim_count, current_thought, last_status, last_phase, last_task_id, workflow, overlays_json, profile))
            })?
            .filter_map(|r| r.ok())
            .map(|(id, tags_json, max_claims, registered_at, last_heartbeat, claim_count, current_thought, last_status, last_phase, last_task_id, workflow, overlays_json, profile)| {
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                let overlays = parse_overlays(&overlays_json);
                crate::types::WorkerInfo {
                    id,
                    tags,
                    max_claims,
                    claim_count,
                    current_thought,
                    registered_at,
                    last_heartbeat,
                    last_status,
                    last_phase,
                    last_task_id,
                    workflow,
                    overlays,
                    pool: profile.pool,
                    model_kind: profile.model_kind,
                    effort: profile.effort,
                    context: profile.context,
                    worktree_id: profile.worktree_id,
                    lease_role: profile.lease_role,
                }
            })
            .collect();

            Ok(workers)
        })
    }

    /// List workers with optional filters by tags, file claimed, or related task.
    ///
    /// - `tags`: Workers must have ALL of these tags
    /// - `file`: Workers that have claimed this file
    /// - `task_id`: Workers working on tasks related to this task
    /// - `depth`: Task relationship depth (-3 to 3). Negative: ancestors, positive: descendants
    pub fn list_workers_filtered(
        &self,
        tags: Option<&Vec<String>>,
        file: Option<&str>,
        task_id: Option<&str>,
        depth: i32,
        states_config: &crate::config::StatesConfig,
    ) -> Result<Vec<crate::types::WorkerInfo>> {
        self.with_conn(|conn| {
            let timed_states = states_config.timed_state_names();
            let status_clause = if timed_states.is_empty() {
                "status = '__none__'".to_string()
            } else {
                let quoted: Vec<String> = timed_states.iter().map(|s| format!("'{}'", s)).collect();
                format!("status IN ({})", quoted.join(", "))
            };

            // Start with base query
            let mut sql = format!(
                "SELECT DISTINCT w.id, w.tags, w.max_claims, w.registered_at, w.last_heartbeat,
                        (SELECT COUNT(*) FROM tasks WHERE worker_id = w.id AND {}) as claim_count,
                        (SELECT current_thought FROM tasks WHERE worker_id = w.id AND {} AND current_thought IS NOT NULL LIMIT 1) as current_thought,
                        w.last_status, w.last_phase, w.last_task_id, w.workflow, w.overlays,
                        w.pool, w.model_kind, w.effort, w.worktree_id,
                        CASE WHEN w.worktree_id IS NULL THEN NULL
                             WHEN wt.active_worker_id = w.id THEN 'active'
                             WHEN wt.pending_worker_id = w.id THEN 'pending'
                             ELSE 'standby' END as lease_role,
                        w.context_used, w.context_limit, w.context_at
                 FROM workers w LEFT JOIN worktrees wt ON wt.id = w.worktree_id WHERE 1=1",
                status_clause, status_clause
            );
            let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

            // Filter by file claim
            if let Some(f) = file {
                sql.push_str(" AND w.id IN (SELECT worker_id FROM file_locks WHERE file_path = ?)");
                params_vec.push(Box::new(f.to_string()));
            }

            // Filter by related task (with depth traversal)
            if let Some(tid) = task_id {
                // Get all related task IDs at the given depth
                let related_task_ids = Self::get_related_task_ids_internal(conn, tid, depth)?;
                if !related_task_ids.is_empty() {
                    let placeholders: Vec<String> = related_task_ids.iter().map(|_| "?".to_string()).collect();
                    sql.push_str(&format!(
                        " AND w.id IN (SELECT DISTINCT worker_id FROM tasks WHERE id IN ({}) AND worker_id IS NOT NULL)",
                        placeholders.join(", ")
                    ));
                    for task in related_task_ids {
                        params_vec.push(Box::new(task));
                    }
                } else {
                    // No related tasks found, return empty result
                    return Ok(Vec::new());
                }
            }

            sql.push_str(" ORDER BY w.registered_at DESC");

            let params_refs: Vec<&dyn rusqlite::ToSql> =
                params_vec.iter().map(|b| b.as_ref()).collect();

            let mut stmt = conn.prepare(&sql)?;
            let workers: Vec<crate::types::WorkerInfo> = stmt
                .query_map(params_refs.as_slice(), |row| {
                    let id: String = row.get(0)?;
                    let tags_json: String = row.get(1)?;
                    let max_claims: i32 = row.get(2)?;
                    let registered_at: i64 = row.get(3)?;
                    let last_heartbeat: i64 = row.get(4)?;
                    let claim_count: i32 = row.get(5)?;
                    let current_thought: Option<String> = row.get(6)?;
                    let last_status: Option<String> = row.get(7)?;
                    let last_phase: Option<String> = row.get(8)?;
                    let last_task_id: Option<String> = row.get(9)?;
                    let workflow: Option<String> = row.get(10)?;
                    let overlays_json: Option<String> = row.get(11)?;
                let profile = WorkerProfileCols {
                    pool: row.get(12)?,
                    model_kind: row.get(13)?,
                    effort: row.get(14)?,
                    worktree_id: row.get(15)?,
                    lease_role: row.get(16)?,
                    context: crate::types::ContextUse::from_columns(row.get(17)?, row.get(18)?, row.get(19)?),
                };

                    Ok((id, tags_json, max_claims, registered_at, last_heartbeat, claim_count, current_thought, last_status, last_phase, last_task_id, workflow, overlays_json, profile))
                })?
                .filter_map(|r| r.ok())
                .map(|(id, tags_json, max_claims, registered_at, last_heartbeat, claim_count, current_thought, last_status, last_phase, last_task_id, workflow, overlays_json, profile)| {
                    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                    let overlays = parse_overlays(&overlays_json);
                    crate::types::WorkerInfo {
                        id,
                        tags,
                        max_claims,
                        claim_count,
                        current_thought,
                        registered_at,
                        last_heartbeat,
                        last_status,
                        last_phase,
                        last_task_id,
                        workflow,
                        overlays,
                        pool: profile.pool,
                        model_kind: profile.model_kind,
                        effort: profile.effort,
                    context: profile.context,
                        worktree_id: profile.worktree_id,
                        lease_role: profile.lease_role,
                    }
                })
                .collect();

            // Post-filter by tags (need to check ALL tags match)
            let workers = if let Some(required_tags) = tags {
                workers
                    .into_iter()
                    .filter(|w| required_tags.iter().all(|t| w.tags.contains(t)))
                    .collect()
            } else {
                workers
            };

            Ok(workers)
        })
    }

    /// Internal helper to get related task IDs at a given depth.
    /// Negative depth: ancestors (parents/blockers), positive depth: descendants (children/blocked).
    fn get_related_task_ids_internal(
        conn: &Connection,
        task_id: &str,
        depth: i32,
    ) -> Result<Vec<String>> {
        use std::collections::HashSet;

        let mut result = HashSet::new();
        result.insert(task_id.to_string());

        if depth == 0 {
            return Ok(result.into_iter().collect());
        }

        let abs_depth = depth.abs();
        let mut current_level: HashSet<String> = [task_id.to_string()].into_iter().collect();

        for _ in 0..abs_depth {
            if current_level.is_empty() {
                break;
            }

            let mut next_level = HashSet::new();

            for tid in &current_level {
                let related: Vec<String> = if depth > 0 {
                    // Descendants: tasks where this task is the from_task_id (children, blocked tasks)
                    let mut stmt = conn
                        .prepare("SELECT to_task_id FROM dependencies WHERE from_task_id = ?1")?;
                    stmt.query_map(params![tid], |row| row.get(0))?
                        .filter_map(|r| r.ok())
                        .collect()
                } else {
                    // Ancestors: tasks where this task is the to_task_id (parents, blockers)
                    let mut stmt = conn
                        .prepare("SELECT from_task_id FROM dependencies WHERE to_task_id = ?1")?;
                    stmt.query_map(params![tid], |row| row.get(0))?
                        .filter_map(|r| r.ok())
                        .collect()
                };

                for related_id in related {
                    if !result.contains(&related_id) {
                        next_level.insert(related_id.clone());
                        result.insert(related_id);
                    }
                }
            }

            current_level = next_level;
        }

        Ok(result.into_iter().collect())
    }

    /// Get workers with stale heartbeats.
    pub fn get_stale_workers(&self, timeout_seconds: i64) -> Result<Vec<Worker>> {
        let cutoff = now_ms() - (timeout_seconds * 1000);

        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, tags, max_claims, registered_at, last_heartbeat, last_status, last_phase, last_task_id, workflow, overlays
                 FROM workers WHERE last_heartbeat < ?1",
            )?;

            let workers = stmt
                .query_map(params![cutoff], |row| {
                    let id: String = row.get(0)?;
                    let tags_json: String = row.get(1)?;
                    let max_claims: i32 = row.get(2)?;
                    let registered_at: i64 = row.get(3)?;
                    let last_heartbeat: i64 = row.get(4)?;
                    let last_status: Option<String> = row.get(5)?;
                    let last_phase: Option<String> = row.get(6)?;
                    let last_task_id: Option<String> = row.get(7)?;
                    let workflow: Option<String> = row.get(8)?;
                    let overlays_json: Option<String> = row.get(9)?;

                    Ok((
                        id,
                        tags_json,
                        max_claims,
                        registered_at,
                        last_heartbeat,
                        last_status,
                        last_phase,
                        last_task_id,
                        workflow,
                        overlays_json,
                    ))
                })?
                .filter_map(|r| r.ok())
                .map(
                    |(
                        id,
                        tags_json,
                        max_claims,
                        registered_at,
                        last_heartbeat,
                        last_status,
                        last_phase,
                        last_task_id,
                        workflow,
                        overlays_json,
                    )| {
                        let tags: Vec<String> =
                            serde_json::from_str(&tags_json).unwrap_or_default();
                        let overlays = parse_overlays(&overlays_json);
                        Worker {
                            id,
                            tags,
                            max_claims,
                            registered_at,
                            last_heartbeat,
                            last_status,
                            last_phase,
                            last_task_id,
                            workflow,
                            overlays,
                        }
                    },
                )
                .collect();

            Ok(workers)
        })
    }

    /// Cleanup stale workers atomically in a single IMMEDIATE transaction.
    ///
    /// Re-verifies `last_heartbeat < cutoff` inside the write transaction to prevent
    /// TOCTOU races, skips soft-deleted tasks, accumulates elapsed timed-state duration,
    /// accurately counts released file locks, and persists idle-worker evictions to
    /// `worker_events` so all concurrent `wait_for_events` callers observe them.
    pub fn cleanup_stale_workers(
        &self,
        timeout_seconds: i64,
        final_status: &str,
    ) -> Result<CleanupSummary> {
        let now = now_ms();
        let cutoff = now - (timeout_seconds.max(0) * 1000);

        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let stale_workers: Vec<(String, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT w.id, w.last_heartbeat
                     FROM workers w
                     LEFT JOIN worktrees wt ON w.worktree_id = wt.id
                     WHERE w.last_heartbeat < ?1
                       AND NOT (w.worktree_id IS NOT NULL AND w.id != COALESCE(wt.active_worker_id, ''))
                     ORDER BY w.registered_at ASC",
                )?;
                stmt.query_map(params![cutoff], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?
            };

            let mut total_tasks_released = 0i32;
            let mut total_files_released = 0i32;
            let mut evicted_worker_ids = Vec::new();

            for (wid, last_hb) in stale_workers {
                let active_tasks: Vec<(String, String)> = {
                    let mut stmt = tx.prepare(
                        "SELECT id, status FROM tasks WHERE worker_id = ?1 AND deleted_at IS NULL",
                    )?;
                    stmt.query_map(params![&wid], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<Result<Vec<_>, _>>()?
                };

                if active_tasks.len() > 5 {
                    eprintln!(
                        "[cleanup] Bulk-releasing {} task claims from stale agent '{}' (last heartbeat: {})",
                        active_tasks.len(),
                        wid,
                        last_hb,
                    );
                }

                for (task_id, prev_status) in &active_tasks {
                    record_release(&tx, task_id, prev_status, &wid, final_status, "stale_release", now)?;
                }

                let tasks_released = tx.execute(
                    "UPDATE tasks SET worker_id = NULL, claimed_at = NULL, status = ?2, updated_at = ?3
                     WHERE worker_id = ?1 AND deleted_at IS NULL",
                    params![&wid, final_status, now],
                )? as i32;

                tx.execute(
                    "UPDATE tasks SET worker_id = NULL, claimed_at = NULL
                     WHERE worker_id = ?1 AND deleted_at IS NOT NULL",
                    params![&wid],
                )?;

                // Record dropped file marks in claim_sequence and delete file_locks once
                let locked_files: Vec<String> = {
                    let mut stmt =
                        tx.prepare("SELECT file_path FROM file_locks WHERE worker_id = ?1")?;
                    stmt.query_map(params![&wid], |row| row.get(0))?
                        .collect::<Result<Vec<_>, _>>()?
                };
                if !locked_files.is_empty() {
                    tx.execute(
                        "UPDATE claim_sequence SET end_timestamp = ?1
                         WHERE worker_id = ?2 AND end_timestamp IS NULL",
                        params![now, &wid],
                    )?;
                    for fp in &locked_files {
                        tx.execute(
                            "INSERT INTO claim_sequence (file_path, worker_id, event, reason, timestamp)
                             VALUES (?1, ?2, 'released', 'stale_eviction', ?3)",
                            params![fp, &wid, now],
                        )?;
                    }
                }
                let files_released = tx.execute(
                    "DELETE FROM file_locks WHERE worker_id = ?1",
                    params![&wid],
                )? as i32;

                tx.execute(
                    "UPDATE worktrees SET active_worker_id = NULL, lease_state = 'idle', updated_at = ?1
                     WHERE active_worker_id = ?2",
                    params![now, &wid],
                )?;

                // Remembered, so a wait still running under its name brings it back as it was ( V021 ).
                tx.execute(
                    "INSERT OR REPLACE INTO seat_memory (id, tags, max_claims, workflow, overlays, pool, model_kind,
                         effort, remote_url, last_heartbeat, dropped_at)
                     SELECT id, tags, max_claims, workflow, overlays, pool, model_kind, effort, remote_url,
                         last_heartbeat, ?3
                     FROM workers WHERE id = ?1 AND last_heartbeat < ?2",
                    params![&wid, cutoff, now],
                )?;
                let deleted = tx.execute(
                    "DELETE FROM workers WHERE id = ?1 AND last_heartbeat < ?2",
                    params![&wid, cutoff],
                )?;
                if deleted > 0 {
                    if tasks_released == 0 {
                        tx.execute(
                            "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
                             VALUES (?1, NULL, NULL, 'stale_evicted', NULL, ?2)",
                            params![&wid, now],
                        )?;
                    }
                    total_tasks_released += tasks_released;
                    total_files_released += files_released;
                    evicted_worker_ids.push(wid);
                }
            }

            tx.commit()?;

            Ok(CleanupSummary {
                workers_evicted: evicted_worker_ids.len() as i32,
                tasks_released: total_tasks_released,
                files_released: total_files_released,
                final_status: final_status.to_string(),
                evicted_worker_ids,
            })
        })
    }

    /// Return the highest `worker_events.id`, or 0 if empty.
    pub fn get_max_worker_event_id(&self) -> Result<i64> {
        self.with_conn(|conn| {
            let max_id: i64 =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM worker_events", [], |r| {
                    r.get(0)
                })?;
            Ok(max_id)
        })
    }

    /// Return `worker_events` strictly after `since_id`, ordered ascending.
    pub fn get_worker_events_since(
        &self,
        since_id: i64,
        limit: i64,
    ) -> Result<Vec<WorkerEventRecord>> {
        self.with_conn(|conn| {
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
        })
    }

    /// Force-expire a specific worker, releasing all its claimed tasks and file locks,
    /// then unregistering it. Unlike cleanup_stale_workers, this does not check
    /// heartbeat staleness -- it unconditionally expires the worker.
    pub fn expire_worker(&self, worker_id: &str, final_status: &str) -> Result<DisconnectSummary> {
        let files_from_locks = self.release_worker_locks(worker_id).unwrap_or(0);
        let mut summary = self.unregister_worker(worker_id, final_status)?;
        summary.files_released += files_from_locks;
        Ok(summary)
    }

    /// Get claim count for a worker (counts tasks in any timed state).
    pub fn get_claim_count(
        &self,
        worker_id: &str,
        states_config: &crate::config::StatesConfig,
    ) -> Result<i32> {
        self.with_conn(|conn| get_claim_count_internal(conn, worker_id, states_config))
    }
}

/// Internal helper to get claim count using an existing connection (avoids deadlock in transactions).
/// Counts tasks in any timed state, not just 'working'.
pub(crate) fn get_claim_count_internal(
    conn: &Connection,
    worker_id: &str,
    states_config: &crate::config::StatesConfig,
) -> Result<i32> {
    let timed_states = states_config.timed_state_names();
    if timed_states.is_empty() {
        return Ok(0);
    }
    let placeholders: Vec<String> = (0..timed_states.len())
        .map(|i| format!("?{}", i + 2))
        .collect();
    let sql = format!(
        "SELECT COUNT(*) FROM tasks WHERE worker_id = ?1 AND status IN ({})",
        placeholders.join(", ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut param_values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    param_values.push(Box::new(worker_id.to_string()));
    for state in &timed_states {
        param_values.push(Box::new(state.to_string()));
    }
    let param_refs: Vec<&dyn rusqlite::ToSql> = param_values.iter().map(|b| b.as_ref()).collect();
    let count: i32 = stmt.query_row(param_refs.as_slice(), |row| row.get(0))?;
    Ok(count)
}

/// A seat goes and its task with it to `final_status`: end the task's open state, count its time, record the new one.
fn record_release(
    conn: &rusqlite::Connection,
    task_id: &str,
    prev_status: &str,
    worker_id: &str,
    final_status: &str,
    reason: &str,
    now: i64,
) -> Result<()> {
    let open: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, timestamp FROM task_sequence
             WHERE task_id = ?1 AND end_timestamp IS NULL AND status IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((id, start)) = open {
        conn.execute(
            "UPDATE task_sequence SET end_timestamp = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        if prev_status == "working" {
            conn.execute(
                "UPDATE tasks SET time_actual_ms = COALESCE(time_actual_ms, 0) + ?1 WHERE id = ?2",
                params![(now - start).max(0), task_id],
            )?;
        }
    }
    conn.execute(
        "INSERT INTO task_sequence (task_id, worker_id, status, reason, timestamp)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![task_id, worker_id, final_status, reason, now],
    )?;
    Ok(())
}

/// Profile columns read alongside a worker row (pool, model, effort, worktree, lease role).
struct WorkerProfileCols {
    pool: Option<String>,
    model_kind: Option<String>,
    effort: Option<String>,
    worktree_id: Option<String>,
    lease_role: Option<String>,
    context: Option<crate::types::ContextUse>,
}

/// One seat's model and effort, as an outside observer (the quota poller) reads them from the
/// session's own transcript.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct WorkerProfileInput {
    /// The seat's worker ID (the session's name).
    #[serde(alias = "name")]
    pub worker_id: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Tokens in its context, the most it may hold, and when that was so ( ms ).
    #[serde(default)]
    pub context_used: Option<i64>,
    #[serde(default)]
    pub context_limit: Option<i64>,
    #[serde(default)]
    pub context_at: Option<i64>,
}

/// A seat told of once has to come down this many points below the warning before it is told of again.
const CONTEXT_REARM_POINTS: i64 = 10;

/// Result of [`Database::sync_worker_profiles`].
#[derive(Debug, Default, serde::Serialize)]
pub struct WorkerProfileSyncResult {
    /// Seats whose model, effort or context changed.
    pub updated: Vec<String>,
    /// Seats already showing what was sent.
    pub unchanged: Vec<String>,
    /// Names with no registered seat: never created here.
    pub unknown: Vec<String>,
}

impl Database {
    /// Tell a seat's coordinators, once, that its context is `warn_pct` or more full: they choose the moment for a
    /// compaction or a hand-off, and the seat's work is not interrupted. A coordinator is told of its own. Told again
    /// only after it has gone well down. `warn_pct` 0: never. Returns the seats told of.
    pub fn warn_full_contexts(&self, warn_pct: i64) -> Result<Vec<String>> {
        if warn_pct <= 0 {
            return Ok(Vec::new());
        }
        let full = self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE workers SET context_warned = 0
                 WHERE context_warned != 0 AND 100 * context_used < (?1 - ?2) * context_limit",
                params![warn_pct, CONTEXT_REARM_POINTS],
            )?;
            let full = tx
                .prepare(
                    "UPDATE workers SET context_warned = 1
                     WHERE context_warned = 0 AND context_limit > 0 AND 100 * context_used >= ?1 * context_limit
                     RETURNING id, context_used, context_limit,
                         EXISTS (SELECT 1 FROM json_each(workers.tags) WHERE value = 'coordinator')",
                )?
                .query_map(params![warn_pct], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, bool>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            tx.commit()?;
            Ok(full)
        })?;
        let mut told = Vec::new();
        for (seat, used, limit, coordinator) in full {
            let size = format!(
                "{}% full ( {}k of {}k tokens )",
                (100 * used / limit).min(100),
                used / 1000,
                limit / 1000
            );
            let (to, text) = if coordinator {
                (
                    seat.clone(),
                    format!(
                        "Your own context is {size}. At the next good point store your hand-off with handoff_self, then: in \
                         tmux, run tg-clear as the last thing of the turn; elsewhere tell the owner you are ready for a \
                         fresh context. Start nothing long first."
                    ),
                )
            } else {
                (
                    format!("coordinators:{}", crate::remote_links::seat_project(&seat)),
                    format!(
                        "{seat}'s context is {size}. Choose a good point for its compaction or hand-off, before it \
                         compacts by itself mid-step; it has not been told."
                    ),
                )
            };
            self.post_notice(&[to], &[], "context-watch", &text)?;
            told.push(seat);
        }
        Ok(told)
    }

    /// Bulk-record model, effort and context for seats that already exist. Unknown names are reported,
    /// never registered; a missing or empty value leaves the stored one alone. Heartbeats are not
    /// touched: being seen by the poller is not the seat being alive on this server.
    pub fn sync_worker_profiles(
        &self,
        profiles: &[WorkerProfileInput],
    ) -> Result<WorkerProfileSyncResult> {
        let clean = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "?")
                .map(str::to_string)
        };
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut out = WorkerProfileSyncResult::default();
            for p in profiles {
                let id = p.worker_id.trim();
                if id.is_empty() {
                    continue;
                }
                let changed = tx.execute(
                    "UPDATE workers SET
                         model_kind = COALESCE(?2, model_kind),
                         effort = COALESCE(?3, effort),
                         context_used = COALESCE(?4, context_used),
                         context_limit = COALESCE(?5, context_limit),
                         context_at = COALESCE(?6, context_at)
                     WHERE id = ?1
                       AND (model_kind IS NOT COALESCE(?2, model_kind)
                            OR effort IS NOT COALESCE(?3, effort)
                            OR context_used IS NOT COALESCE(?4, context_used)
                            OR context_limit IS NOT COALESCE(?5, context_limit))",
                    params![
                        id,
                        clean(&p.model),
                        clean(&p.effort),
                        p.context_used,
                        p.context_limit,
                        p.context_at
                    ],
                )?;
                if changed > 0 {
                    out.updated.push(id.to_string());
                } else {
                    let exists: bool = tx
                        .query_row("SELECT 1 FROM workers WHERE id = ?1", params![id], |_| {
                            Ok(true)
                        })
                        .optional()?
                        .unwrap_or(false);
                    if exists {
                        out.unchanged.push(id.to_string());
                    } else {
                        out.unknown.push(id.to_string());
                    }
                }
            }
            tx.commit()?;
            Ok(out)
        })
    }

    /// Post a notice to seats: `to` names worker IDs, or is `["coordinators"]` for every seat tagged
    /// `coordinator`, or `"coordinators:<project>"` for that project's coordinators ( P1 ). Any worker ID listed in `except` is dropped from the target list after expansion
    /// and deduplication (so e.g. a coordinator is not woken by its own push). Each remaining target
    /// gets one `notice` worker event, which wakes its `tg-wait` (and any `--all` wait). Returns
    /// `(event id, worker id)` of each notice; unknown names and excluded seats get none.
    pub fn post_notice(
        &self,
        to: &[String],
        except: &[String],
        from: &str,
        text: &str,
    ) -> Result<Vec<(i64, String)>> {
        Ok(self.post_notice_held(to, except, from, text, false)?.0)
    }

    /// Post a notice; with `hold`, an addressee that holds a task ( working or assigned ) gets it only when it is
    /// next idle ( H1 ). Returns (sent now as (event id, seat), seats it is held for).
    pub fn post_notice_held(
        &self,
        to: &[String],
        except: &[String],
        from: &str,
        text: &str,
        hold: bool,
    ) -> Result<NoticeOutcome> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut targets: Vec<String> = Vec::new();
            let mut absent: Vec<String> = Vec::new();
            for t in to {
                let t = t.trim();
                if t == "coordinators" {
                    let mut stmt = tx.prepare(
                        "SELECT id FROM workers WHERE EXISTS
                             (SELECT 1 FROM json_each(workers.tags) WHERE value = 'coordinator')
                         ORDER BY id",
                    )?;
                    let ids = stmt
                        .query_map([], |r| r.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    targets.extend(ids);
                } else if let Some(project) = t.strip_prefix("coordinators:") {
                    // One project's coordinators ( P1 ): tagged coordinator, named <project> or ...-<project>.
                    let project = project.trim();
                    let mut stmt = tx.prepare(
                        "SELECT id FROM workers WHERE EXISTS
                             (SELECT 1 FROM json_each(workers.tags) WHERE value = 'coordinator')
                         ORDER BY id",
                    )?;
                    let ids = stmt
                        .query_map([], |r| r.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    targets.extend(ids.into_iter().filter(|id| {
                        !project.is_empty()
                            && seat_in_project(id, project)
                    }));
                } else if !t.is_empty() {
                    let known: bool = tx
                        .query_row("SELECT 1 FROM workers WHERE id = ?1", params![t], |_| Ok(true))
                        .optional()?
                        .unwrap_or(false);
                    if known {
                        targets.push(t.to_string());
                    } else {
                        // Not registered now ( mid-clear, restarting, evicted ): held until it registers
                        // ( task-NOTICE-DROP-1 ), not dropped.
                        absent.push(t.to_string());
                    }
                }
            }
            targets.sort();
            targets.dedup();
            if !except.is_empty() {
                let excluded: std::collections::HashSet<&str> = except
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                targets.retain(|wid| !excluded.contains(wid.as_str()));
            }
            absent.sort();
            absent.dedup();
            if !except.is_empty() {
                absent.retain(|wid| !except.iter().any(|e| e.trim() == wid));
            }
            let mut out = Vec::new();
            let mut held = Vec::new();
            for wid in absent {
                tx.execute(
                    "INSERT INTO held_notices (worker_id, from_id, text, created_at, absent) VALUES (?1, ?2, ?3, ?4, 1)",
                    params![&wid, from, text, now],
                )?;
                held.push(format!("{} ( not connected )", wid));
            }
            for wid in targets {
                if hold && seat_holds_task(&tx, &wid)? {
                    tx.execute(
                        "INSERT INTO held_notices (worker_id, from_id, text, created_at) VALUES (?1, ?2, ?3, ?4)",
                        params![&wid, from, text, now],
                    )?;
                    held.push(wid);
                    continue;
                }
                tx.execute(
                    "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
                     VALUES (?1, ?2, NULL, 'notice', ?3, ?4)",
                    params![&wid, from, text, now],
                )?;
                out.push((tx.last_insert_rowid(), wid));
            }
            tx.commit()?;
            Ok((out, held))
        })
    }

    /// Deliver a seat's held notices if it now holds no task ( H1 ): each becomes a `notice` worker event, which
    /// wakes its wait, and is marked delivered so it goes out once. Returns them as (from, text), oldest first;
    /// empty while the seat still holds a task or nothing is held.
    pub fn release_held_notices(&self, worker_id: &str) -> Result<Vec<(String, String)>> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Held while it was not connected ( task-NOTICE-DROP-1 ): goes out now, whatever it holds. Held while
            // it held a task ( H1 ): only once it is idle.
            let busy = seat_holds_task(&tx, worker_id)?;
            let rows: Vec<(i64, String, String, bool, i64)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, from_id, text, absent, created_at FROM held_notices
                     WHERE worker_id = ?1 AND delivered_at IS NULL AND (absent = 1 OR ?2 = 0) ORDER BY id",
                )?;
                stmt.query_map(params![worker_id, busy as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
            };
            if rows.is_empty() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for (id, from, text, absent, created_at) in rows {
                // One held because the seat was not connected is said late, as release_absent_notices says it.
                let text = if absent {
                    held_late_text(&text, created_at, now)
                } else {
                    text
                };
                tx.execute(
                    "INSERT INTO worker_events (worker_id, peer_worker_id, worktree_id, event_type, details, timestamp)
                     VALUES (?1, ?2, NULL, 'notice', ?3, ?4)",
                    params![worker_id, &from, &text, now],
                )?;
                tx.execute(
                    "UPDATE held_notices SET delivered_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
                out.push((from, text));
            }
            tx.commit()?;
            Ok(out)
        })
    }

    /// Set a seat's Remote Control link ( given at connect ). `None` leaves it; an empty string clears it.
    pub fn set_worker_remote_url(&self, worker_id: &str, url: Option<&str>) -> Result<()> {
        let Some(url) = url else { return Ok(()) };
        let url = url.trim();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE workers SET remote_url = NULLIF(?2, '') WHERE id = ?1",
                params![worker_id, url],
            )?;
            Ok(())
        })
    }

    /// Every seat's Remote Control link, by seat.
    pub fn worker_remote_urls(&self) -> Result<std::collections::HashMap<String, String>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, remote_url FROM workers WHERE remote_url IS NOT NULL")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|r| r.ok())
                .collect();
            Ok(rows)
        })
    }

    /// The Codex seats which are bound to a tree: seat -> its machine.
    /// The machine a registered seat's tree is on, by task-graph's name for it.
    pub fn seat_machine(&self, id: &str) -> Option<String> {
        let tree: Option<String> = self
            .with_conn(|conn| {
                let sql = "SELECT worktree_id FROM workers WHERE id = ?1";
                Ok(conn.query_row(sql, [id], |r| r.get(0))?)
            })
            .ok()?;
        Some(tree?.split_once(':')?.0.to_string())
    }

    pub fn codex_seat_machines(&self) -> Result<std::collections::HashMap<String, String>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, worktree_id FROM workers WHERE pool = 'codex' AND worktree_id IS NOT NULL",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|r| r.ok())
                .filter_map(|(id, tree)| Some((id, tree.split_once(':')?.0.to_string())))
                .collect();
            Ok(rows)
        })
    }

    /// Record the model and effort level a seat runs at. `None` leaves a value unchanged;
    /// an empty string clears it.
    pub fn set_worker_profile(
        &self,
        worker_id: &str,
        model_kind: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        if model_kind.is_none() && effort.is_none() {
            return Ok(());
        }
        let norm = |v: Option<&str>| v.map(|s| s.trim().to_string());
        let (model_kind, effort) = (norm(model_kind), norm(effort));
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE workers SET
                     model_kind = CASE WHEN ?2 IS NULL THEN model_kind ELSE NULLIF(?2, '') END,
                     effort = CASE WHEN ?3 IS NULL THEN effort ELSE NULLIF(?3, '') END
                 WHERE id = ?1",
                params![worker_id, model_kind, effort],
            )?;
            Ok(())
        })
    }
}

/// Whether a seat belongs to a project: named `<project>` or ending `-<project>` ( orc-alpha is `alpha`'s ) ( P1 ).
pub fn seat_in_project(seat: &str, project: &str) -> bool {
    seat == project || seat.ends_with(&format!("-{}", project))
}

/// A notice held this long for a seat that was not connected arrives marked late, with when it was sent.
const HELD_LATE_AFTER_MS: i64 = 60_000;

/// The text of a notice held for a seat that was not connected: never dropped, however late, but said late, so the
/// seat decides whether it still acts on it ( David, 2026-12-19 ).
fn held_late_text(text: &str, created_at: i64, now: i64) -> String {
    if now - created_at >= HELD_LATE_AFTER_MS {
        format!(
            "{} ( sent {}, held {} min: you were not connected )",
            text,
            crate::db::scheduled_notices::local_label(created_at),
            (now - created_at) / 60_000
        )
    } else {
        text.to_string()
    }
}

/// What [`Database::revive_seat`] found ( V021 ).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatRevival {
    /// The seat is registered: nothing to do.
    Live,
    /// Brought back from `seat_memory`: its last heartbeat and when it was dropped ( ms ), and how many held
    /// notices went out to it.
    Revived {
        last_heartbeat: i64,
        dropped_at: i64,
        held: usize,
    },
    /// Not registered and not remembered.
    Unknown,
}

/// What posting a notice did: (event id, seat) for each sent now, and the seats it is held for ( H1 ).
pub type NoticeOutcome = (Vec<(i64, String)>, Vec<String>);

/// Whether a seat holds a task: one it works, or one dealt to it and not yet started ( H1 ).
fn seat_holds_task(conn: &Connection, worker_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM tasks WHERE worker_id = ?1 AND status IN ('working', 'assigned') LIMIT 1",
            params![worker_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false))
}

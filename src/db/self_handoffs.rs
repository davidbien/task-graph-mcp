//! A seat's note to its own next context ( self-handoff, V012 ).
//!
//! Before a `/clear` ( Claude Code ) or a new chat ( Gemini ), the outgoing context calls `handoff_self` with a
//! note: what is true, what is next, what waits on the owner. The note stays `pending` until the seat's next
//! `connect` returns it ( then `taken` ); a newer note replaces a pending one ( `replaced` ). A Claude Code
//! SessionStart hook reads the pending note over HTTP ( `GET /api/self-handoff` ) and gives it to the new context.

use super::{Database, now_ms};
use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// One stored self-handoff note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfHandoff {
    pub id: i64,
    pub worker_id: String,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub status: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<i64>,
}

fn row_to_self_handoff(row: &rusqlite::Row<'_>) -> rusqlite::Result<SelfHandoff> {
    Ok(SelfHandoff {
        id: row.get("id")?,
        worker_id: row.get("worker_id")?,
        note: row.get("note")?,
        session_id: row.get("session_id")?,
        cwd: row.get("cwd")?,
        status: row.get("status")?,
        created_at: row.get("created_at")?,
        taken_at: row.get("taken_at")?,
    })
}

fn pending_internal(conn: &Connection, worker_id: &str) -> Result<Option<SelfHandoff>> {
    Ok(conn
        .query_row(
            "SELECT * FROM self_handoffs WHERE worker_id = ?1 AND status = 'pending'
             ORDER BY id DESC LIMIT 1",
            params![worker_id],
            row_to_self_handoff,
        )
        .optional()?)
}

impl Database {
    /// Store `note` as `worker_id`'s pending self-handoff, replacing any pending one.
    pub fn set_self_handoff(
        &self,
        worker_id: &str,
        note: &str,
        session_id: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<SelfHandoff> {
        let worker_id = worker_id.trim();
        if worker_id.is_empty() {
            return Err(anyhow!("worker_id is required"));
        }
        if note.trim().is_empty() {
            return Err(anyhow!(
                "note is required: what is true, what is next, what waits on the owner"
            ));
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE self_handoffs SET status = 'replaced' WHERE worker_id = ?1 AND status = 'pending'",
                params![worker_id],
            )?;
            tx.execute(
                "INSERT INTO self_handoffs (worker_id, note, session_id, cwd, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
                params![worker_id, note, session_id, cwd, now_ms()],
            )?;
            let id = tx.last_insert_rowid();
            let stored = tx.query_row(
                "SELECT * FROM self_handoffs WHERE id = ?1",
                params![id],
                row_to_self_handoff,
            )?;
            tx.commit()?;
            Ok(stored)
        })
    }

    /// The pending self-handoff for `worker_id`, if any ( not marked taken ).
    pub fn pending_self_handoff(&self, worker_id: &str) -> Result<Option<SelfHandoff>> {
        self.with_conn(|conn| pending_internal(conn, worker_id))
    }

    /// Return the pending self-handoff for `worker_id` and mark it taken.
    pub fn take_self_handoff(&self, worker_id: &str) -> Result<Option<SelfHandoff>> {
        self.with_conn(|conn| {
            let Some(mut h) = pending_internal(conn, worker_id)? else {
                return Ok(None);
            };
            let now = now_ms();
            conn.execute(
                "UPDATE self_handoffs SET status = 'taken', taken_at = ?2 WHERE id = ?1",
                params![h.id, now],
            )?;
            h.status = "taken".into();
            h.taken_at = Some(now);
            Ok(Some(h))
        })
    }

    /// `true` if `worker_id` is a task-graph seat: it is connected now, or it has ever handed off to itself.
    pub fn is_known_seat(&self, worker_id: &str) -> Result<bool> {
        self.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM workers WHERE id = ?1)
                     OR EXISTS(SELECT 1 FROM self_handoffs WHERE worker_id = ?1)",
                params![worker_id],
                |r| r.get::<_, bool>(0),
            )?)
        })
    }
}

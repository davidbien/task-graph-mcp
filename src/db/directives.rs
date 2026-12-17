//! Quota and coordination directives storage.
//!
//! Matches the `directives` schema emitted by `ai_memory/quota/status.json`:
//! `target` (`"*"` or worker ID), `pool` (`"*"` or pool name), `action`
//! (`"WIND_DOWN"`, `"STAND_DOWN"`, `"WAIT"`, `"SWITCH_POOL"`, `"STAND_UP"`),
//! optional `reason`, `until` (ISO-8601), and `to` (`switch_to`).

use super::{Database, now_ms};
use anyhow::Result;
use rusqlite::params;
use serde::{Deserialize, Serialize};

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
    })
}

impl Database {
    /// Set (insert or update) an active directive for `(target, pool)`.
    /// Passing `action = "CLEAR"` or `"OK"` deactivates all active directives
    /// for `(target, pool)` and returns `Ok(None)`.
    pub fn set_directive(&self, input: &DirectiveInput) -> Result<Option<Directive>> {
        let now = now_ms();
        let action = input.action.trim().to_ascii_uppercase();
        let target = if input.target.trim().is_empty() {
            "*".to_string()
        } else {
            input.target.trim().to_string()
        };
        let pool = if input.pool.trim().is_empty() {
            "*".to_string()
        } else {
            input.pool.trim().to_string()
        };

        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;

            if action == "CLEAR" || action == "OK" {
                tx.execute(
                    "UPDATE directives SET active = 0, updated_at = ?1
                     WHERE target = ?2 AND pool = ?3 AND active = 1",
                    params![now, target, pool],
                )?;
                tx.commit()?;
                return Ok(None);
            }

            // Deactivate any prior active directive for the same (target, pool, action)
            // so the new directive gets a fresh monotonic id for waiters.
            tx.execute(
                "UPDATE directives SET active = 0, updated_at = ?1
                 WHERE target = ?2 AND pool = ?3 AND action = ?4 AND active = 1",
                params![now, target, pool, action],
            )?;

            // When issuing STAND_UP, clear active WIND_DOWN/STAND_DOWN/WAIT/SWITCH_POOL
            // for the same (target, pool).
            if action == "STAND_UP" {
                tx.execute(
                    "UPDATE directives SET active = 0, updated_at = ?1
                     WHERE target = ?2 AND pool = ?3 AND active = 1
                       AND action IN ('WIND_DOWN', 'STAND_DOWN', 'WAIT', 'SWITCH_POOL')",
                    params![now, target, pool],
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
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at
                 FROM directives WHERE id = ?1",
                params![id],
                row_to_directive,
            )?;

            tx.commit()?;
            Ok(Some(row))
        })
    }

    /// Replace the active directive set with `desired` (idempotent).
    /// Returns the number of rows inserted or deactivated (0 if unchanged).
    pub fn sync_directives(&self, desired: &[DirectiveInput]) -> Result<usize> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;

            let current: Vec<Directive> = {
                let mut stmt = tx.prepare(
                    "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at
                     FROM directives WHERE active = 1",
                )?;
                stmt.query_map([], row_to_directive)?
                    .collect::<Result<Vec<_>, _>>()?
            };

            let mut desired_map = std::collections::HashMap::new();
            for d in desired {
                let mut norm = d.clone();
                norm.action = norm.action.trim().to_ascii_uppercase();
                if norm.action == "OK" || norm.action == "CLEAR" || norm.action.is_empty() {
                    continue;
                }
                if norm.target.trim().is_empty() {
                    norm.target = "*".to_string();
                }
                if norm.pool.trim().is_empty() {
                    norm.pool = "*".to_string();
                }
                desired_map.insert(directive_key(&norm), norm);
            }

            let mut changed = 0usize;
            let mut matched_keys = std::collections::HashSet::new();

            for cur in &current {
                let key = (cur.target.clone(), cur.pool.clone(), cur.action.clone());
                match desired_map.get(&key) {
                    Some(d)
                        if d.reason == cur.reason
                            && d.until == cur.until
                            && d.switch_to == cur.switch_to =>
                    {
                        matched_keys.insert(key);
                    }
                    _ => {
                        tx.execute(
                            "UPDATE directives SET active = 0, updated_at = ?1 WHERE id = ?2",
                            params![now, cur.id],
                        )?;
                        changed += 1;
                    }
                }
            }

            for (key, d) in desired_map {
                if matched_keys.contains(&key) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO directives (target, pool, action, reason, until, switch_to, active, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                    params![d.target, d.pool, d.action, d.reason, d.until, d.switch_to, now],
                )?;
                changed += 1;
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
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at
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
                "SELECT id, target, pool, action, reason, until, switch_to, active, created_at, updated_at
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
}

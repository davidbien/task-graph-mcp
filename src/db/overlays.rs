//! Overlays registered by a project's coordinator ( V020 ).
//!
//! A project keeps its overlay in its own repo ( `<root>/task-graph-mcp/overlay-<name>.yaml` ). The coordinator's
//! session registers it ( the SessionStart hook, or `tg-overlay` ); the server keeps the last one registered under
//! each name and uses it before any overlay file of its own ( `tools::overlays::lookup` ).

use super::{Database, now_ms};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

/// One registered overlay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegisteredOverlay {
    pub name: String,
    pub yaml: String,
    pub registered_by: String,
    pub registered_at: i64,
}

impl Database {
    /// Store `yaml` as the overlay `name`, replacing the one registered before. Returns whether it changed.
    pub fn set_registered_overlay(&self, name: &str, yaml: &str, by: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let old: Option<String> = conn
                .query_row(
                    "SELECT yaml FROM registered_overlays WHERE name = ?1",
                    params![name],
                    |r| r.get(0),
                )
                .optional()?;
            conn.execute(
                "INSERT INTO registered_overlays (name, yaml, registered_by, registered_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(name) DO UPDATE SET yaml = ?2, registered_by = ?3, registered_at = ?4",
                params![name, yaml, by, now_ms()],
            )?;
            Ok(old.as_deref() != Some(yaml))
        })
    }

    /// The overlay registered under `name`, if any.
    pub fn registered_overlay(&self, name: &str) -> Result<Option<RegisteredOverlay>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT name, yaml, registered_by, registered_at FROM registered_overlays WHERE name = ?1",
                    params![name],
                    |r| {
                        Ok(RegisteredOverlay {
                            name: r.get(0)?,
                            yaml: r.get(1)?,
                            registered_by: r.get(2)?,
                            registered_at: r.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Every registered overlay, by name.
    pub fn registered_overlays(&self) -> Result<Vec<RegisteredOverlay>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, yaml, registered_by, registered_at FROM registered_overlays ORDER BY name",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(RegisteredOverlay {
                    name: r.get(0)?,
                    yaml: r.get(1)?,
                    registered_by: r.get(2)?,
                    registered_at: r.get(3)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
}

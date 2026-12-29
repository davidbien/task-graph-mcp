//! Database layer for the Task Graph MCP Server.
//!
//! # Crash Safety
//!
//! This module uses mutex recovery to prevent cascading failures. If a thread
//! panics while holding the database mutex, subsequent operations will recover
//! the connection rather than panicking on poison errors.
//!
//! ## Known TODO items for improved robustness:
//!
//! - `src/db/tasks.rs:612,659` - `current_owner.unwrap()` could panic on inconsistent state
//! - `src/tools/tasks.rs:650` - `serde_json::to_value().unwrap()` could panic
//! - `src/tools/tracking.rs:34,215,338` - various unwraps on date/option handling
//! - `src/tools/attachments.rs:247,250` - `content.unwrap()` assumes content is Some
//! - `src/db/migrations.rs:323,556` - `expect()` on migration path validation

pub mod agents;
pub mod attachments;
pub mod cpus;
pub mod dashboard;
pub mod deps;
pub mod directives;
pub mod export;
pub mod grades;
pub mod groups;
pub mod import;
pub mod locks;
pub mod overlays;
pub mod scheduled_notices;
pub mod schema;
pub mod search;
pub mod self_handoffs;
pub mod state_transitions;
pub mod stats;
pub mod task_runs;
pub mod tasks;
pub mod template;
pub mod worktrees;

pub use deps::AddDependencyResult;
pub use search::{AttachmentMatch, SearchResult};

use anyhow::{Result, anyhow};
use rusqlite::hooks::{AuthAction, Authorization};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod embedded {
    use refinery::embed_migrations;
    embed_migrations!("migrations");
}

/// Database handle wrapping a SQLite connection.
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
    db_path: Option<PathBuf>,
}

fn readonly_authorizer(ctx: rusqlite::hooks::AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Read { .. } | AuthAction::Recursive => {
            Authorization::Allow
        }
        AuthAction::Function { function_name }
            if !function_name.eq_ignore_ascii_case("load_extension") =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

fn install_readonly_hooks(conn: &Connection, timeout: Duration, deadline: Instant) -> Result<()> {
    conn.busy_timeout(timeout)?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    conn.authorizer(Some(readonly_authorizer));
    conn.progress_handler(5_000, Some(move || Instant::now() >= deadline));
    Ok(())
}

struct ReadonlyHookReset<'a>(&'a Connection);

impl Drop for ReadonlyHookReset<'_> {
    fn drop(&mut self) {
        self.0.progress_handler(0, None::<fn() -> bool>);
        self.0
            .authorizer(None::<fn(rusqlite::hooks::AuthContext<'_>) -> Authorization>);
        let _ = self.0.execute_batch("PRAGMA query_only = OFF;");
        let _ = self.0.busy_timeout(Duration::from_millis(5000));
    }
}

impl Database {
    /// Open or create the database at the given path.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        let conn = Connection::open(&path_buf)?;

        // Enable WAL mode for concurrent access
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;",
        )?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: Some(path_buf),
        };

        db.run_migrations()?;

        Ok(db)
    }

    /// Open an in-memory database (for testing).
    #[allow(dead_code)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;

        conn.execute_batch("PRAGMA foreign_keys=ON;")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
            db_path: None,
        };

        db.run_migrations()?;

        Ok(db)
    }

    /// Execute a read-only SQL closure with an engine-level authorizer,
    /// `SQLITE_OPEN_READ_ONLY` isolation (for file-backed DBs), and a hard
    /// wall-clock progress-handler deadline so runaway queries cannot wedge
    /// the write mutex.
    pub fn with_readonly_conn<F, T>(&self, timeout: Duration, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let deadline = Instant::now() + timeout;
        if let Some(ref path) = self.db_path {
            let ro_conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| anyhow!("Failed to open read-only connection: {}", e))?;
            install_readonly_hooks(&ro_conn, timeout, deadline)?;
            f(&ro_conn)
        } else {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            install_readonly_hooks(&conn, timeout, deadline)?;
            let _reset = ReadonlyHookReset(&conn);
            f(&conn)
        }
    }

    /// Run database migrations.
    fn run_migrations(&self) -> Result<()> {
        // Recover from poisoned mutex to prevent cascading failures
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        embedded::migrations::runner().run(&mut *conn)?;
        Ok(())
    }

    /// Execute a function with exclusive access to the connection.
    ///
    /// Recovers from poisoned mutex to prevent cascading failures if another
    /// thread panicked while holding the lock.
    pub fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&conn)
    }

    /// Execute a function with mutable access to the connection (for transactions).
    ///
    /// Recovers from poisoned mutex to prevent cascading failures if another
    /// thread panicked while holding the lock.
    pub fn with_conn_mut<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut conn)
    }
}

/// Get the current timestamp in milliseconds.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

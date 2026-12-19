//! File coordination tools (advisory marks and exclusive locks).
//!
//! Supports two modes:
//! - **Advisory marks** (default): warns if another agent holds a file mark.
//! - **Exclusive locks** (`lock:` prefix): rejects with error if another agent holds the lock.
//!
//! The `lock:` namespace uses the same `file_locks` table but enforces mutual exclusion.
//! Example: `mark_file(file="lock:git-commit")` acquires an exclusive lock on the
//! resource "git-commit". Another agent attempting the same lock will receive an error.

use super::{
    IdList, get_string, get_string_or_array, get_string_or_array_or_wildcard,
    make_tool_with_prompts,
};
use crate::config::Prompts;
use crate::db::Database;
use crate::db::locks::ExclusiveLockResult;
use crate::error::ToolError;
use crate::format::{OutputFormat, ToolResult};
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};

/// The prefix that triggers exclusive lock semantics.
const LOCK_PREFIX: &str = "lock:";

/// Check if a forward-slash normalized string begins with a Windows drive prefix (`C:/...`).
fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// Collapse `.` and `..` segments in a forward-slash path across Unix, Windows, and
/// repo-relative paths without prepending the server host's CWD (`$HOME` under systemd).
pub(crate) fn normalize_slash_path(raw: &str) -> String {
    let slashed = raw.trim().replace('\\', "/");
    if slashed.is_empty() {
        return ".".to_string();
    }

    let (prefix, rest, is_abs) = if has_windows_drive_prefix(&slashed) {
        let drive = format!("{}:", (slashed.as_bytes()[0] as char).to_ascii_uppercase());
        (Some(drive), &slashed[3..], true)
    } else if let Some(stripped) = slashed.strip_prefix('/') {
        (None, stripped, true)
    } else {
        (None, slashed.as_str(), false)
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if let Some(&last) = stack.last()
                && last != ".."
            {
                stack.pop();
            } else if !is_abs {
                stack.push("..");
            }
        } else {
            stack.push(seg);
        }
    }

    let joined = stack.join("/");
    match (prefix, is_abs) {
        (Some(drive), _) => {
            if joined.is_empty() {
                format!("{}/", drive)
            } else {
                format!("{}/{}", drive, joined)
            }
        }
        (None, true) => format!("/{}", joined),
        (None, false) => {
            if joined.is_empty() {
                ".".to_string()
            } else {
                joined
            }
        }
    }
}

/// Normalize a file path for cross-machine coordination.
///
/// - Converts Windows backslashes to `/` and resolves `.` / `..` without prepending
///   the server host's working directory.
/// - When `worktree_root` is known, strips the worktree prefix so absolute paths from
///   macOS (`/Volumes/.../src/lib.rs`), Linux (`/data/.../src/lib.rs`), Windows
///   (`C:\dv\...\src\lib.rs`), and relative paths (`src/lib.rs`) all normalize to `"src/lib.rs"`.
pub(crate) fn normalize_file_path_with_root(path: &str, worktree_root: Option<&str>) -> String {
    let norm = normalize_slash_path(path);
    if let Some(root) = worktree_root {
        let root_norm = normalize_slash_path(root);
        let root_trimmed = root_norm.trim_end_matches('/');
        if !root_trimmed.is_empty() && root_trimmed != "." {
            if has_windows_drive_prefix(&norm) && has_windows_drive_prefix(root_trimmed) {
                if norm.len() > root_trimmed.len()
                    && norm.as_bytes()[root_trimmed.len()] == b'/'
                    && norm[..root_trimmed.len()].eq_ignore_ascii_case(root_trimmed)
                {
                    return norm[root_trimmed.len() + 1..].to_string();
                }
            } else if let Some(rel) = norm
                .strip_prefix(root_trimmed)
                .and_then(|r| r.strip_prefix('/'))
                && !rel.is_empty()
            {
                return rel.to_string();
            }
        }
    }
    norm
}

#[cfg(test)]
pub(crate) fn normalize_file_path(path: &str) -> String {
    normalize_file_path_with_root(path, None)
}

/// Normalize a vector of file paths against an optional worktree root.
fn normalize_file_paths_with_root(paths: Vec<String>, root: Option<&str>) -> Vec<String> {
    paths
        .into_iter()
        .map(|p| normalize_file_path_with_root(&p, root))
        .collect()
}

/// Format milliseconds as human-readable duration (e.g., "5m 30s", "2h 15m")
fn format_duration(ms: i64) -> String {
    if ms < 1000 {
        return format!("{}ms", ms);
    }
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{}s", secs);
    }
    let mins = secs / 60;
    if mins < 60 {
        let rem_secs = secs % 60;
        return if rem_secs > 0 {
            format!("{}m {}s", mins, rem_secs)
        } else {
            format!("{}m", mins)
        };
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    if rem_mins > 0 {
        format!("{}h {}m", hours, rem_mins)
    } else {
        format!("{}h", hours)
    }
}

pub fn get_tools(prompts: &Prompts) -> Vec<Tool> {
    vec![
        make_tool_with_prompts(
            "mark_file",
            "Mark a file to signal intent to work on it (advisory, non-blocking). Returns warning if another agent has marked the file. Track changes via mark_updates.\n\nUse the `lock:` prefix for exclusive locks: `lock:resource-name` will reject (not just warn) if another agent holds the lock. Example: `mark_file(file=\"lock:git-commit\")` acquires a mutual-exclusion lock on the resource \"git-commit\".",
            json!({
                "agent": {
                    "type": "string",
                    "description": "Agent ID"
                },
                "file": {
                    "oneOf": [
                        { "type": "string" },
                        { "type": "array", "items": { "type": "string" } }
                    ],
                    "description": "Relative file path, array of file paths, or lock resource(s) with 'lock:' prefix (e.g. 'lock:git-commit' for exclusive locks)"
                },
                "task": {
                    "type": "string",
                    "description": "Optional task ID to associate with the mark (for auto-cleanup when task completes)"
                },
                "reason": {
                    "type": "string",
                    "description": "Optional reason for marking (visible to other agents)"
                }
            }),
            vec!["agent", "file"],
            prompts,
        ),
        make_tool_with_prompts(
            "unmark_file",
            "Remove mark from a file. Optionally include a note for the next agent.",
            json!({
                "agent": {
                    "type": "string",
                    "description": "Agent ID"
                },
                "file": {
                    "oneOf": [
                        { "type": "string" },
                        { "type": "array", "items": { "type": "string" } }
                    ],
                    "description": "Relative file path, array of paths, or '*' to unmark all files held by this agent"
                },
                "task": {
                    "type": "string",
                    "description": "Optional task ID - unmark all files associated with this task"
                },
                "reason": {
                    "type": "string",
                    "description": "Optional reason/note for next agent"
                }
            }),
            vec!["agent"],
            prompts,
        ),
        make_tool_with_prompts(
            "list_marks",
            "Get current file marks. Requires at least one filter: agent, task, or files.",
            json!({
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Specific file paths to check"
                },
                "agent": {
                    "type": "string",
                    "description": "Filter by agent ID"
                },
                "task": {
                    "type": "string",
                    "description": "Filter by task ID"
                }
            }),
            vec![],
            prompts,
        ),
        make_tool_with_prompts(
            "mark_updates",
            "Poll for file mark changes since last call. Returns new marks and removals. Use for coordination between agents.",
            json!({
                "agent": {
                    "type": "string",
                    "description": "Agent ID (tracks poll position)"
                }
            }),
            vec!["agent"],
            prompts,
        ),
    ]
}

pub fn mark_file(db: &Database, args: Value) -> Result<Value> {
    let worker_id = get_string(&args, "agent").ok_or_else(|| ToolError::missing_field("agent"))?;
    let file_paths =
        get_string_or_array(&args, "file").ok_or_else(|| ToolError::missing_field("file"))?;
    let task_id = get_string(&args, "task");
    let reason = get_string(&args, "reason");

    // Separate lock: prefixed paths from regular file paths
    let mut lock_paths: Vec<String> = Vec::new();
    let mut regular_paths: Vec<String> = Vec::new();

    for path in file_paths {
        if path.starts_with(LOCK_PREFIX) {
            // lock: namespace - store as-is (no path normalization)
            lock_paths.push(path);
        } else {
            regular_paths.push(path);
        }
    }

    // Normalize regular file paths relative to worker's worktree root (if bound)
    let wt_root = db.get_worker_worktree_path(&worker_id).ok().flatten();
    let normalized_regular = normalize_file_paths_with_root(regular_paths, wt_root.as_deref());

    let mut results = Vec::new();
    let mut warnings = Vec::new();
    let mut locks_acquired = Vec::new();

    // Process exclusive locks first - fail fast on conflicts
    for lock_path in &lock_paths {
        let result = db.lock_file_exclusive(
            lock_path.clone(),
            &worker_id,
            reason.clone(),
            task_id.clone(),
        )?;

        match result {
            ExclusiveLockResult::HeldByOther(other_agent) => {
                // Exclusive lock conflict - return error immediately
                return Err(ToolError::lock_conflict(lock_path, &other_agent).into());
            }
            ExclusiveLockResult::Acquired => {
                locks_acquired.push(lock_path.clone());
            }
            ExclusiveLockResult::AlreadyHeldBySelf => {
                locks_acquired.push(lock_path.clone());
            }
        }
    }

    // Process advisory marks (existing behavior)
    for file_path in &normalized_regular {
        let warning = db.lock_file(
            file_path.clone(),
            &worker_id,
            reason.clone(),
            task_id.clone(),
        )?;

        if let Some(other_agent) = warning {
            warnings.push(json!({
                "file": file_path,
                "marked_by": other_agent
            }));
        }
        results.push(file_path.clone());
    }

    let mut response = json!({
        "success": true,
        "marked": results
    });

    if !locks_acquired.is_empty() {
        response["locks_acquired"] = json!(locks_acquired);
    }

    if !warnings.is_empty() {
        response["warnings"] = json!(warnings);
    }

    Ok(response)
}

pub fn unmark_file(db: &Database, args: Value) -> Result<Value> {
    let worker_id = get_string(&args, "agent").ok_or_else(|| ToolError::missing_field("agent"))?;
    let reason = get_string(&args, "reason");
    let task_id = get_string(&args, "task");

    // If task_id is provided, unmark all files for that task
    if let Some(tid) = task_id {
        let unmarked = db.release_task_locks_verbose(&tid, reason)?;
        return Ok(json!({
            "success": true,
            "unmarked": unmarked.iter().map(|(f, w)| json!({
                "file": f,
                "agent": w
            })).collect::<Vec<_>>(),
            "count": unmarked.len()
        }));
    }

    // Get file parameter - can be string, array, or '*'
    let file_param = get_string_or_array_or_wildcard(&args, "file");

    match file_param {
        Some(IdList::Wildcard) => {
            // Wildcard: unmark all files held by this agent
            let unmarked = db.release_worker_locks_verbose(&worker_id, reason)?;
            Ok(json!({
                "success": true,
                "unmarked": unmarked.iter().map(|(f, w)| json!({
                    "file": f,
                    "agent": w
                })).collect::<Vec<_>>(),
                "count": unmarked.len()
            }))
        }
        Some(IdList::Ids(files)) => {
            // Separate lock: paths (no normalization) from regular paths (normalize)
            let wt_root = db.get_worker_worktree_path(&worker_id).ok().flatten();
            let mut all_paths: Vec<String> = Vec::new();
            for f in files {
                if f.starts_with(LOCK_PREFIX) {
                    all_paths.push(f);
                } else {
                    all_paths.push(normalize_file_path_with_root(&f, wt_root.as_deref()));
                }
            }
            // Unmark each one
            let unmarked = db.unlock_files_verbose(all_paths, &worker_id, reason)?;
            Ok(json!({
                "success": true,
                "unmarked": unmarked.iter().map(|(f, w)| json!({
                    "file": f,
                    "agent": w
                })).collect::<Vec<_>>(),
                "count": unmarked.len()
            }))
        }
        None => {
            // No file specified and no task - error
            Err(ToolError::missing_field("file or task").into())
        }
    }
}

pub fn list_marks(db: &Database, default_format: OutputFormat, args: Value) -> Result<ToolResult> {
    let files = get_string_or_array(&args, "files");
    let worker_id = get_string(&args, "agent");
    let task_id = get_string(&args, "task");
    let format = get_string(&args, "format")
        .and_then(|s| OutputFormat::parse(&s))
        .unwrap_or(default_format);

    // Require at least one filter
    if files.is_none() && worker_id.is_none() && task_id.is_none() {
        return Err(ToolError::invalid_value(
            "filter",
            "At least one filter required: agent, task, or files",
        )
        .into());
    }

    // Normalize file paths in the filter if provided (skip lock: prefixed paths)
    let wt_root = worker_id
        .as_deref()
        .and_then(|wid| db.get_worker_worktree_path(wid).ok().flatten());
    let normalized_files = files.map(|paths| {
        paths
            .into_iter()
            .map(|p| {
                if p.starts_with(LOCK_PREFIX) {
                    p
                } else {
                    normalize_file_path_with_root(&p, wt_root.as_deref())
                }
            })
            .collect()
    });

    let marks = db.get_file_locks(normalized_files, worker_id.as_deref(), task_id.as_deref())?;
    let now = crate::db::now_ms();

    match format {
        OutputFormat::Markdown => {
            let mut md = String::from("# File Marks\n\n");
            if marks.is_empty() {
                md.push_str("No marks found.\n");
            } else {
                md.push_str("| File | Type | Agent | Task | Reason | Age |\n");
                md.push_str("|------|------|-------|------|--------|-----|\n");
                for (path, mark) in &marks {
                    let age_ms = now - mark.locked_at;
                    let age_str = format_duration(age_ms);
                    let lock_type = if path.starts_with(LOCK_PREFIX) {
                        "exclusive"
                    } else {
                        "advisory"
                    };
                    md.push_str(&format!(
                        "| {} | {} | {} | {} | {} | {} |\n",
                        path,
                        lock_type,
                        mark.worker_id,
                        mark.task_id.as_deref().unwrap_or("-"),
                        mark.reason.as_deref().unwrap_or("-"),
                        age_str
                    ));
                }
            }
            Ok(ToolResult::Raw(md))
        }
        OutputFormat::Json => {
            let marks_json: Vec<Value> = marks
                .into_iter()
                .map(|(path, mark)| {
                    let is_lock = path.starts_with(LOCK_PREFIX);
                    let age_ms = now - mark.locked_at;
                    json!({
                        "file": path,
                        "is_lock": is_lock,
                        "agent": mark.worker_id,
                        "task_id": mark.task_id,
                        "reason": mark.reason,
                        "marked_at": crate::types::ms_to_iso(mark.locked_at),
                        "mark_age_ms": age_ms
                    })
                })
                .collect();

            Ok(ToolResult::Json(json!({ "marks": marks_json })))
        }
    }
}

/// Async version of mark_updates.
pub async fn mark_updates_async(db: std::sync::Arc<Database>, args: Value) -> Result<Value> {
    let worker_id = get_string(&args, "agent").ok_or_else(|| ToolError::missing_field("agent"))?;

    // Run on blocking thread pool since db operations are synchronous
    let updates = tokio::task::spawn_blocking(move || db.claim_updates(&worker_id))
        .await
        .map_err(|e| anyhow::anyhow!("Task join error: {}", e))??;

    Ok(json!({
        "new_marks": updates.new_claims.iter().map(|e| json!({
            "file": e.file_path,
            "agent": e.worker_id,
            "reason": e.reason,
            "marked_at": crate::types::ms_to_iso(e.timestamp)
        })).collect::<Vec<_>>(),
        "removed_marks": updates.dropped_claims.iter().map(|e| json!({
            "file": e.file_path,
            "agent": e.worker_id,
            "reason": e.reason,
            "removed_at": crate::types::ms_to_iso(e.timestamp)
        })).collect::<Vec<_>>(),
        "sequence": updates.sequence
    }))
}

/// Synchronous version of mark_updates.
pub fn mark_updates(db: &Database, args: Value) -> Result<Value> {
    let worker_id = get_string(&args, "agent").ok_or_else(|| ToolError::missing_field("agent"))?;

    let updates = db.claim_updates(&worker_id)?;

    Ok(json!({
        "new_marks": updates.new_claims.iter().map(|e| json!({
            "file": e.file_path,
            "agent": e.worker_id,
            "reason": e.reason,
            "marked_at": crate::types::ms_to_iso(e.timestamp)
        })).collect::<Vec<_>>(),
        "removed_marks": updates.dropped_claims.iter().map(|e| json!({
            "file": e.file_path,
            "agent": e.worker_id,
            "reason": e.reason,
            "removed_at": crate::types::ms_to_iso(e.timestamp)
        })).collect::<Vec<_>>(),
        "sequence": updates.sequence
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_path_components() {
        assert_eq!(normalize_file_path("/foo/./bar/./baz"), "/foo/bar/baz");
        assert_eq!(normalize_file_path("/foo/bar/../baz"), "/foo/baz");
        assert_eq!(normalize_file_path("/foo/bar/./baz/../qux"), "/foo/bar/qux");
    }

    #[test]
    fn test_cross_os_and_worktree_relative_normalization() {
        assert_eq!(
            normalize_file_path_with_root("C:\\dv\\alpha\\src\\lib.rs", Some("c:\\dv\\alpha")),
            "src/lib.rs"
        );
        assert_eq!(
            normalize_file_path_with_root(
                "/Volumes/ext/dv/alpha-w4/src/lib.rs",
                Some("/Volumes/ext/dv/alpha-w4/")
            ),
            "src/lib.rs"
        );
        assert_eq!(
            normalize_file_path_with_root("./src/../src/lib.rs", Some("/srv/dv/alpha")),
            "src/lib.rs"
        );
        assert_eq!(normalize_file_path("C:\\foo\\bar\\baz"), "C:/foo/bar/baz");
    }

    #[test]
    fn test_normalize_file_paths() {
        let paths = vec!["src/main.rs".to_string(), "./src/lib.rs".to_string()];
        let normalized = normalize_file_paths_with_root(paths, None);
        assert_eq!(normalized, vec!["src/main.rs", "src/lib.rs"]);
    }
}

//! Gate checking tools.
//!
//! Tools for pre-flight checking gate requirements before status/phase transitions.

use super::{get_string, get_string_or_array, make_tool, make_tool_with_prompts};
use crate::config::workflows::WorkflowsConfig;
use crate::config::{AppConfig, GateEnforcement, Prompts};
use crate::db::Database;
use crate::error::{ErrorCode, ToolError};
use crate::gates::{GateResult, evaluate_gates, testing_gates, with_project_overlay};
use anyhow::Result;
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// Get the gate-related tools.
pub fn get_tools(prompts: &Prompts) -> Vec<Tool> {
    vec![
        make_tool_with_prompts(
            "check_gates",
            "Check gate requirements for a task before attempting a status/phase transition. Returns unsatisfied gates with overall status (pass/warn/fail).",
            json!({
                "task": {
                    "type": "string",
                    "description": "Task ID to check gates for"
                }
            }),
            vec!["task"],
            prompts,
        ),
        make_tool(
            "gate_run",
            "Record a scheduled run ( full ctest, ASan, UBSan ) on every finding of a project in testing that it covers, in one call ( task-GATES-2 ). For each finding whose commit attachments are all ancestors of the run's commit ( git merge-base --is-ancestor in `repo` ), or each finding named in `tasks`: attaches gate/<gate> `pass at <commit>, <note>` ( or `fail at <commit>: <note>` ). A pass completes each finding whose testing gates have all passed ( the project's overlay applies even if the caller lacks it ); a fail moves nothing and lists the findings for the coordinator to send back ( update(status=\"pending\") ).",
            json!({
                "worker_id": { "type": "string", "description": "The seat recording the run ( the coordinator )." },
                "project": { "type": "string", "description": "The project ( seat-name suffix ); its sub-projects too." },
                "gate": { "type": "string", "description": "The gate the run answers: ctest, asan, ubsan ( or gate/ctest ... )." },
                "commit": { "type": "string", "description": "The commit the run was made at ( hex hash )." },
                "result": { "type": "string", "enum": ["pass", "fail"], "description": "The run's result." },
                "note": { "type": "string", "description": "What ran: e.g. `release ctest -j 24, 1650 tests` or the failure." },
                "repo": { "type": "string", "description": "The repository's path on the server's machine, to find which findings' commits the run covers." },
                "tasks": { "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "Instead of or with `repo`: only these findings, taken as covered when no repo is given." }
            }),
            vec!["worker_id", "project", "gate", "commit", "result"],
        ),
    ]
}

/// Whether `s` is a commit hash: 7 to 40 hex digits.
fn is_hash(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// The commit hashes a finding's `commit` attachments name: the first hash-like word of each.
fn finding_commits(db: &Database, task_id: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for a in db.get_attachments_full(task_id, true)? {
        if a.attachment_type == "commit"
            && let Some(h) = a
                .content
                .split(|c: char| !c.is_ascii_alphanumeric())
                .find(|w| is_hash(w))
        {
            let h = h.to_ascii_lowercase();
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    Ok(out)
}

/// Whether `commit` is an ancestor of ( or is ) `run` in `repo`: Ok(true / false), or Err with git's word.
fn is_ancestor(repo: &str, commit: &str, run: &str) -> std::result::Result<bool, String> {
    let out = Command::new("git")
        .args(["-C", repo, "-c", "core.fsmonitor=false"])
        .args(["merge-base", "--is-ancestor", commit, run])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

/// Record a scheduled run on the findings in testing it covers ( task-GATES-2 ). `workflow` is the caller's;
/// `config.workflows` gives the named overlays.
pub fn gate_run(
    db: &Database,
    config: &AppConfig,
    workflow: &WorkflowsConfig,
    args: Value,
) -> Result<Value> {
    let need = |k: &str| -> Result<String> {
        get_string(&args, k).ok_or_else(|| ToolError::missing_field(k).into())
    };
    let worker_id = need("worker_id")?;
    let project = need("project")?;
    let gate = need("gate")?;
    let gate = if gate.starts_with("gate/") {
        gate
    } else {
        format!("gate/{}", gate)
    };
    let commit = need("commit")?.trim().to_ascii_lowercase();
    if !is_hash(&commit) {
        return Err(ToolError::new(
            ErrorCode::InvalidFieldValue,
            format!(
                "commit must be a hex hash of 7 to 40 digits, got '{}'",
                commit
            ),
        )
        .into());
    }
    let result = need("result")?.to_ascii_lowercase();
    if result != "pass" && result != "fail" {
        return Err(ToolError::new(
            ErrorCode::InvalidFieldValue,
            format!("result must be pass or fail, got '{}'", result),
        )
        .into());
    }
    let note = get_string(&args, "note").unwrap_or_else(|| "scheduled run".into());
    let repo = get_string(&args, "repo");
    let named = get_string_or_array(&args, "tasks");
    if repo.is_none() && named.is_none() {
        return Err(ToolError::new(
            ErrorCode::InvalidFieldValue,
            "Give repo ( to find which findings the run covers ) or tasks ( the findings it covers ).",
        )
        .into());
    }
    if let Some(r) = &repo
        && !Path::new(r).is_dir()
    {
        return Err(ToolError::new(
            ErrorCode::InvalidPath,
            format!("repo '{}' is not a directory on the server's machine", r),
        )
        .into());
    }

    let wf = with_project_overlay(db, workflow, &config.workflows, Some(&project));
    let gates = testing_gates(&wf);
    let content = if result == "pass" {
        format!("pass at {}, {}", commit, note)
    } else {
        format!("fail at {}: {}", commit, note)
    };

    let in_project = |p: &Option<String>| {
        p.as_ref()
            .is_some_and(|fp| *fp == project || fp.starts_with(&format!("{}_", project)))
    };
    let findings = db.list_findings()?;
    let mut skipped = Vec::new();
    if let Some(ids) = &named {
        for id in ids {
            match findings.iter().find(|f| &f.grade.task_id == id) {
                None => skipped.push(json!({ "task": id, "why": "not a finding" })),
                Some(f) if !in_project(&f.grade.project) => {
                    skipped.push(json!({ "task": id, "why": "not in this project" }))
                }
                Some(f) if f.status != "testing" => {
                    skipped.push(json!({ "task": id, "why": format!("status {}", f.status) }))
                }
                Some(_) => {}
            }
        }
    }
    let candidates: Vec<&crate::db::grades::Finding> = findings
        .iter()
        .filter(|f| f.status == "testing" && in_project(&f.grade.project))
        .filter(|f| {
            named
                .as_ref()
                .is_none_or(|ids| ids.contains(&f.grade.task_id))
        })
        .collect();

    let mut recorded = Vec::new();
    let mut completed = Vec::new();
    let mut still_open = Vec::new();
    let mut not_covered = Vec::new();
    let mut no_commit = Vec::new();
    let mut errors = Vec::new();
    for f in candidates {
        let id = f.grade.task_id.clone();
        let commits = finding_commits(db, &id)?;
        if let Some(r) = &repo {
            if commits.is_empty() {
                no_commit.push(json!(id));
                continue;
            }
            let mut covered = true;
            let mut err = None;
            for c in &commits {
                match is_ancestor(r, c, &commit) {
                    Ok(true) => {}
                    Ok(false) => covered = false,
                    Err(e) => err = Some(format!("{}: {}", c, e)),
                }
            }
            if let Some(e) = err {
                errors.push(json!({ "task": id, "error": e }));
                continue;
            }
            if !covered {
                not_covered.push(json!({ "task": id, "commits": commits }));
                continue;
            }
        }
        let upd = |a: Value| {
            crate::tools::tasks::update(
                crate::tools::tasks::UpdateOptions {
                    db,
                    config,
                    workflows: &wf,
                },
                a,
            )
        };
        if let Err(e) = upd(json!({
            "worker_id": worker_id, "task": id,
            "attachments": [{ "type": gate, "content": content }]
        })) {
            errors.push(json!({ "task": id, "error": e.to_string() }));
            continue;
        }
        recorded.push(json!({ "task": id, "commits": commits }));
        if result != "pass" {
            continue;
        }
        let open: Vec<String> = evaluate_gates(db, &id, &gates)?
            .unsatisfied_gates
            .into_iter()
            .filter(|g| g.enforcement != GateEnforcement::Allow)
            .map(|g| g.gate_type)
            .collect();
        if !open.is_empty() {
            still_open.push(json!({ "task": id, "open": open }));
            continue;
        }
        match upd(json!({
            "worker_id": worker_id, "task": id, "status": "completed",
            "reason": format!("{} passed at {}: every testing gate has passed", gate, commit)
        })) {
            Ok(_) => completed.push(json!(id)),
            Err(e) => errors.push(json!({ "task": id, "error": e.to_string() })),
        }
    }

    let mut out = json!({
        "gate": gate,
        "commit": commit,
        "result": result,
        "recorded": recorded,
        "not_covered": not_covered,
    });
    if result == "pass" {
        out["completed"] = json!(completed);
        out["still_open"] = json!(still_open);
    } else {
        let back: Vec<Value> = recorded.iter().map(|r| r["task"].clone()).collect();
        out["send_back"] = json!(back);
        out["hint"] = json!(
            "The run failed: send each finding in send_back back with update(status=\"pending\") and deal the fix."
        );
    }
    if !no_commit.is_empty() {
        out["no_commit"] = json!(no_commit);
    }
    if !skipped.is_empty() {
        out["skipped"] = json!(skipped);
    }
    if !errors.is_empty() {
        out["errors"] = json!(errors);
    }
    Ok(out)
}

/// Check gates for a task.
///
/// This tool allows agents to pre-flight check gate requirements before attempting
/// a status/phase transition. It evaluates all exit gates for the task's current
/// status and phase, returning only unsatisfied gates.
///
/// # Response format
/// ```json
/// {
///   "status": "pass" | "warn" | "fail",
///   "gates": [
///     {
///       "type": "gate/tests",
///       "enforcement": "reject",
///       "description": "Attach test results",
///       "satisfied": false
///     }
///   ]
/// }
/// ```
///
/// - "pass" = all gates satisfied OR only allow gates missing
/// - "warn" = some warn gates missing (would need force=true)
/// - "fail" = some reject gates missing (cannot proceed)
pub fn check_gates(db: &Database, workflows: &WorkflowsConfig, args: Value) -> Result<Value> {
    let task_id = get_string(&args, "task").ok_or_else(|| ToolError::missing_field("task"))?;

    // Get the task to find current status and phase
    let task = db
        .get_task(&task_id)?
        .ok_or_else(|| ToolError::new(crate::error::ErrorCode::TaskNotFound, "Task not found"))?;

    // Collect all applicable gates (status + phase exit gates)
    let mut all_gates = Vec::new();

    // Get exit gates for current status
    let status_gates = workflows.get_status_exit_gates(&task.status);
    all_gates.extend(status_gates.into_iter().cloned());

    // Get exit gates for current phase (if set)
    if let Some(ref phase) = task.phase {
        let phase_gates = workflows.get_phase_exit_gates(phase);
        all_gates.extend(phase_gates.into_iter().cloned());
    }

    // Evaluate gates
    let result = evaluate_gates(db, &task_id, &all_gates)?;

    // Build response in the required format
    let gates: Vec<Value> = result
        .unsatisfied_gates
        .iter()
        .map(gate_result_to_json)
        .collect();

    Ok(json!({
        "status": result.status,
        "gates": gates
    }))
}

/// Convert a GateResult to the response JSON format.
fn gate_result_to_json(gate: &GateResult) -> Value {
    json!({
        "type": gate.gate_type,
        "enforcement": gate.enforcement,
        "description": gate.description,
        "satisfied": gate.satisfied
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gate_result_to_json() {
        use crate::config::GateEnforcement;

        let gate = GateResult {
            gate_type: "gate/tests".to_string(),
            enforcement: GateEnforcement::Reject,
            description: "Attach test results".to_string(),
            satisfied: false,
        };

        let json = gate_result_to_json(&gate);
        assert_eq!(json["type"], "gate/tests");
        assert_eq!(json["enforcement"], "reject");
        assert_eq!(json["description"], "Attach test results");
        assert_eq!(json["satisfied"], false);
    }
}

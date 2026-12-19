//! Gate evaluation logic for workflow transitions.
//!
//! Gates are checklist items that must be satisfied before transitioning out of
//! a status or phase. A gate is satisfied when the task has an attachment with
//! a matching type (e.g., "gate/tests", "gate/commit").

use crate::config::workflows::WorkflowsConfig;
use crate::config::{GateDefinition, GateEnforcement};
use crate::db::Database;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// The server's live workflows, kept for readers with no seat ( the dashboard's Gates column, task-GATES-2 ). Set at
/// start and on every config reload.
static LIVE_WORKFLOWS: RwLock<Option<Arc<WorkflowsConfig>>> = RwLock::new(None);

/// Record the server's live workflows ( at start and on reload ).
pub fn set_live_workflows(workflows: Arc<WorkflowsConfig>) {
    if let Ok(mut w) = LIVE_WORKFLOWS.write() {
        *w = Some(workflows);
    }
}

/// The server's live workflows, or the defaults before the server has set them ( tests ).
pub fn live_workflows() -> Arc<WorkflowsConfig> {
    LIVE_WORKFLOWS
        .read()
        .ok()
        .and_then(|w| w.clone())
        .unwrap_or_else(|| Arc::new(WorkflowsConfig::default()))
}

/// `workflow` with the overlay named for `project` applied on top, when there is one and it is not applied already
/// ( task-GATES-2 ). A project's gates live in the overlay of its name ( alpha: overlay-alpha.yaml ); a
/// sub-project ( alpha_ios ) takes its root's. So a seat that records a run without the overlay cannot complete
/// a finding past the project's gates.
pub fn with_project_overlay(
    db: &Database,
    workflow: &WorkflowsConfig,
    overlays: &WorkflowsConfig,
    project: Option<&str>,
) -> WorkflowsConfig {
    let mut wf = workflow.clone();
    if let Some(root) = project.and_then(|p| p.split('_').next())
        && !wf.active_overlays.iter().any(|o| o == root)
        && let Some(overlay) = crate::tools::overlays::lookup(db, &overlays.named_overlays, root)
    {
        wf.apply_overlay(&overlay);
        wf.active_overlays.push(root.to_string());
    }
    wf
}

/// The gates a finding in `testing` must pass to complete: the testing -> completed gates of `workflow`.
pub fn testing_gates(workflow: &WorkflowsConfig) -> Vec<GateDefinition> {
    workflow
        .get_status_exit_gates("testing")
        .into_iter()
        .filter(|g| g.applies_to("completed"))
        .cloned()
        .collect()
}

/// Each `gate/*` gate's state on a task ( task-GATES-2 ): `passed`, `n/a`, `failed`, or `open` ( nothing recorded ).
/// The gates in `required` come first, in order, then any other `gate/*` recorded on the task. The newest
/// attachment of a type decides, as in `evaluate_gates`.
pub fn gate_states(
    db: &Database,
    task_id: &str,
    required: &[String],
) -> Result<Vec<(String, &'static str)>> {
    let mut newest: Vec<(String, String)> = Vec::new();
    for a in db.get_attachments_full(task_id, true)? {
        if a.attachment_type.starts_with("gate/") {
            match newest.iter_mut().find(|(t, _)| *t == a.attachment_type) {
                Some(slot) => slot.1 = a.content,
                None => newest.push((a.attachment_type, a.content)),
            }
        }
    }
    let state = |t: &str| -> &'static str {
        match newest.iter().find(|(n, _)| n == t) {
            None => "open",
            Some((_, c)) if c.trim_start().to_ascii_lowercase().starts_with("n/a") => "n/a",
            Some((_, c)) if gate_content_passes(c) => "passed",
            Some(_) => "failed",
        }
    };
    let mut out: Vec<(String, &'static str)> = required
        .iter()
        .filter(|t| t.starts_with("gate/"))
        .map(|t| (t.clone(), state(t)))
        .collect();
    for (t, _) in &newest {
        if !out.iter().any(|(o, _)| o == t) {
            out.push((t.clone(), state(t)));
        }
    }
    Ok(out)
}

/// Result of evaluating a single gate.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateResult {
    /// The attachment type that would satisfy this gate.
    pub gate_type: String,
    /// Enforcement level for this gate.
    pub enforcement: GateEnforcement,
    /// Human-readable description of what this gate requires.
    pub description: String,
    /// Whether the gate is satisfied (always false in unsatisfied_gates list).
    pub satisfied: bool,
}

/// Aggregated result of evaluating all gates for a transition.
#[derive(Debug, Serialize, Deserialize)]
pub struct GateCheckResult {
    /// Overall status: "pass", "warn", or "fail"
    pub status: String,
    /// Only unsatisfied gates are included
    pub unsatisfied_gates: Vec<GateResult>,
}

/// Whether a `gate/*` attachment's content passes its gate: it begins `pass` or `n/a`, case ignored.
pub fn gate_content_passes(content: &str) -> bool {
    let c = content.trim_start().to_ascii_lowercase();
    c.starts_with("pass") || c.starts_with("n/a")
}

/// Evaluate gates for a task against its attachments.
/// Returns only unsatisfied gates.
///
/// # Arguments
/// * `db` - Database handle for fetching attachments
/// * `task_id` - The task ID to check gates for
/// * `gates` - List of gate definitions to evaluate
///
/// # Returns
/// A `GateCheckResult` with:
/// - `status`: "pass" if all gates satisfied, "warn" if only warn-level gates unsatisfied,
///   "fail" if any reject-level gates are unsatisfied
/// - `unsatisfied_gates`: List of gates that are not satisfied
pub fn evaluate_gates(
    db: &Database,
    task_id: &str,
    gates: &[GateDefinition],
) -> Result<GateCheckResult> {
    // Get all attachment types for this task
    let attachments = db.get_attachments(task_id)?;
    // A `gate/*` gate passes only when its newest attachment begins `pass` or `n/a` ( task-GATES-1 ): a recorded
    // failure, or a later run that failed, does not pass it. Other types ( commit, report ) count by being there.
    let mut newest_gate: HashMap<String, String> = HashMap::new();
    if attachments
        .iter()
        .any(|a| a.attachment_type.starts_with("gate/"))
    {
        for a in db.get_attachments_full(task_id, true)? {
            if a.attachment_type.starts_with("gate/") {
                newest_gate.insert(a.attachment_type.clone(), a.content.clone());
            }
        }
    }
    let attachment_types: HashSet<String> = attachments
        .iter()
        .filter(|a| {
            !a.attachment_type.starts_with("gate/")
                || newest_gate
                    .get(&a.attachment_type)
                    .is_some_and(|c| gate_content_passes(c))
        })
        .map(|a| a.attachment_type.clone())
        .collect();

    let mut unsatisfied_gates = Vec::new();
    let mut has_reject = false;
    let mut has_warn = false;

    for gate in gates {
        let satisfied = attachment_types.contains(&gate.gate_type);

        if !satisfied {
            match gate.enforcement {
                GateEnforcement::Reject => has_reject = true,
                GateEnforcement::Warn => has_warn = true,
                GateEnforcement::Allow => {} // Still include in results but doesn't affect status
            }

            unsatisfied_gates.push(GateResult {
                gate_type: gate.gate_type.clone(),
                enforcement: gate.enforcement,
                description: gate.description.clone(),
                satisfied: false,
            });
        }
        // Satisfied gates are omitted from results per spec
    }

    let status = if has_reject {
        "fail".to_string()
    } else if has_warn {
        "warn".to_string()
    } else {
        "pass".to_string()
    };

    Ok(GateCheckResult {
        status,
        unsatisfied_gates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gate_check_result_status_pass() {
        // Empty unsatisfied gates should result in "pass"
        let result = GateCheckResult {
            status: "pass".to_string(),
            unsatisfied_gates: vec![],
        };
        assert_eq!(result.status, "pass");
    }

    #[test]
    fn test_gate_result_serialization() {
        let gate = GateResult {
            gate_type: "gate/tests".to_string(),
            enforcement: GateEnforcement::Warn,
            description: "Tests must pass".to_string(),
            satisfied: false,
        };

        let json = serde_json::to_string(&gate).unwrap();
        assert!(json.contains("gate/tests"));
        assert!(json.contains("warn"));
    }
}

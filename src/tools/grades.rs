//! Findings tools ( G1-G3 ): file and regrade a finding ( `grade` ), and the chart of a project's findings
//! ( `findings` ). A finding is a task with a grade; see `db::grades`.

use super::{get_i64, get_string, get_string_or_array, make_tool};
use crate::config::StatesConfig;
use crate::db::Database;
use crate::db::grades::{CLASSES, Finding, Grade, GradeInput, set_label};
use crate::error::ToolError;
use crate::format::{OutputFormat, ToolResult};
use anyhow::{Result, anyhow};
use chrono::{Local, NaiveDate, TimeZone};
use rmcp::model::Tool;
use serde_json::{Value, json};

/// The JSON schema of a grade's fields, shared by `grade` and `create`'s `grade` object.
pub fn grade_properties() -> Value {
    json!({
        "project": { "type": "string", "description": "The project: the seat-name suffix ( alpha, beta; parts join with an underscore, never a dash: beta_ui )." },
        "class": { "type": "string", "enum": CLASSES, "description": "release, soon, nit or later." },
        "set": { "type": "string", "description": "Who it is dealt to: opus/neon ( medium-end ) or fable/carbon ( high-end ). A model name or medium/high also works." },
        "effort": { "type": "string", "enum": ["low", "medium", "high", "xhigh", "max"], "description": "The effort level that set runs it at." },
        "estimate_ms": { "type": "integer", "description": "Estimated session time in milliseconds ( also sets the task's time_estimate_ms )." },
        "sanitizer": { "type": "string", "description": "The sanitizer run needed after it lands: none, asan, ubsan, asan+ubsan, ..." },
        "version": { "type": "string", "description": "Which release it is for: v1, v1.0.x, v1.x, ... Empty string clears." },
        "waits_on": { "type": "string", "description": "What it waits on besides its blocking tasks ( e.g. the owner ). Empty string clears." },
        "reason": { "type": "string", "description": "Why this grade ( kept in the grading history )." }
    })
}

pub fn get_tools() -> Vec<Tool> {
    let mut grade_props = grade_properties();
    let obj = grade_props.as_object_mut().unwrap();
    obj.insert(
        "worker_id".into(),
        json!({ "type": "string", "description": "The seat grading it." }),
    );
    obj.insert(
        "task".into(),
        json!({ "type": "string", "description": "The task ID." }),
    );
    vec![
        make_tool(
            "grade",
            "File or regrade a finding: give a task its project, class ( release/soon/nit/later ), set ( opus/neon or fable/carbon ), effort, estimate, sanitizer run, version ( the release it is for ) and waits-on. A reader grades what it files; the coordinator regrades. Fields left out keep their current value; each grade is kept in the task's grading history. A graded task is never deleted ( cancel it instead ); reopen a regression with update(status=\"pending\").",
            grade_props,
            vec!["worker_id", "task"],
        ),
        make_tool(
            "findings",
            "The chart: a project's findings, one row each ( Id, What, Class, Version, Deal to, Effort, Estimate, Sanitizer, Status, Waits on ) with counts by set and effort. Filter by project, class, version, set, open/closed, and a closed-date range ( closed_since=\"today\" ).",
            json!({
                "project": { "type": "string", "description": "Project ( seat-name suffix ); also lists its sub-projects ( parts join with an underscore, never a dash: beta lists beta_ui ). Omit for all." },
                "class": { "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "release, soon, nit, later, or several." },
                "set": { "type": "string", "description": "opus/neon or fable/carbon." },
                "version": { "oneOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }], "description": "The release it is for ( v1, v1.0.x, ... ), or several; \"-\" for findings with none." },
                "state": { "type": "string", "enum": ["open", "closed", "all"], "description": "open ( default ): not completed or cancelled. closed: completed or cancelled." },
                "closed_since": { "type": "string", "description": "Closed on or after: today, yesterday, YYYY-MM-DD or an RFC 3339 time ( local day )." },
                "closed_until": { "type": "string", "description": "Closed before the end of this day ( same forms )." },
                "history": { "type": "boolean", "description": "With one task in `task`: its whole grading history." },
                "task": { "type": "string", "description": "One task's grade ( with history=true, all its grades )." },
                "format": { "type": "string", "enum": ["markdown", "json"], "description": "markdown ( default ): the chart. json: the rows." }
            }),
            vec![],
        ),
    ]
}

/// Read a grade's fields from `args` ( the tool's arguments, or `create`'s `grade` object ).
pub fn grade_input(args: &Value) -> GradeInput {
    GradeInput {
        project: get_string(args, "project"),
        class: get_string(args, "class"),
        set: get_string(args, "set"),
        effort: get_string(args, "effort"),
        estimate_ms: get_i64(args, "estimate_ms"),
        sanitizer: get_string(args, "sanitizer"),
        version: get_string(args, "version"),
        waits_on: get_string(args, "waits_on"),
        reason: get_string(args, "reason"),
    }
}

pub fn grade(db: &Database, args: Value) -> Result<Value> {
    let worker_id =
        get_string(&args, "worker_id").ok_or_else(|| ToolError::missing_field("worker_id"))?;
    let task_id = get_string(&args, "task").ok_or_else(|| ToolError::missing_field("task"))?;
    let res = db.grade_task(&task_id, &worker_id, &grade_input(&args))?;
    let mut out = json!({ "graded": res.grade });
    if !res.pinned_skipped.is_empty() {
        out["pinned"] = json!(res.pinned_skipped);
    }
    Ok(out)
}

/// A day bound in local time: the start of the day named ( `end` = the start of the next day ).
fn day_bound(s: &str, end: bool) -> Result<i64> {
    let s = s.trim();
    let today = Local::now().date_naive();
    let date = match s.to_ascii_lowercase().as_str() {
        "today" => today,
        "yesterday" => today.pred_opt().unwrap(),
        _ => {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                return Ok(dt.timestamp_millis());
            }
            NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| {
                anyhow!(
                    "'{}' is not today, yesterday, YYYY-MM-DD or an RFC 3339 time",
                    s
                )
            })?
        }
    };
    let date = if end { date.succ_opt().unwrap() } else { date };
    let start = date.and_hms_opt(0, 0, 0).unwrap();
    Ok(Local
        .from_local_datetime(&start)
        .earliest()
        .ok_or_else(|| anyhow!("no local midnight on {}", date))?
        .timestamp_millis())
}

fn is_closed(status: &str, states: &StatesConfig) -> bool {
    status == "completed" || status == "cancelled" || states.is_terminal_state(status)
}

fn fmt_estimate(ms: Option<i64>) -> String {
    match ms {
        None => "-".into(),
        Some(ms) => {
            let min = (ms + 30_000) / 60_000;
            if min >= 60 {
                format!("{}h{:02}", min / 60, min % 60)
            } else {
                format!("{}m", min)
            }
        }
    }
}

fn chart(rows: &[Finding], states: &StatesConfig) -> String {
    let mut out = String::from(
        "| Id | What ( one line ) | Class | Version | Deal to | Effort | Estimate | Sanitizer | Status | Waits on |\n|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for f in rows {
        let g = &f.grade;
        let status = match (&f.seat, f.status.as_str()) {
            (Some(seat), s) if !is_closed(s, states) => format!("{} @{}", s, seat),
            (_, s) => s.to_string(),
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            f.grade.task_id,
            f.title.replace('|', "/"),
            g.class.as_deref().unwrap_or("-"),
            g.version.as_deref().unwrap_or("-"),
            g.grade_set.as_deref().map(set_label).unwrap_or("-"),
            g.effort.as_deref().unwrap_or("-"),
            fmt_estimate(g.estimate_ms),
            g.sanitizer.as_deref().unwrap_or("-"),
            status,
            g.waits_on
                .as_deref()
                .filter(|w| !w.is_empty())
                .unwrap_or("-"),
        ));
    }
    // Counts by set and effort, then by class.
    let mut by_set: std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>> =
        Default::default();
    let mut by_class: std::collections::BTreeMap<String, usize> = Default::default();
    let mut ungraded = 0;
    for f in rows {
        let g = &f.grade;
        match (&g.grade_set, &g.effort) {
            (Some(s), Some(e)) => {
                *by_set
                    .entry(set_label(s).to_string())
                    .or_default()
                    .entry(e.clone())
                    .or_default() += 1
            }
            _ => ungraded += 1,
        }
        *by_class
            .entry(g.class.clone().unwrap_or_else(|| "-".into()))
            .or_default() += 1;
    }
    let sets: Vec<String> = by_set
        .iter()
        .map(|(s, efforts)| {
            let mut e: Vec<(&String, &usize)> = efforts.iter().collect();
            e.sort_by_key(|(name, _)| std::cmp::Reverse(crate::db::grades::effort_rank(name)));
            format!(
                "{}: {}",
                s,
                e.iter()
                    .map(|(name, n)| format!("{} {}", n, name))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    out.push_str(&format!("\n{} findings", rows.len()));
    if !sets.is_empty() {
        out.push_str(&format!(". {}", sets.join("; ")));
    }
    if ungraded > 0 {
        out.push_str(&format!(". Not costed ( no set or effort ): {}", ungraded));
    }
    let classes: Vec<String> = CLASSES
        .iter()
        .filter_map(|c| by_class.get(*c).map(|n| format!("{} {}", n, c)))
        .collect();
    if !classes.is_empty() {
        out.push_str(&format!(". By class: {}", classes.join(", ")));
    }
    let waits: Vec<String> = rows
        .iter()
        .filter_map(|f| {
            f.grade
                .waits_on
                .as_deref()
                .filter(|w| !w.is_empty())
                .map(|w| format!("{} ( {} )", f.grade.task_id, w))
        })
        .collect();
    if !waits.is_empty() {
        out.push_str(&format!(". Waiting: {}", waits.join(", ")));
    }
    out.push_str(".\n");
    out
}

pub fn findings(
    db: &Database,
    states: &StatesConfig,
    default_format: OutputFormat,
    args: Value,
) -> Result<ToolResult> {
    // The chart is markdown unless JSON is asked for by name, whatever the server's default.
    let _ = default_format;
    let format = get_string(&args, "format")
        .and_then(|s| OutputFormat::parse(&s))
        .unwrap_or(OutputFormat::Markdown);

    if let Some(task_id) = get_string(&args, "task") {
        let history = args
            .get("history")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let grades: Vec<Grade> = if history {
            db.grade_history(&task_id)?
        } else {
            db.current_grade(&task_id)?.into_iter().collect()
        };
        let pinned = db.grade_pins(&task_id)?;
        let mut out = json!({ "task": task_id, "grades": grades });
        if !pinned.is_empty() {
            out["pinned"] = json!(pinned);
        }
        return Ok(ToolResult::Json(out));
    }

    let project = get_string(&args, "project");
    let classes = get_string_or_array(&args, "class").map(|v| {
        v.into_iter()
            .map(|c| c.to_ascii_lowercase())
            .collect::<Vec<_>>()
    });
    let set = get_string(&args, "set").and_then(|s| crate::db::grades::set_of(&s));
    let versions = get_string_or_array(&args, "version").map(|v| {
        v.into_iter()
            .map(|x| x.trim().to_string())
            .collect::<Vec<_>>()
    });
    let state = get_string(&args, "state").unwrap_or_else(|| "open".into());
    let since = get_string(&args, "closed_since")
        .map(|s| day_bound(&s, false))
        .transpose()?;
    let until = get_string(&args, "closed_until")
        .map(|s| day_bound(&s, true))
        .transpose()?;
    // A closed-date range asks for closed findings unless a state is given.
    let state = if (since.is_some() || until.is_some()) && get_string(&args, "state").is_none() {
        "closed".to_string()
    } else {
        state
    };

    let rows: Vec<Finding> = db
        .list_findings()?
        .into_iter()
        .filter(|f| match (&project, &f.grade.project) {
            (None, _) => true,
            (Some(p), Some(fp)) => fp == p || fp.starts_with(&format!("{}_", p)),
            (Some(_), None) => false,
        })
        .filter(|f| {
            classes
                .as_ref()
                .is_none_or(|cs| f.grade.class.as_ref().is_some_and(|c| cs.contains(c)))
        })
        .filter(|f| set.is_none_or(|s| f.grade.grade_set.as_deref() == Some(s)))
        .filter(|f| {
            versions.as_ref().is_none_or(|vs| {
                vs.iter()
                    .any(|v| f.grade.version.as_deref().unwrap_or("-") == v.as_str())
            })
        })
        .filter(|f| {
            let closed = is_closed(&f.status, states);
            match state.as_str() {
                "closed" => closed,
                "all" => true,
                _ => !closed,
            }
        })
        .filter(|f| {
            if since.is_none() && until.is_none() {
                return true;
            }
            let at = f.completed_at.unwrap_or(f.updated_at);
            since.is_none_or(|s| at >= s) && until.is_none_or(|u| at < u)
        })
        .collect();

    // Each finding in testing: its gates' states ( task-GATES-2 ), from the live workflows with its project's overlay.
    let live = crate::gates::live_workflows();
    let mut gates_of: Vec<Option<Vec<(String, &'static str)>>> = Vec::with_capacity(rows.len());
    for f in &rows {
        if f.status == "testing" {
            let wf =
                crate::gates::with_project_overlay(db, &live, &live, f.grade.project.as_deref());
            let required: Vec<String> = crate::gates::testing_gates(&wf)
                .into_iter()
                .map(|g| g.gate_type)
                .collect();
            gates_of.push(Some(crate::gates::gate_states(
                db,
                &f.grade.task_id,
                &required,
            )?));
        } else {
            gates_of.push(None);
        }
    }

    match format {
        OutputFormat::Json => {
            let mut out = serde_json::to_value(&rows)?;
            if let Some(arr) = out.as_array_mut() {
                for (row, gates) in arr.iter_mut().zip(&gates_of) {
                    if let Some(gates) = gates {
                        row["gates"] = json!(
                            gates
                                .iter()
                                .map(|(g, st)| json!({ "gate": g, "state": st }))
                                .collect::<Vec<_>>()
                        );
                    }
                }
            }
            Ok(ToolResult::Json(json!({ "findings": out })))
        }
        _ => {
            let mut out = chart(&rows, states);
            let in_test: Vec<String> = rows
                .iter()
                .zip(&gates_of)
                .filter_map(|(f, g)| g.as_ref().map(|g| (f, g)))
                .map(|(f, g)| {
                    let list: Vec<String> = g
                        .iter()
                        .map(|(t, st)| format!("{} {}", t.trim_start_matches("gate/"), st))
                        .collect();
                    format!(
                        "{} ( {} )",
                        f.grade.task_id,
                        if list.is_empty() {
                            "no gates".to_string()
                        } else {
                            list.join(", ")
                        }
                    )
                })
                .collect();
            if !in_test.is_empty() {
                out.push_str(&format!("In test: {}.\n", in_test.join("; ")));
            }
            Ok(ToolResult::Raw(out))
        }
    }
}

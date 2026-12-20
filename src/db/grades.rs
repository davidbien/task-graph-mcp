//! Findings and their grades ( G1, V014 ): the project issue database.
//!
//! A task with a grade is a finding. A reader files it graded ( `create(..., grade={...})` or `grade` ); the
//! coordinator regrades it ( `grade` again ). Each grade is a new row: the newest is the task's grade, the rest are
//! its history. Graded tasks are never deleted.

use super::{Database, now_ms};
use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::collections::HashMap;

/// The classes a finding can have, most urgent first.
pub const CLASSES: [&str; 4] = ["release", "soon", "nit", "later"];
/// Effort levels, lowest first.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Grade fields that the owner can pin independently from the dashboard.
pub const PINNABLE_FIELDS: [&str; 4] = ["class", "set", "effort", "sanitizer"];
/// The medium-end set ( Opus, Neon ) and the high-end set ( Fable, Carbon ).
pub const SET_MEDIUM: &str = "opus/neon";
pub const SET_HIGH: &str = "fable/carbon";

/// A grade as given: `None` keeps the field's current value on a regrade; `Some("")` clears it.
#[derive(Debug, Clone, Default)]
pub struct GradeInput {
    pub project: Option<String>,
    pub class: Option<String>,
    pub set: Option<String>,
    pub effort: Option<String>,
    pub estimate_ms: Option<i64>,
    pub sanitizer: Option<String>,
    pub version: Option<String>,
    pub waits_on: Option<String>,
    pub reason: Option<String>,
}

/// One grade row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grade {
    pub task_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(rename = "set", skip_serializing_if = "Option::is_none")]
    pub grade_set: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sanitizer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_on: Option<String>,
    pub graded_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub graded_at: i64,
}

fn row_to_grade(r: &rusqlite::Row<'_>) -> rusqlite::Result<Grade> {
    Ok(Grade {
        task_id: r.get("task_id")?,
        project: r.get("project")?,
        class: r.get("class")?,
        grade_set: r.get("grade_set")?,
        effort: r.get("effort")?,
        estimate_ms: r.get("estimate_ms")?,
        sanitizer: r.get("sanitizer")?,
        version: r.get("version")?,
        waits_on: r.get("waits_on")?,
        graded_by: r.get("graded_by")?,
        reason: r.get("reason")?,
        graded_at: r.get("graded_at")?,
    })
}

/// The set a name means: a set, a model of it, or the words medium / high. `None` for a name of neither.
pub fn set_of(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_lowercase().replace(' ', "");
    match n.as_str() {
        "opus/neon" | "opus" | "neon" | "medium" | "medium-end" => Some(SET_MEDIUM),
        "fable/carbon" | "fable" | "carbon" | "high" | "high-end" => Some(SET_HIGH),
        _ => None,
    }
}

/// How a set reads in the chart.
pub fn set_label(set: &str) -> &str {
    match set {
        SET_MEDIUM => "Opus / Neon",
        SET_HIGH => "Fable / Carbon",
        other => other,
    }
}

/// An effort level's rank ( low = 0 ), or `None` for an unknown word.
pub fn effort_rank(effort: &str) -> Option<usize> {
    EFFORTS
        .iter()
        .position(|e| e.eq_ignore_ascii_case(effort.trim()))
}

/// Result of grading a task from a session: the resulting grade and any pinned fields left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GradeResult {
    pub grade: Grade,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pinned_skipped: Vec<String>,
}

/// Validate and normalise a pinnable field name.
pub fn normalise_pin_field(field: &str) -> Result<&'static str> {
    let f = field.trim().to_ascii_lowercase();
    match f.as_str() {
        "class" => Ok("class"),
        "set" => Ok("set"),
        "effort" => Ok("effort"),
        "sanitizer" => Ok("sanitizer"),
        _ => Err(anyhow!(
            "pin field '{}' is not one of {:?}",
            f,
            PINNABLE_FIELDS
        )),
    }
}

fn pin_owner_display(by: &str) -> &str {
    if by.eq_ignore_ascii_case("owner") {
        "the owner"
    } else {
        by
    }
}

/// Check and normalise a grade's fields ( class, set, effort, sanitizer ); an error names the bad one.
pub fn normalise(input: &GradeInput) -> Result<GradeInput> {
    let mut g = input.clone();
    if let Some(c) = g.class.as_mut() {
        *c = c.trim().to_ascii_lowercase();
        if !c.is_empty() && !CLASSES.contains(&c.as_str()) {
            return Err(anyhow!("class '{}' is not one of {:?}", c, CLASSES));
        }
    }
    if let Some(s) = g.set.as_mut() {
        *s = s.trim().to_string();
        if !s.is_empty() {
            *s = set_of(s)
                .ok_or_else(|| anyhow!("set '{}' is not opus/neon or fable/carbon", s))?
                .to_string();
        }
    }
    if let Some(e) = g.effort.as_mut() {
        *e = e.trim().to_ascii_lowercase();
        if !e.is_empty() && effort_rank(e).is_none() {
            return Err(anyhow!("effort '{}' is not one of {:?}", e, EFFORTS));
        }
    }
    if let Some(s) = g.sanitizer.as_mut() {
        *s = s.trim().to_ascii_lowercase();
    }
    if let Some(v) = g.version.as_mut() {
        *v = v.trim().to_string();
    }
    if let Some(p) = g.project.as_mut() {
        *p = p.trim().to_string();
        if p.contains('-') {
            return Err(anyhow!(
                "project '{}' has a dash; join a part with an underscore: {}",
                p,
                p.replace('-', "_")
            ));
        }
    }
    Ok(g)
}

/// The newest grade of a task, if it has one.
pub(crate) fn current_grade_in_tx(conn: &Connection, task_id: &str) -> Result<Option<Grade>> {
    Ok(conn
        .query_row(
            "SELECT * FROM task_grades WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
            params![task_id],
            row_to_grade,
        )
        .optional()?)
}

/// Whether a task, or with `cascade` any task it contains, is a finding ( has a grade ).
pub(crate) fn any_graded_in_tx(
    conn: &Connection,
    task_id: &str,
    cascade: bool,
) -> Result<Option<String>> {
    let sql = if cascade {
        "WITH RECURSIVE tree(id) AS (
             SELECT ?1
             UNION SELECT d.to_task_id FROM dependencies d JOIN tree ON d.from_task_id = tree.id
             WHERE d.dep_type = 'contains')
         SELECT g.task_id FROM task_grades g JOIN tree ON g.task_id = tree.id LIMIT 1"
    } else {
        "SELECT task_id FROM task_grades WHERE task_id = ?1 LIMIT 1"
    };
    Ok(conn
        .query_row(sql, params![task_id], |r| r.get::<_, String>(0))
        .optional()?)
}

fn pick(new: &Option<String>, old: Option<String>) -> Option<String> {
    match new {
        Some(v) if v.is_empty() => None,
        Some(v) => Some(v.clone()),
        None => old,
    }
}

fn pick_respecting_pin(
    field: &str,
    new: &Option<String>,
    old: Option<String>,
    pins: &HashMap<String, String>,
    skipped: &mut Vec<String>,
) -> Option<String> {
    let desired = pick(new, old.clone());
    if desired != old
        && let Some(pinned_by) = pins.get(field)
    {
        skipped.push(format!(
            "{} pinned by {} ( {} ), not changed",
            field,
            pin_owner_display(pinned_by),
            old.as_deref().unwrap_or("-")
        ));
        return old;
    }
    desired
}

fn pins_in_tx(conn: &Connection, task_id: &str) -> Result<HashMap<String, String>> {
    let mut stmt =
        conn.prepare("SELECT field, pinned_by FROM task_grade_pins WHERE task_id = ?1")?;
    let rows = stmt
        .query_map(params![task_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<HashMap<_, _>, _>>()?;
    Ok(rows)
}

fn ordered_pin_names(pins: &HashMap<String, String>) -> Vec<String> {
    PINNABLE_FIELDS
        .iter()
        .filter(|f| pins.contains_key(**f))
        .map(|f| (*f).to_string())
        .collect()
}

fn finding_in_tx(conn: &Connection, task_id: &str) -> Result<Option<Finding>> {
    let mut finding = conn
        .query_row(
            "SELECT g.*, t.title, t.status, t.worker_id AS seat, t.created_at AS task_created_at,
                    t.completed_at, t.updated_at AS task_updated_at
             FROM task_grades g JOIN tasks t ON t.id = g.task_id
             WHERE g.task_id = ?1
               AND g.id = (SELECT MAX(id) FROM task_grades WHERE task_id = ?1)
               AND t.deleted_at IS NULL",
            params![task_id],
            |r| {
                Ok(Finding {
                    grade: row_to_grade(r)?,
                    title: r.get("title")?,
                    status: r.get("status")?,
                    seat: r.get("seat")?,
                    created_at: r.get("task_created_at")?,
                    completed_at: r.get("completed_at")?,
                    updated_at: r.get("task_updated_at")?,
                    pinned: Vec::new(),
                })
            },
        )
        .optional()?;
    if let Some(ref mut f) = finding {
        let pins = pins_in_tx(conn, task_id)?;
        f.pinned = ordered_pin_names(&pins);
    }
    Ok(finding)
}

fn same_grade_values(a: &Grade, b: &Grade) -> bool {
    a.project == b.project
        && a.class == b.class
        && a.grade_set == b.grade_set
        && a.effort == b.effort
        && a.estimate_ms == b.estimate_ms
        && a.sanitizer == b.sanitizer
        && a.version == b.version
        && a.waits_on == b.waits_on
}

impl Database {
    /// Grade or regrade a task from a session: unpinned fields replace the current grade's, the rest carry over.
    /// Pinned fields are left unchanged and named in `pinned_skipped`.
    pub fn grade_task(&self, task_id: &str, by: &str, input: &GradeInput) -> Result<GradeResult> {
        let g = normalise(input)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM tasks WHERE id = ?1",
                    params![task_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !exists {
                return Err(anyhow!("Task '{}' not found", task_id));
            }
            let old = current_grade_in_tx(&tx, task_id)?;
            let pins = pins_in_tx(&tx, task_id)?;
            let mut pinned_skipped = Vec::new();
            let o = |f: fn(&Grade) -> Option<String>| old.as_ref().and_then(f);
            let row = Grade {
                task_id: task_id.to_string(),
                project: pick(&g.project, o(|x| x.project.clone())),
                class: pick_respecting_pin(
                    "class",
                    &g.class,
                    o(|x| x.class.clone()),
                    &pins,
                    &mut pinned_skipped,
                ),
                grade_set: pick_respecting_pin(
                    "set",
                    &g.set,
                    o(|x| x.grade_set.clone()),
                    &pins,
                    &mut pinned_skipped,
                ),
                effort: pick_respecting_pin(
                    "effort",
                    &g.effort,
                    o(|x| x.effort.clone()),
                    &pins,
                    &mut pinned_skipped,
                ),
                estimate_ms: g.estimate_ms.or(old.as_ref().and_then(|x| x.estimate_ms)),
                sanitizer: pick_respecting_pin(
                    "sanitizer",
                    &g.sanitizer,
                    o(|x| x.sanitizer.clone()),
                    &pins,
                    &mut pinned_skipped,
                ),
                version: pick(&g.version, o(|x| x.version.clone())),
                waits_on: pick(&g.waits_on, o(|x| x.waits_on.clone())),
                graded_by: by.to_string(),
                reason: g.reason.clone(),
                graded_at: now_ms(),
            };
            // If every attempted change was blocked by a pin, do not append a redundant history row.
            if !pinned_skipped.is_empty()
                && let Some(prev) = old
                && same_grade_values(&row, &prev)
            {
                return Ok(GradeResult {
                    grade: prev,
                    pinned_skipped,
                });
            }
            tx.execute(
                "INSERT INTO task_grades (task_id, project, class, grade_set, effort, estimate_ms, sanitizer,
                     waits_on, graded_by, reason, graded_at, version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    row.task_id,
                    row.project,
                    row.class,
                    row.grade_set,
                    row.effort,
                    row.estimate_ms,
                    row.sanitizer,
                    row.waits_on,
                    row.graded_by,
                    row.reason,
                    row.graded_at,
                    row.version
                ],
            )?;
            if let Some(ms) = row.estimate_ms {
                tx.execute(
                    "UPDATE tasks SET time_estimate_ms = ?1 WHERE id = ?2",
                    params![ms, task_id],
                )?;
            }
            tx.commit()?;
            Ok(GradeResult {
                grade: row,
                pinned_skipped,
            })
        })
    }

    /// Dashboard edit ( F1 ): applies any given grade fields as `by` ( recording a history row and pinning each
    /// edited field among class/set/effort/sanitizer ) and releases any pins named in `unpin`. Returns the updated
    /// finding row.
    pub fn grade_task_from_dashboard(
        &self,
        task_id: &str,
        by: &str,
        input: &GradeInput,
        unpin: &[String],
    ) -> Result<Finding> {
        let g = normalise(input)?;
        let unpin_fields: Vec<&'static str> = unpin
            .iter()
            .map(|f| normalise_pin_field(f))
            .collect::<Result<Vec<_>>>()?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                    params![task_id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !exists {
                return Err(anyhow!("Task '{}' not found", task_id));
            }
            let old = current_grade_in_tx(&tx, task_id)?;
            let now = now_ms();

            for field in &unpin_fields {
                tx.execute(
                    "DELETE FROM task_grade_pins WHERE task_id = ?1 AND field = ?2",
                    params![task_id, field],
                )?;
            }

            let has_grade_edit = g.project.is_some()
                || g.class.is_some()
                || g.set.is_some()
                || g.effort.is_some()
                || g.estimate_ms.is_some()
                || g.sanitizer.is_some()
                || g.version.is_some()
                || g.waits_on.is_some();

            if has_grade_edit {
                let o = |f: fn(&Grade) -> Option<String>| old.as_ref().and_then(f);
                let row = Grade {
                    task_id: task_id.to_string(),
                    project: pick(&g.project, o(|x| x.project.clone())),
                    class: pick(&g.class, o(|x| x.class.clone())),
                    grade_set: pick(&g.set, o(|x| x.grade_set.clone())),
                    effort: pick(&g.effort, o(|x| x.effort.clone())),
                    estimate_ms: g.estimate_ms.or(old.as_ref().and_then(|x| x.estimate_ms)),
                    sanitizer: pick(&g.sanitizer, o(|x| x.sanitizer.clone())),
                    version: pick(&g.version, o(|x| x.version.clone())),
                    waits_on: pick(&g.waits_on, o(|x| x.waits_on.clone())),
                    graded_by: by.to_string(),
                    reason: g.reason.clone(),
                    graded_at: now,
                };
                tx.execute(
                    "INSERT INTO task_grades (task_id, project, class, grade_set, effort, estimate_ms, sanitizer,
                         waits_on, graded_by, reason, graded_at, version)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        row.task_id,
                        row.project,
                        row.class,
                        row.grade_set,
                        row.effort,
                        row.estimate_ms,
                        row.sanitizer,
                        row.waits_on,
                        row.graded_by,
                        row.reason,
                        row.graded_at,
                        row.version
                    ],
                )?;
                if let Some(ms) = row.estimate_ms {
                    tx.execute(
                        "UPDATE tasks SET time_estimate_ms = ?1 WHERE id = ?2",
                        params![ms, task_id],
                    )?;
                }
                for (field, supplied) in [
                    ("class", g.class.is_some()),
                    ("set", g.set.is_some()),
                    ("effort", g.effort.is_some()),
                    ("sanitizer", g.sanitizer.is_some()),
                ] {
                    if supplied {
                        tx.execute(
                            "INSERT INTO task_grade_pins (task_id, field, pinned_by, pinned_at)
                             VALUES (?1, ?2, ?3, ?4)
                             ON CONFLICT(task_id, field) DO UPDATE SET
                                 pinned_by = excluded.pinned_by,
                                 pinned_at = excluded.pinned_at",
                            params![task_id, field, by, now],
                        )?;
                    }
                }
            } else if old.is_none() {
                return Err(anyhow!("Task '{}' is not a finding", task_id));
            }

            let finding = finding_in_tx(&tx, task_id)?
                .ok_or_else(|| anyhow!("Task '{}' is not a finding", task_id))?;
            tx.commit()?;
            Ok(finding)
        })
    }

    /// The pinned grade fields for a task, in canonical order.
    pub fn grade_pins(&self, task_id: &str) -> Result<Vec<String>> {
        self.with_conn(|conn| Ok(ordered_pin_names(&pins_in_tx(conn, task_id)?)))
    }

    /// One finding with its current grade, task state, and pinned fields.
    pub fn get_finding(&self, task_id: &str) -> Result<Option<Finding>> {
        self.with_conn(|conn| finding_in_tx(conn, task_id))
    }

    /// A seat's model and effort as it gave them on connect, or `None` for an unknown seat.
    pub fn seat_profile(&self, seat: &str) -> Result<Option<(Option<String>, Option<String>)>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT model_kind, effort FROM workers WHERE id = ?1",
                    params![seat],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
        })
    }

    /// A task's current grade.
    pub fn current_grade(&self, task_id: &str) -> Result<Option<Grade>> {
        self.with_conn(|conn| current_grade_in_tx(conn, task_id))
    }

    /// A task's grades, oldest first.
    pub fn grade_history(&self, task_id: &str) -> Result<Vec<Grade>> {
        self.with_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT * FROM task_grades WHERE task_id = ?1 ORDER BY id")?;
            let rows = stmt
                .query_map(params![task_id], row_to_grade)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Whether the task ( or with `cascade` its contained tasks ) is a finding: returns one graded task's ID.
    pub fn any_graded(&self, task_id: &str, cascade: bool) -> Result<Option<String>> {
        self.with_conn(|conn| any_graded_in_tx(conn, task_id, cascade))
    }

    /// Every finding with its current grade and its task's state, for the chart.
    pub fn list_findings(&self) -> Result<Vec<Finding>> {
        self.with_conn(|conn| {
            let mut pin_stmt = conn.prepare("SELECT task_id, field FROM task_grade_pins")?;
            let mut pins_by_task: HashMap<String, HashMap<String, String>> = HashMap::new();
            for row in pin_stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })? {
                let (tid, field) = row?;
                pins_by_task
                    .entry(tid)
                    .or_default()
                    .insert(field, String::new());
            }

            let mut stmt = conn.prepare(
                "SELECT g.*, t.title, t.status, t.worker_id AS seat, t.created_at AS task_created_at,
                        t.completed_at, t.updated_at AS task_updated_at
                 FROM task_grades g JOIN tasks t ON t.id = g.task_id
                 WHERE g.id = (SELECT MAX(id) FROM task_grades WHERE task_id = g.task_id)
                   AND t.deleted_at IS NULL
                 ORDER BY t.created_at, t.id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    let grade = row_to_grade(r)?;
                    let pinned = pins_by_task
                        .get(&grade.task_id)
                        .map(ordered_pin_names)
                        .unwrap_or_default();
                    Ok(Finding {
                        grade,
                        title: r.get("title")?,
                        status: r.get("status")?,
                        seat: r.get("seat")?,
                        created_at: r.get("task_created_at")?,
                        completed_at: r.get("completed_at")?,
                        updated_at: r.get("task_updated_at")?,
                        pinned,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }
}

/// A finding: its current grade with its task's title, state, and pinned fields.
#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    #[serde(flatten)]
    pub grade: Grade,
    pub title: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
    pub updated_at: i64,
    pub pinned: Vec<String>,
}

/// What is wrong with dealing a graded task to a seat ( G2 ): a seat of another set, or below the grade's effort.
/// Warnings only; the deal goes through. A seat whose model names no set is not judged on set.
pub fn deal_warnings(
    grade: &Grade,
    seat: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let (Some(want), Some(have)) = (grade.grade_set.as_deref(), model.and_then(set_of))
        && want != have
    {
        out.push(format!(
            "{} is graded {} but {} runs {} ( {} )",
            grade.task_id,
            set_label(want),
            seat,
            set_label(have),
            model.unwrap_or("")
        ));
    }
    if let Some(want) = grade.effort.as_deref() {
        match effort {
            Some(have) if effort_rank(have) < effort_rank(want) => out.push(format!(
                "{} is graded {} effort but {} runs at {}",
                grade.task_id, want, seat, have
            )),
            None => out.push(format!(
                "{} is graded {} effort but {} gave no effort when it connected",
                grade.task_id, want, seat
            )),
            _ => {}
        }
    }
    out
}

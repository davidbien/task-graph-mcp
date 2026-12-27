//! What each task took of its pool's week, and how long ( David, 2026-12-26 ). Once a minute the server notes who works
//! on what, at which model and effort, and which other sessions are at work on the same pool; when the task leaves
//! `working`, what the poller read of the pool before and after gives the cost. It is the task's own only where its
//! seat was alone on the pool, on every machine: the poller sees each session's last activity.
//!
//! Readings of one model and effort which overlap are measured together: from the first one's start to the last one's
//! end, shared out among them. Only readings by the premium models are averaged ( `family` ).

use super::Database;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use std::collections::BTreeSet;

/// Another session's activity this soon after the start may still be the end of what it did before.
const START_GRACE_MS: i64 = 60_000;
/// How long to wait for the poller's first reading after the end, and how old the one before the start may be.
const READING_WITHIN_MS: i64 = 15 * 60_000;
/// A rise this big is a refill: less is two machines' readings that disagree.
const REFILL_PCT: f64 = 3.0;

/// Readings no further apart than this are one stretch: what little lies between them is nobody's.
const STRETCH_GAP_MS: i64 = 3 * 60_000;
/// Fable's own weekly limit inside Claude's: only Fable sessions draw on it.
const FABLE_POOL: &str = "claude_fable";

/// A session as the poller last saw it.
#[derive(Debug, Clone)]
pub struct SeenSession {
    pub name: String,
    pub pool: &'static str,
    pub last_at: i64,
}

/// ( time in ms, percent left ) of a pool's week, oldest first.
pub type PoolReadings = Vec<(i64, f64)>;

#[derive(Debug, Clone, Serialize)]
pub struct TaskRun {
    pub task_id: String,
    pub title: String,
    pub worker_id: String,
    pub pool: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub begin_pct: Option<f64>,
    pub end_pct: Option<f64>,
    pub shared_with: Vec<String>,
    pub settled: bool,
    pub left_out: Option<String>,
}

/// The sessions in the poller's last.json.
pub fn seen_sessions(last: &serde_json::Value) -> Vec<SeenSession> {
    let of = |s: &serde_json::Value| {
        let pool = match s["tool"].as_str()? {
            "claude" if s["model"].as_str().is_some_and(|m| m.contains("fable")) => FABLE_POOL,
            "claude" => "claude",
            "codex" => "codex",
            "agy" if s["model"].as_str().is_some_and(|m| m.contains("gemini")) => {
                "antigravity_gemini"
            }
            "agy" => "antigravity_claude_gpt",
            _ => return None,
        };
        Some(SeenSession {
            name: s["name"].as_str()?.to_string(),
            pool,
            last_at: s["last_s"].as_f64()? as i64 * 1000,
        })
    };
    (last["sessions"].as_array().into_iter().flatten())
        .filter_map(of)
        .collect()
}

/// A pool's weekly readings in the poller's history.jsonl.
pub fn pool_readings(history: &str, pool: &str) -> PoolReadings {
    let (pool, window) = match pool {
        FABLE_POOL => ("claude", "weekly_fable"),
        p => (p, "weekly"),
    };
    let mut out: PoolReadings = history
        .lines()
        .filter(|l| l.contains(pool))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|r| r["pool"] == pool && r["window"] == window)
        .filter_map(|r| {
            Some((
                r["observed_at"].as_i64()? * 1000,
                r["remaining_pct"].as_f64()?,
            ))
        })
        .collect();
    out.sort_by_key(|r| r.0);
    out
}

/// What was left before the start and after the end, and whether the pool was refilled between. None: not read yet.
fn cost(r: &PoolReadings, start: i64, end: i64) -> (Option<f64>, Option<f64>, bool) {
    let first = r
        .iter()
        .rposition(|x| x.0 <= start && start - x.0 <= READING_WITHIN_MS);
    let last = r
        .iter()
        .position(|x| x.0 >= end && x.0 - end <= READING_WITHIN_MS);
    let refilled = match (first, last) {
        (Some(a), Some(b)) => r[a..=b].windows(2).any(|w| w[1].1 - w[0].1 >= REFILL_PCT),
        _ => false,
    };
    (first.map(|i| r[i].1), last.map(|i| r[i].1), refilled)
}

const NOT_FINISHED: &str = "not finished";
const WORKED_BEFORE: &str = "worked on before";
const REFILLED: &str = "quota reset meanwhile";

/// Readings of one model family and effort, one after another or side by side.
#[derive(Debug, Clone, Serialize)]
pub struct Stretch {
    pub family: &'static str,
    pub effort: String,
    pub readings: Vec<TaskRun>,
    pub started_at: i64,
    /// None: one of them still runs, or waits for the poller.
    pub ended_at: Option<i64>,
    pub begin_pct: Option<f64>,
    pub end_pct: Option<f64>,
    /// Why it is in no average; None: it is, once it has ended.
    pub left_out: Option<String>,
}

/// What a reading takes on average.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadingAverage {
    pub family: &'static str,
    pub effort: String,
    pub readings: usize,
    pub time_ms: i64,
    /// Percent of the pool's week.
    pub pct: f64,
}

/// The model family and effort a reading is measured under; None: no reading, or not by a premium model at its level.
/// The versions of one family are taken together ( David, 2026-12-26 ).
fn family(r: &TaskRun) -> Option<(&'static str, &str)> {
    let title = r.title.to_lowercase();
    let mut words = title.split(|c: char| !c.is_alphanumeric());
    if !words.any(|w| matches!(w, "read" | "reading" | "reader" | "review" | "reviewed")) {
        return None;
    }
    let (model, effort) = (r.model.as_deref()?, r.effort.as_deref()?);
    match effort {
        "high" if model.contains("astra") => Some(("Astra", effort)),
        "high" if model.contains("carbon") => Some(("Carbon", effort)),
        "high" | "xhigh" if model.contains("fable") => Some(("Fable", effort)),
        _ => None,
    }
}

/// The readings among `runs`, in stretches, newest first.
pub fn stretches(runs: &[TaskRun]) -> Vec<Stretch> {
    let mut of: std::collections::BTreeMap<(&'static str, String), Vec<&TaskRun>> =
        Default::default();
    for r in runs {
        if let Some((f, e)) = family(r) {
            of.entry((f, e.to_string())).or_default().push(r);
        }
    }
    let mut out = Vec::new();
    for ((family, effort), mut runs) in of {
        runs.sort_by_key(|r| r.started_at);
        let mut groups: Vec<Vec<TaskRun>> = Vec::new();
        let mut until = i64::MIN;
        for r in runs {
            if groups.is_empty() || r.started_at > until {
                groups.push(Vec::new());
                until = i64::MIN;
            }
            if let Some(g) = groups.last_mut() {
                g.push(r.clone());
            }
            until = until.max(r.ended_at.map_or(i64::MAX, |e| e + STRETCH_GAP_MS));
        }
        out.extend(
            groups
                .into_iter()
                .map(|g| stretch(family, effort.clone(), g)),
        );
    }
    out.sort_by_key(|s| -s.started_at);
    out
}

fn stretch(family: &'static str, effort: String, readings: Vec<TaskRun>) -> Stretch {
    let done = readings.iter().all(|r| r.settled);
    let last = readings.iter().max_by_key(|r| r.ended_at);
    let (begin_pct, end_pct) = (readings[0].begin_pct, last.and_then(|r| r.end_pct));
    let seats: BTreeSet<&str> = readings.iter().map(|r| r.worker_id.as_str()).collect();
    let others: BTreeSet<&str> = (readings.iter().flat_map(|r| &r.shared_with))
        .map(String::as_str)
        .filter(|s| !seats.contains(s))
        .collect();
    let spoilt = (readings.iter()).find_map(|r| {
        Some((r, r.left_out.as_deref()?))
            .filter(|x| [NOT_FINISHED, WORKED_BEFORE, REFILLED].contains(&x.1))
    });
    let left_out = if let Some((r, why)) = spoilt {
        Some(format!("{}: {why}", r.task_id))
    } else if !others.is_empty() {
        let names: Vec<&str> = others.into_iter().collect();
        Some(format!("others on the pool: {}", names.join(", ")))
    } else if done && (begin_pct.is_none() || end_pct.is_none()) {
        Some("no quota reading".into())
    } else {
        None
    };
    Stretch {
        family,
        effort,
        started_at: readings[0].started_at,
        ended_at: last.and_then(|r| r.ended_at).filter(|_| done),
        begin_pct,
        end_pct: end_pct.filter(|_| done),
        left_out,
        readings,
    }
}

/// Each family's average over the stretches that count: all they took, by all the readings in them.
pub fn reading_averages(stretches: &[Stretch]) -> Vec<ReadingAverage> {
    let mut sums: std::collections::BTreeMap<(&'static str, &str), (usize, i64, f64)> =
        Default::default();
    for s in stretches {
        let (Some(_), None, Some(a), Some(b)) = (s.ended_at, &s.left_out, s.begin_pct, s.end_pct)
        else {
            continue;
        };
        let sum = sums.entry((s.family, &s.effort)).or_default();
        sum.0 += s.readings.len();
        sum.1 += (s.readings.iter())
            .filter_map(|r| Some(r.ended_at? - r.started_at))
            .sum::<i64>();
        sum.2 += a - b;
    }
    (sums.into_iter())
        .map(|((family, effort), (n, ms, pct))| ReadingAverage {
            family,
            effort: effort.into(),
            readings: n,
            time_ms: ms / n as i64,
            pct: pct / n as f64,
        })
        .collect()
}

impl Database {
    /// One look: the tasks being worked on, who else is on their pools, and what the ended ones took. `history` is
    /// asked for only when one has ended.
    pub fn note_task_runs(
        &self,
        sessions: &[SeenSession],
        history: impl FnOnce() -> String,
        now: i64,
    ) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            // Until it ends, a run follows its seat's row: a seat's effort may be put right after its start.
            tx.execute(
                "INSERT INTO task_runs (id, task_id, title, worker_id, pool, model, effort, started_at)
                 SELECT s.id, s.task_id, t.title, s.worker_id,
                     CASE WHEN w.pool = 'claude' AND w.model_kind LIKE '%fable%' THEN 'claude_fable' ELSE w.pool END, w.model_kind, w.effort, s.timestamp
                 FROM task_sequence s JOIN tasks t ON t.id = s.task_id JOIN workers w ON w.id = s.worker_id
                 WHERE s.status = 'working' AND s.end_timestamp IS NULL AND t.status = 'working'
                 ON CONFLICT(id) DO UPDATE SET pool = COALESCE(excluded.pool, pool),
                     model = COALESCE(excluded.model, model), effort = COALESCE(excluded.effort, effort)",
                [],
            )?;
            tx.execute(
                "UPDATE task_runs SET ended_at = (SELECT end_timestamp FROM task_sequence s WHERE s.id = task_runs.id)
                 WHERE ended_at IS NULL",
                [],
            )?;
            type Open = (i64, String, String, Option<String>, i64, Option<i64>, String);
            let open: Vec<Open> = {
                let mut stmt = tx.prepare(
                    "SELECT id, task_id, worker_id, pool, started_at, ended_at, shared_with FROM task_runs WHERE settled = 0",
                )?;
                stmt.query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                })?
                .collect::<Result<_, _>>()?
            };
            let mut history = Some(history);
            let mut text = None;
            for (id, task, seat, pool, start, end, shared) in open {
                let mut others: BTreeSet<String> = serde_json::from_str(&shared).unwrap_or_default();
                others.extend(
                    sessions
                        .iter()
                        .filter(|s| Some(s.pool) == pool.as_deref() && s.name != seat)
                        .filter(|s| s.last_at > start + START_GRACE_MS && end.is_none_or(|e| s.last_at < e))
                        .map(|s| s.name.clone()),
                );
                tx.execute(
                    "UPDATE task_runs SET shared_with = ?2 WHERE id = ?1",
                    params![id, serde_json::to_string(&others)?],
                )?;
                let Some(end) = end else { continue };
                if text.is_none() {
                    text = history.take().map(|f| f());
                }
                let readings = pool_readings(text.as_deref().unwrap_or(""), pool.as_deref().unwrap_or("-"));
                let (begin_pct, end_pct, refilled) = cost(&readings, start, end);
                if end_pct.is_none() && pool.is_some() && now - end <= READING_WITHIN_MS {
                    continue; // the poller has not looked since
                }
                let next: Option<String> = tx
                    .query_row(
                        "SELECT status FROM task_sequence WHERE task_id = ?1 AND id > ?2 AND status IS NOT NULL
                         ORDER BY id LIMIT 1",
                        params![task, id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let before: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM task_sequence WHERE task_id = ?1 AND id < ?2 AND status = 'working'
                         AND end_timestamp - timestamp > ?3)",
                    params![task, id, START_GRACE_MS],
                    |r| r.get(0),
                )?;
                let two_at_once: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM task_runs WHERE worker_id = ?1 AND id != ?2 AND started_at < ?4
                         AND COALESCE(ended_at, ?4) > ?3)",
                    params![seat, id, start, end],
                    |r| r.get(0),
                )?;
                let left_out = if !matches!(next.as_deref(), Some("testing" | "completed")) {
                    Some(NOT_FINISHED)
                } else if before {
                    Some(WORKED_BEFORE)
                } else if refilled {
                    Some(REFILLED)
                } else if !others.is_empty() {
                    Some("shared")
                } else if two_at_once {
                    Some("two tasks at once")
                } else if begin_pct.is_none() || end_pct.is_none() {
                    Some("no quota reading")
                } else {
                    None
                };
                tx.execute(
                    "UPDATE task_runs SET begin_pct = ?2, end_pct = ?3, left_out = ?4, settled = 1 WHERE id = ?1",
                    params![id, begin_pct, end_pct, left_out],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// The runs, newest first.
    pub fn task_runs(&self, limit: u32) -> Result<Vec<TaskRun>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT task_id, title, worker_id, pool, model, effort, started_at, ended_at, begin_pct, end_pct,
                        shared_with, settled, left_out
                 FROM task_runs ORDER BY started_at DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(TaskRun {
                    task_id: r.get(0)?,
                    title: r.get(1)?,
                    worker_id: r.get(2)?,
                    pool: r.get(3)?,
                    model: r.get(4)?,
                    effort: r.get(5)?,
                    started_at: r.get(6)?,
                    ended_at: r.get(7)?,
                    begin_pct: r.get(8)?,
                    end_pct: r.get(9)?,
                    shared_with: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
                    settled: r.get(11)?,
                    left_out: r.get(12)?,
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: i64 = 60_000;
    const T0: i64 = 1_798_000_000_000;

    fn setup() -> Database {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|c| {
            c.execute_batch(
                "INSERT INTO workers (id, tags, registered_at, last_heartbeat, pool, model_kind, effort) VALUES
                     ('astra1-x', '[]', 0, 0, 'codex', 'gpt-6.3-astra', 'low'),
                     ('astra2-x', '[]', 0, 0, 'codex', 'gpt-6.2-astra', 'high');
                 INSERT INTO tasks (id, title, status, created_at, updated_at) VALUES
                     ('A', 'A reading', 'working', 0, 0), ('B', 'Another', 'working', 0, 0);",
            )?;
            Ok(())
        })
        .unwrap();
        db
    }

    fn step(db: &Database, id: i64, task: &str, seat: &str, status: &str, at: i64) {
        db.with_conn(|c| {
            c.execute(
                "UPDATE task_sequence SET end_timestamp = ?2 WHERE task_id = ?1 AND end_timestamp IS NULL",
                params![task, at],
            )?;
            c.execute(
                "INSERT INTO task_sequence (id, task_id, worker_id, status, timestamp) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, task, seat, status, at],
            )?;
            c.execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![task, status])?;
            Ok(())
        })
        .unwrap();
    }

    fn history(points: &[(i64, f64)]) -> String {
        (points.iter())
            .map(|(at, pct)| {
                serde_json::json!({"pool": "codex", "window": "weekly", "observed_at": at / 1000, "remaining_pct": pct})
                    .to_string()
                    + "\n"
            })
            .collect()
    }

    fn seen(name: &str, last_at: i64) -> SeenSession {
        SeenSession {
            name: name.into(),
            pool: "codex",
            last_at,
        }
    }

    #[test]
    fn a_seat_alone_on_its_pool_is_measured() {
        let db = setup();
        let h = history(&[
            (T0 - M, 100.0),
            (T0 + 10 * M, 98.0),
            (T0 + 26 * M, 97.0),
            (T0 + 28 * M, 96.0),
        ]);
        step(&db, 1, "A", "astra1-x", "working", T0);
        // The other one's last words came as this one began; another pool's session does not matter.
        let mut sessions = vec![seen("astra1-x", T0 + M), seen("astra2-x", T0 + M / 2)];
        sessions.push(SeenSession {
            name: "c".into(),
            pool: "claude",
            last_at: T0 + 2 * M,
        });
        db.note_task_runs(&sessions, || panic!("nothing has ended"), T0 + 2 * M)
            .unwrap();
        // The effort is put right, then the seat goes and its row with it.
        db.set_worker_profile("astra1-x", None, Some("high"))
            .unwrap();
        db.note_task_runs(&sessions, String::new, T0 + 3 * M)
            .unwrap();
        step(&db, 2, "A", "astra1-x", "testing", T0 + 27 * M);
        db.with_conn(|c| Ok(c.execute("DELETE FROM workers WHERE id = 'astra1-x'", [])?))
            .unwrap();
        // At work again only after the end; and the poller has not looked since the end.
        sessions[1].last_at = T0 + 27 * M + 1;
        db.note_task_runs(&sessions, || history(&[(T0 - M, 100.0)]), T0 + 27 * M + 5)
            .unwrap();
        assert!(!db.task_runs(9).unwrap()[0].settled);
        db.note_task_runs(&sessions, || h, T0 + 29 * M).unwrap();
        let r = &db.task_runs(9).unwrap()[0];
        assert_eq!((r.begin_pct, r.end_pct), (Some(100.0), Some(96.0)));
        assert_eq!(
            (r.model.as_deref(), r.effort.as_deref()),
            (Some("gpt-6.3-astra"), Some("high"))
        );
        assert_eq!(
            (r.left_out.as_deref(), r.ended_at),
            (None, Some(T0 + 27 * M))
        );
    }

    #[test]
    fn what_cannot_be_told_apart_is_in_no_average() {
        let h = [(T0 - M, 50.0), (T0 + 10 * M, 48.0), (T0 + 31 * M, 45.0)];
        let run = |sessions: &[SeenSession], points: &[(i64, f64)], end: &str, before: bool| {
            let db = setup();
            if before {
                step(&db, 1, "A", "astra2-x", "working", T0 - 60 * M);
                step(&db, 2, "A", "astra2-x", "pending", T0 - 30 * M);
            }
            step(&db, 3, "A", "astra1-x", "working", T0);
            db.note_task_runs(sessions, String::new, T0 + M).unwrap();
            step(&db, 4, "A", "astra1-x", end, T0 + 30 * M);
            db.note_task_runs(&[], || history(points), T0 + 50 * M)
                .unwrap();
            db.task_runs(9).unwrap()[0].left_out.clone()
        };
        assert_eq!(run(&[], &h, "testing", false), None);
        let other = [seen("astra2-x", T0 + 2 * M)];
        assert_eq!(run(&other, &h, "testing", false).as_deref(), Some("shared"));
        assert_eq!(
            run(&[], &h, "pending", false).as_deref(),
            Some(NOT_FINISHED)
        );
        assert_eq!(
            run(&[], &h, "testing", true).as_deref(),
            Some("worked on before")
        );
        assert_eq!(
            run(&[], &h[..2], "testing", false).as_deref(),
            Some("no quota reading")
        );
        let refill = [h[0], (T0 + 10 * M, 100.0), (T0 + 31 * M, 97.0)];
        assert_eq!(
            run(&[], &refill, "testing", false).as_deref(),
            Some("quota reset meanwhile")
        );
    }

    #[test]
    fn readings_side_by_side_are_measured_together() {
        let run = |task: &str,
                   seat: &str,
                   model: &str,
                   at: (i64, i64),
                   pct: (f64, f64),
                   with: &[&str]| TaskRun {
            task_id: task.into(),
            title: format!("{task} read whole"),
            worker_id: seat.into(),
            pool: None,
            model: Some(model.into()),
            effort: Some("high".into()),
            started_at: at.0 * M,
            ended_at: Some(at.1 * M),
            begin_pct: Some(pct.0),
            end_pct: Some(pct.1),
            shared_with: with.iter().map(|s| s.to_string()).collect(),
            settled: true,
            left_out: (!with.is_empty()).then(|| "shared".into()),
        };
        // Two versions of Astra side by side, a third right after; then one alone.
        let mut runs = vec![
            run("A", "a", "gpt-6.2-astra", (0, 30), (95.0, 90.0), &["b"]),
            run("B", "b", "gpt-6.3-astra", (20, 50), (92.0, 86.0), &["a"]),
            run("C", "c", "gpt-6.2-astra", (52, 62), (86.0, 83.0), &["b"]),
            run("D", "d", "gpt-6.2-astra", (100, 130), (83.0, 79.0), &[]),
        ];
        let s = stretches(&runs);
        assert_eq!(
            s.iter().map(|s| s.readings.len()).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(
            (s[1].begin_pct, s[1].end_pct, s[1].ended_at),
            (Some(95.0), Some(83.0), Some(62 * M))
        );
        let astra = |readings, time: i64, pct| {
            vec![ReadingAverage {
                family: "Astra",
                effort: "high".into(),
                readings,
                time_ms: time * M,
                pct,
            }]
        };
        assert_eq!(reading_averages(&s), astra(4, 25, 4.0));
        // One still runs: its stretch waits.
        (runs[1].settled, runs[1].ended_at) = (false, None);
        let s = stretches(&runs);
        assert_eq!((s.len(), s[0].readings.len(), s[0].ended_at), (1, 4, None));
        assert!(reading_averages(&s).is_empty());
        // Another model on the pool, or one not finished, spoils its stretch and no other.
        runs[1] = run(
            "B",
            "b",
            "gpt-6.3-astra",
            (20, 50),
            (92.0, 86.0),
            &["a", "sol1"],
        );
        let s = stretches(&runs);
        assert_eq!(s[1].left_out.as_deref(), Some("others on the pool: sol1"));
        assert_eq!(reading_averages(&s), astra(1, 30, 4.0));
        runs[1].left_out = Some(NOT_FINISHED.into());
        assert_eq!(
            stretches(&runs)[1].left_out.as_deref(),
            Some("B: not finished")
        );
        // Readings by the premium models at their levels, and nothing else.
        runs[0].title = "Build it, already".into();
        runs[1].effort = Some("xhigh".into());
        runs[2].model = Some("claude-opus-5-6".into());
        assert_eq!(stretches(&runs).len(), 1);
        runs[2].model = Some("claude-fable-5-2".into());
        assert_eq!(stretches(&runs).len(), 2);
    }

    #[test]
    fn fable_is_measured_by_its_own_limit() {
        let line = |window: &str, pct: f64| {
            serde_json::json!({"pool": "claude", "window": window, "observed_at": 1, "remaining_pct": pct}).to_string()
        };
        let h = [line("weekly", 40.0), line("weekly_fable", 68.0)].join("\n");
        assert_eq!(pool_readings(&h, "claude_fable"), [(1000, 68.0)]);
        assert_eq!(pool_readings(&h, "claude"), [(1000, 40.0)]);
    }

    #[test]
    fn the_pollers_sessions_are_read() {
        let s = seen_sessions(&serde_json::json!({"sessions": [
            {"tool": "codex", "name": "a", "model": "gpt", "last_s": 5},
            {"tool": "agy", "name": "b", "model": "gemini-4-carbon", "last_s": 6.5},
            {"tool": "agy", "name": "c", "model": "claude", "last_s": 7},
            {"tool": "claude", "name": "f", "model": "claude-fable-5-2", "last_s": 8},
            {"tool": "claude", "name": null, "last_s": 7}]}));
        let got: Vec<_> = s
            .iter()
            .map(|s| (s.name.as_str(), s.pool, s.last_at))
            .collect();
        assert_eq!(
            got,
            [
                ("a", "codex", 5000),
                ("b", "antigravity_gemini", 6000),
                ("c", "antigravity_claude_gpt", 7000),
                ("f", "claude_fable", 8000)
            ]
        );
    }
}

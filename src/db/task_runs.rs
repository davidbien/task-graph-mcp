//! What each task took of its pool's week, and how long ( David, 2026-12-26 ). Once a minute the server notes who works
//! on what, at which model and effort, and which other sessions are at work on the same pool; when the task leaves
//! `working`, what the poller read of the pool before and after gives the cost. It is the task's own only where its
//! seat was alone on the pool, on every machine: the poller sees each session's last activity.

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
    let mut out: PoolReadings = history
        .lines()
        .filter(|l| l.contains(pool))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|r| r["pool"] == pool && r["window"] == "weekly")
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
                 SELECT s.id, s.task_id, t.title, s.worker_id, w.pool, w.model_kind, w.effort, s.timestamp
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
                    Some("not finished")
                } else if before {
                    Some("worked on before")
                } else if !others.is_empty() {
                    Some("shared")
                } else if two_at_once {
                    Some("two tasks at once")
                } else if refilled {
                    Some("quota reset meanwhile")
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
            Some("not finished")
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
    fn the_pollers_sessions_are_read() {
        let s = seen_sessions(&serde_json::json!({"sessions": [
            {"tool": "codex", "name": "a", "model": "gpt", "last_s": 5},
            {"tool": "agy", "name": "b", "model": "gemini-4-carbon", "last_s": 6.5},
            {"tool": "agy", "name": "c", "model": "claude", "last_s": 7},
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
                ("c", "antigravity_claude_gpt", 7000)
            ]
        );
    }
}

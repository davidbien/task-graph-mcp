//! What each task took of its pool's week, and how long ( David, 2026-12-26 ). Once a minute the server notes who works
//! on what, at which model and effort, and which other sessions are at work on the same pool; when the task leaves
//! `working`, what the poller read of the pool before and after gives the cost. It is the task's own only where its
//! seat was alone on the pool, on every machine: the poller sees each session's last activity.
//!
//! Readings of one model and effort which overlap are measured together: from the first one's start to the last one's
//! end, shared out among them. Only readings by the premium models are averaged ( `family` ).
//!
//! A Claude task is measured by what its seat spent, whoever else is on the pool: the poller sends every session's
//! tokens, weighed by price, and `rates` finds what a million of them takes of the week.

use super::Database;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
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
    /// What the seat spent, in millions of tokens weighed by price, and by it the percent of the pool's week and of
    /// Fable's own weekly limit. None: not a Claude task, or not known.
    pub mtok: Option<f64>,
    pub week_pct: Option<f64>,
    /// Never shown: a cost is always the share of Claude's week ( David, 2026-12-28 ).
    #[serde(skip)]
    pub fable_pct: Option<f64>,
    /// What its coordinator tagged it: `whole` ( `reading:whole` ) or `part` ( `reading:part` ).
    pub reading: Option<String>,
}

/// What one Claude session spent, as the poller sends it.
#[derive(Debug, Clone, Deserialize)]
pub struct TokenUse {
    pub session: String,
    pub name: String,
    /// ( start of the five minutes in s, 1 for Fable else 0, millions of tokens weighed by price ).
    #[serde(rename = "use")]
    pub spent: Vec<(i64, u8, f64)>,
}

const BUCKET_MS: i64 = 5 * 60_000;
const KEEP_USE_MS: i64 = 30 * 24 * 3_600_000;
/// The rates are found over this long, in spans of this long: a reading is a whole percent, so short spans tell little.
const RATE_OVER_MS: i64 = 7 * 24 * 3_600_000;
const RATE_SPAN_MS: i64 = 4 * 3_600_000;
const RATE_MIN_SPANS: usize = 6;
/// The poller's word of the last minutes of a run comes this much later.
const USE_WITHIN_MS: i64 = 5 * 60_000;

/// What a million weighed tokens takes, in percent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Rates {
    /// Of Claude's week, spent by Fable and by another model.
    pub week_by_fable: Option<f64>,
    pub week_by_other: Option<f64>,
    /// Of Fable's own weekly limit.
    pub fable: Option<f64>,
}

/// The rates which best explain how the week fell, by least squares over spans of four hours. `used` is ( start of the
/// five minutes in ms, by Fable, millions of tokens ) of all sessions together.
pub fn rates(week: &PoolReadings, fable: &PoolReadings, used: &[(i64, bool, f64)]) -> Rates {
    let Some(from) = used.iter().map(|u| u.0).min() else {
        return Rates::default();
    };
    // ( by Fable, by others, percent fallen ) of each span that held no refill.
    let spans = |r: &PoolReadings| -> Vec<(f64, f64, f64)> {
        let last = r.last().map_or(0, |x| x.0);
        let mut out = Vec::new();
        let mut a = from.max(last - RATE_OVER_MS);
        while a + RATE_SPAN_MS <= last {
            let b = a + RATE_SPAN_MS;
            let first = (r.iter()).rposition(|x| x.0 <= a && a - x.0 <= READING_WITHIN_MS);
            let end = (r.iter()).rposition(|x| x.0 <= b && b - x.0 <= READING_WITHIN_MS);
            if let (Some(i), Some(j)) = (first, end)
                && !refilled(&r[i..=j])
            {
                let sum = |by: bool| {
                    (used.iter())
                        .filter(|u| u.1 == by && u.0 >= a && u.0 < b)
                        .map(|u| u.2)
                        .sum::<f64>()
                };
                out.push((sum(true), sum(false), r[i].1 - r[j].1));
            }
            a = b;
        }
        out
    };
    let mut out = Rates::default();
    let positive = |v: f64| (v.is_finite() && v > 0.0).then_some(v);
    let own = spans(fable);
    if own.iter().filter(|s| s.0 > 0.0).count() >= RATE_MIN_SPANS {
        let (xy, xx) = (own.iter()).fold((0.0, 0.0), |t, s| (t.0 + s.0 * s.2, t.1 + s.0 * s.0));
        out.fable = positive(xy / xx);
    }
    let all = spans(week);
    if all.iter().filter(|s| s.0 + s.1 > 0.0).count() >= RATE_MIN_SPANS {
        let sum = |f: fn(&(f64, f64, f64)) -> f64| all.iter().map(f).sum::<f64>();
        let (ff, fo, oo) = (sum(|s| s.0 * s.0), sum(|s| s.0 * s.1), sum(|s| s.1 * s.1));
        let (fy, oy) = (sum(|s| s.0 * s.2), sum(|s| s.1 * s.2));
        let det = ff * oo - fo * fo;
        if ff == 0.0 {
            out.week_by_other = positive(oy / oo);
        } else if oo == 0.0 {
            out.week_by_fable = positive(fy / ff);
        } else if det > 1e-9 * ff * oo {
            out.week_by_fable = positive((fy * oo - oy * fo) / det);
            out.week_by_other = positive((ff * oy - fo * fy) / det);
        }
    }
    out
}

/// Whether the pool was refilled among these readings.
fn refilled(r: &[(i64, f64)]) -> bool {
    r.windows(2).any(|w| w[1].1 - w[0].1 >= REFILL_PCT)
}

/// The sessions in the poller's last.json.
pub fn seen_sessions(last: &serde_json::Value) -> Vec<SeenSession> {
    let of = |s: &serde_json::Value| {
        let pool = match s["tool"].as_str()? {
            // A second account's week is its own; what a task took of it is told by its readings alone.
            "claude" if s["pool"] == "claude_company" => "claude_company",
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
        (Some(a), Some(b)) => refilled(&r[a..=b]),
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
    /// `whole` or `part`.
    pub kind: &'static str,
    pub readings: Vec<TaskRun>,
    pub started_at: i64,
    /// None: one of them still runs, or waits for the poller.
    pub ended_at: Option<i64>,
    pub begin_pct: Option<f64>,
    pub end_pct: Option<f64>,
    /// Why it is in no average; None: it is, once it has ended.
    pub left_out: Option<String>,
    /// How many of `readings` count: not one which was not finished, or was worked on before.
    pub counted: usize,
    /// What each of those took, percent of the pool's week.
    pub each_pct: Option<f64>,
    /// The same model's other work meanwhile, whose part was taken off by its time: `each_pct` is an estimate.
    pub shared_by_time: Vec<String>,
    /// Fable: each reading by its own tokens, alone in its stretch.
    pub by_tokens: bool,
    /// What it took of Fable's own weekly limit.
    #[serde(skip)]
    pub own_pct: Option<f64>,
}

/// What a reading takes on average.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadingAverage {
    pub family: &'static str,
    pub effort: String,
    /// `whole`: a whole part of the product; `part`: a directed reading, of one question or a few files.
    pub kind: &'static str,
    pub readings: usize,
    pub time_ms: i64,
    /// Percent of the pool's week; Fable: of all Claude's.
    pub pct: f64,
    /// What the dearest of them took.
    pub highest_pct: f64,
    /// Fable: the dearest's percent of Fable's own weekly limit.
    #[serde(skip)]
    pub highest_own_pct: Option<f64>,
}

/// The model family, effort and kind a reading is measured under; None: no reading, or not by a premium model at its
/// level. The coordinator's tag says it; without one the title is guessed at. The versions of one family are taken
/// together ( David, 2026-12-26 ).
fn family(r: &TaskRun) -> Option<(&'static str, &str, &'static str)> {
    let title = r.title.to_lowercase();
    let word = |list: &[&str]| {
        title
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| list.contains(&w))
    };
    let kind = match r.reading.as_deref() {
        Some("whole") => "whole",
        Some(_) => "part",
        None if !word(&["read", "reading", "reader", "review", "reviewed"]) => return None,
        None if word(&["whole"]) => "whole",
        None => "part",
    };
    match (model_family(r)?, r.effort.as_deref()?) {
        (f, e @ "high") | (f @ "Fable", e @ "xhigh") => Some((f, e, kind)),
        (f, e) if r.reading.is_some() => Some((f, e, kind)),
        _ => None,
    }
}

fn model_family(r: &TaskRun) -> Option<&'static str> {
    let model = r.model.as_deref()?;
    [("astra", "Astra"), ("carbon", "Carbon"), ("fable", "Fable")]
        .into_iter()
        .find_map(|(m, f)| model.contains(m).then_some(f))
}

fn counts(r: &TaskRun) -> bool {
    !matches!(r.left_out.as_deref(), Some(NOT_FINISHED | WORKED_BEFORE))
}

/// The readings among `runs`, in stretches, newest first.
pub fn stretches(runs: &[TaskRun]) -> Vec<Stretch> {
    let mut of: std::collections::BTreeMap<(&'static str, String, &'static str), Vec<&TaskRun>> =
        Default::default();
    for r in runs {
        if let Some((f, e, kind)) = family(r) {
            of.entry((f, e.to_string(), kind)).or_default().push(r);
        }
    }
    let mut out = Vec::new();
    for ((family, effort, kind), mut readings) in of {
        readings.sort_by_key(|r| r.started_at);
        let mut groups: Vec<Vec<TaskRun>> = Vec::new();
        let mut until = i64::MIN;
        for r in readings {
            if let Some(pct) = r.week_pct.filter(|_| family == "Fable") {
                out.push(by_tokens(family, &effort, kind, r, pct));
                continue;
            }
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
                .map(|g| stretch(family, effort.clone(), kind, g, runs)),
        );
    }
    out.sort_by_key(|s| -s.started_at);
    out
}

fn by_tokens(
    family: &'static str,
    effort: &str,
    kind: &'static str,
    r: &TaskRun,
    pct: f64,
) -> Stretch {
    let counted = counts(r);
    Stretch {
        family,
        effort: effort.into(),
        kind,
        started_at: r.started_at,
        ended_at: r.ended_at,
        // What the poller read is of Fable's own limit.
        begin_pct: None,
        end_pct: None,
        left_out: r.left_out.clone().filter(|_| !counted),
        counted: usize::from(counted),
        each_pct: Some(pct),
        shared_by_time: Vec::new(),
        by_tokens: true,
        own_pct: r.fable_pct,
        readings: vec![r.clone()],
    }
}

fn stretch(
    family: &'static str,
    effort: String,
    kind: &'static str,
    readings: Vec<TaskRun>,
    all: &[TaskRun],
) -> Stretch {
    let done = readings.iter().all(|r| r.settled);
    let last = readings.iter().max_by_key(|r| r.ended_at);
    let start = readings[0].started_at;
    let end = last.and_then(|r| r.ended_at).filter(|_| done);
    let (begin_pct, end_pct) = (readings[0].begin_pct, last.and_then(|r| r.end_pct));
    // How long a run was at work within the stretch.
    let within = |r: &TaskRun| {
        let to = end.unwrap_or(i64::MAX);
        (r.ended_at.unwrap_or(to).min(to) - r.started_at.max(start)).max(0)
    };
    // The same model's other tasks: at much the same rate, so their part goes by their time. Another model's does not.
    let beside: Vec<&TaskRun> = (all.iter())
        .filter(|r| model_family(r) == Some(family) && r.pool == readings[0].pool && within(r) > 0)
        .filter(|r| {
            !readings
                .iter()
                .any(|x| x.task_id == r.task_id && x.started_at == r.started_at)
        })
        .collect();
    let timed: BTreeSet<&str> = (readings.iter().chain(beside.iter().copied()))
        .map(|r| r.worker_id.as_str())
        .collect();
    // A name with a space is an Antigravity session not yet given its seat's name.
    let others: BTreeSet<&str> = (readings.iter().flat_map(|r| &r.shared_with))
        .map(String::as_str)
        .filter(|s| !timed.contains(s) && !s.contains(' '))
        .collect();
    let counted = readings.iter().filter(|r| counts(r)).count();
    let left_out = if (readings.iter()).any(|r| r.left_out.as_deref() == Some(REFILLED)) {
        Some(REFILLED.to_string())
    } else if counted == 0 {
        readings[0].left_out.clone()
    } else if done && family == "Fable" {
        Some("its tokens are not known".into())
    } else if !others.is_empty() {
        let names: Vec<&str> = others.into_iter().collect();
        Some(format!("others on the pool: {}", names.join(", ")))
    } else if done && (begin_pct.is_none() || end_pct.is_none()) {
        Some("no quota reading".into())
    } else {
        None
    };
    let each_pct = match (end, &left_out, begin_pct, end_pct) {
        (Some(_), None, Some(a), Some(b)) => {
            let ours: i64 = readings.iter().filter(|r| counts(r)).map(within).sum();
            let whole = readings.iter().map(within).sum::<i64>()
                + beside.iter().map(|r| within(r)).sum::<i64>();
            (whole > 0).then(|| (a - b) * ours as f64 / whole as f64 / counted as f64)
        }
        _ => None,
    };
    let mut shared_by_time: BTreeSet<&str> = beside.iter().map(|r| r.task_id.as_str()).collect();
    shared_by_time.extend(
        (readings.iter())
            .filter(|r| !counts(r))
            .map(|r| r.task_id.as_str()),
    );
    Stretch {
        family,
        effort,
        kind,
        started_at: start,
        ended_at: end,
        begin_pct,
        end_pct: end_pct.filter(|_| done),
        left_out,
        counted,
        each_pct,
        shared_by_time: shared_by_time.into_iter().map(String::from).collect(),
        by_tokens: false,
        own_pct: None,
        readings,
    }
}

/// Each family's average over the stretches that count: all they took, by all the readings in them.
pub fn reading_averages(stretches: &[Stretch]) -> Vec<ReadingAverage> {
    let mut of: std::collections::BTreeMap<
        (&'static str, &str, &'static str),
        Vec<(&Stretch, f64)>,
    > = Default::default();
    for s in stretches.iter().filter(|s| s.counted > 0) {
        if let Some(each) = s.each_pct {
            of.entry((s.family, &s.effort, s.kind))
                .or_default()
                .push((s, each));
        }
    }
    (of.into_iter())
        .map(|((family, effort, kind), list)| {
            let n: usize = list.iter().map(|(s, _)| s.counted).sum();
            let ms: i64 = (list.iter().flat_map(|(s, _)| &s.readings))
                .filter(|r| counts(r))
                .filter_map(|r| Some(r.ended_at? - r.started_at))
                .sum();
            ReadingAverage {
                family,
                effort: effort.into(),
                kind,
                readings: n,
                time_ms: ms / n as i64,
                pct: (list.iter())
                    .map(|(s, p)| p * s.counted as f64)
                    .sum::<f64>()
                    / n as f64,
                highest_pct: list.iter().map(|l| l.1).fold(0.0, f64::max),
                highest_own_pct: list.iter().filter_map(|l| l.0.own_pct).reduce(f64::max),
            }
        })
        .collect()
}

/// What one more reading of this kind would leave of its pool's week. Percent of that week throughout; below 0: so far
/// over it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    pub model: &'static str,
    pub effort: String,
    pub kind: &'static str,
    /// How many readings the numbers rest on.
    pub from_readings: usize,
    pub usual_minutes: i64,
    pub week: &'static str,
    pub left_pct: f64,
    /// Hours until it is full again. None: it is not being used, or not known.
    pub resets_in_h: Option<f64>,
    pub usual_pct: f64,
    pub highest_pct: f64,
    /// The reset comes before the reading would end: what is left counts only its part until then.
    pub resets_before_it_ends: bool,
    /// What all that runs now takes until the reading ends, or the reset if that is sooner, at its present rate.
    pub others_meanwhile_pct: f64,
    /// Left then, if it takes the usual, and if it takes as much as the dearest did.
    pub left_after_usual_pct: f64,
    pub left_after_highest_pct: f64,
    /// Left at the reset, if besides all that runs now goes on until then.
    pub left_at_reset_usual_pct: Option<f64>,
    pub left_at_reset_highest_pct: Option<f64>,
    /// How many of the usual one after the other, all else going on as it does.
    pub how_many_usual: i64,
    /// Only where Fable's own limit would run out, and Claude's week would not: what would be left of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fable_limit_runs_out_first: Option<f64>,
}

/// What each kind of reading would leave, from the averages and the poller's last.json.
pub fn plans(averages: &[ReadingAverage], last: &serde_json::Value, now: i64) -> Vec<Plan> {
    let round = |v: f64| (v * 10.0).round() / 10.0;
    // ( left, hours to the reset, percent an hour now )
    let read = |pool: &str, window: &str| {
        let w = &last["pools"][pool][window];
        let resets = (w["resets_at"].as_f64())
            .map(|t| (t - now as f64 / 1000.0) / 3600.0)
            .filter(|h| *h > 0.0);
        let rate = w["rate_pct_per_hour"].as_f64().unwrap_or(0.0).max(0.0);
        Some((w["remaining_pct"].as_f64()?, resets, rate))
    };
    let plan = |a: &ReadingAverage| {
        let (week, pool) = match a.family {
            "Astra" => ("Codex", "codex"),
            "Carbon" => ("Gemini", "antigravity_gemini"),
            _ => ("Claude", "claude"),
        };
        let (left, resets_in_h, rate) = read(pool, "weekly")?;
        let hours = a.time_ms as f64 / 3_600_000.0;
        let until = resets_in_h.map_or(hours, |h| h.min(hours));
        // Its part before the reset.
        let part = if hours > 0.0 { until / hours } else { 1.0 };
        let after = |pct: f64| left - pct * part - rate * until;
        let at_reset = |pct: f64| resets_in_h.map(|h| round(left - pct * part - rate * h));
        let each = a.pct + rate * hours;
        let own = (a.highest_own_pct.zip(read("claude", "weekly_fable")))
            .map(|(pct, (left, _, rate))| left - pct * part - rate * until)
            .filter(|own| *own < 0.0 && after(a.highest_pct) >= 0.0);
        Some(Plan {
            model: a.family,
            effort: a.effort.clone(),
            kind: a.kind,
            from_readings: a.readings,
            usual_minutes: a.time_ms / 60_000,
            week,
            left_pct: round(left),
            resets_in_h: resets_in_h.map(round),
            usual_pct: round(a.pct),
            highest_pct: round(a.highest_pct),
            resets_before_it_ends: until < hours,
            others_meanwhile_pct: round(rate * until),
            left_after_usual_pct: round(after(a.pct)),
            left_after_highest_pct: round(after(a.highest_pct)),
            left_at_reset_usual_pct: at_reset(a.pct),
            left_at_reset_highest_pct: at_reset(a.highest_pct),
            how_many_usual: if each > 0.0 {
                (left / each).floor() as i64
            } else {
                0
            },
            fable_limit_runs_out_first: own.map(round),
        })
    };
    averages.iter().filter_map(plan).collect()
}

/// What `seat` spent between, ( by Fable, by others ): a five minutes the run only touches gives its part of them.
fn spent_by(conn: &rusqlite::Connection, seat: &str, start: i64, end: i64) -> Result<(f64, f64)> {
    let mut stmt = conn.prepare(
        "SELECT fable, at, mtok FROM token_use WHERE name = ?1 AND at > ?2 - ?4 AND at < ?3",
    )?;
    let mut out = (0.0, 0.0);
    let mut rows = stmt.query(params![seat, start, end, BUCKET_MS])?;
    while let Some(r) = rows.next()? {
        let (fable, at, mtok): (bool, i64, f64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let part = mtok * ((at + BUCKET_MS).min(end) - at.max(start)) as f64 / BUCKET_MS as f64;
        *(if fable { &mut out.0 } else { &mut out.1 }) += part;
    }
    Ok(out)
}

impl Database {
    /// Takes in what the sessions spent. The poller sends the last two hours each time, the first five minutes of
    /// them perhaps in part: the larger number holds.
    pub fn note_token_use(&self, uses: &[TokenUse], now: i64) -> Result<usize> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let mut n = 0;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO token_use (session, fable, at, name, mtok) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT DO UPDATE SET mtok = MAX(mtok, excluded.mtok), name = excluded.name",
                )?;
                for u in uses {
                    for (at, fable, mtok) in &u.spent {
                        n += stmt.execute(params![u.session, *fable != 0, at * 1000, u.name, mtok])?;
                    }
                }
            }
            tx.execute("DELETE FROM token_use WHERE at < ?1", params![now - KEEP_USE_MS])?;
            tx.commit()?;
            Ok(n)
        })
    }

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
                // A task may leave `working` with its row left open ( seats which signed off, until 2026-12-27 ), or be
                // deleted, rows and all.
                "UPDATE task_runs SET ended_at = CASE
                     WHEN NOT EXISTS (SELECT 1 FROM task_sequence s WHERE s.id = task_runs.id) THEN ?1
                     ELSE (SELECT COALESCE(s.end_timestamp, CASE WHEN t.status != 'working' THEN t.updated_at END)
                           FROM task_sequence s JOIN tasks t ON t.id = s.task_id WHERE s.id = task_runs.id) END
                 WHERE ended_at IS NULL",
                params![now],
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
            let mut found: Option<Rates> = None;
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
                let claude = matches!(pool.as_deref(), Some("claude" | FABLE_POOL));
                if claude && now - end < USE_WITHIN_MS {
                    continue;
                }
                let (mut mtok, mut week_pct, mut fable_pct) = (None, None, None);
                if claude {
                    let (fable, other) = spent_by(&tx, &seat, start, end)?;
                    if fable + other > 0.0 {
                        let k = match found {
                            Some(k) => k,
                            None => {
                                let h = text.as_deref().unwrap_or("");
                                let mut stmt = tx.prepare("SELECT at, fable, mtok FROM token_use WHERE at > ?1")?;
                                let used: Vec<(i64, bool, f64)> = stmt
                                    .query_map(params![now - RATE_OVER_MS - RATE_SPAN_MS], |r| {
                                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                rates(&pool_readings(h, "claude"), &pool_readings(h, FABLE_POOL), &used)
                            }
                        };
                        found = Some(k);
                        // Nothing spent on a model needs no rate for it.
                        let took = |spent: f64, rate: Option<f64>| {
                            if spent == 0.0 { Some(0.0) } else { rate.map(|r| r * spent) }
                        };
                        mtok = Some(fable + other);
                        week_pct = took(fable, k.week_by_fable).zip(took(other, k.week_by_other)).map(|(a, b)| a + b);
                        fable_pct = took(fable, k.fable).filter(|_| fable > 0.0);
                    }
                }
                let next: Option<String> = tx
                    .query_row(
                        "SELECT COALESCE((SELECT status FROM task_sequence WHERE task_id = ?1 AND id > ?2
                             AND status IS NOT NULL ORDER BY id LIMIT 1), status) FROM tasks WHERE id = ?1",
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
                    "UPDATE task_runs SET begin_pct = ?2, end_pct = ?3, left_out = ?4, settled = 1,
                         mtok = ?5, week_pct = ?6, fable_pct = ?7 WHERE id = ?1",
                    params![id, begin_pct, end_pct, left_out, mtok, week_pct, fable_pct],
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
                "SELECT r.task_id, r.title, r.worker_id, r.pool, r.model, r.effort, r.started_at, r.ended_at,
                        r.begin_pct, r.end_pct, r.shared_with, r.settled, r.left_out, r.mtok, r.week_pct, r.fable_pct, t.tags
                 FROM task_runs r LEFT JOIN tasks t ON t.id = r.task_id ORDER BY r.started_at DESC LIMIT ?1",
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
                    mtok: r.get(13)?,
                    week_pct: r.get(14)?,
                    fable_pct: r.get(15)?,
                    reading: r
                        .get::<_, Option<String>>(16)?
                        .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
                        .and_then(|t| {
                            (t.iter()).find_map(|t| t.strip_prefix("reading:").map(String::from))
                        }),
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::now_ms;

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
    fn a_reading_whose_seat_signs_off_has_ended() {
        let points = [(T0 - M, 50.0), (now_ms() + M, 45.0)];
        for row_left_open in [false, true] {
            let db = setup();
            step(&db, 1, "A", "astra1-x", "working", T0);
            db.note_task_runs(&[], String::new, T0 + M).unwrap();
            db.with_conn(|c| {
                Ok(c.execute("UPDATE tasks SET worker_id = 'astra1-x' WHERE id = 'A'", [])?)
            })
            .unwrap();
            db.unregister_worker("astra1-x", "completed").unwrap();
            if row_left_open {
                db.with_conn(|c| {
                    c.execute("DELETE FROM task_sequence WHERE id > 1", [])?;
                    Ok(c.execute("UPDATE task_sequence SET end_timestamp = NULL", [])?)
                })
                .unwrap();
            }
            db.note_task_runs(&[], || history(&points), now_ms() + 2 * M)
                .unwrap();
            let r = &db.task_runs(9).unwrap()[0];
            assert!(r.settled && r.ended_at.is_some(), "{r:?}");
            assert_eq!((r.end_pct, r.left_out.as_deref()), (Some(45.0), None));
        }
        // A deleted task's run ends too.
        let db = setup();
        step(&db, 1, "A", "astra1-x", "working", T0);
        db.note_task_runs(&[], String::new, T0 + M).unwrap();
        db.with_conn(|c| {
            c.execute("DELETE FROM task_sequence", [])?;
            Ok(c.execute("DELETE FROM tasks WHERE id = 'A'", [])?)
        })
        .unwrap();
        db.note_task_runs(&[], String::new, T0 + 60 * M).unwrap();
        db.note_task_runs(&[], String::new, T0 + 120 * M).unwrap();
        let r = &db.task_runs(9).unwrap()[0];
        assert_eq!(
            (r.settled, r.left_out.as_deref()),
            (true, Some(NOT_FINISHED))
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
            mtok: None,
            week_pct: None,
            fable_pct: None,
            reading: None,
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
                kind: "whole",
                readings,
                time_ms: time * M,
                pct,
                highest_pct: 4.0,
                highest_own_pct: None,
            }]
        };
        assert_eq!(reading_averages(&s), astra(4, 25, 4.0));
        // One still runs: its stretch waits.
        (runs[1].settled, runs[1].ended_at) = (false, None);
        let s = stretches(&runs);
        assert_eq!((s.len(), s[0].readings.len(), s[0].ended_at), (1, 4, None));
        assert!(reading_averages(&s).is_empty());
        // Another model on the pool spoils its stretch and no other.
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
        // One not finished, and the same model's other work, take their part by their time: 100 minutes in all.
        runs[1].shared_with = vec!["a".into(), "e".into(), "Read CLAUDE.md first".into()];
        runs[1].left_out = Some(NOT_FINISHED.into());
        let mut other = run("E", "e", "gpt-6.3-astra", (30, 60), (90.0, 83.0), &["b"]);
        other.title = "A paper attacked".into();
        other.effort = Some("medium".into());
        runs.push(other);
        let s = stretches(&runs);
        assert_eq!((s[1].left_out.as_deref(), s[1].counted), (None, 2));
        assert_eq!(s[1].shared_by_time, ["B", "E"]);
        assert!((s[1].each_pct.unwrap() - 12.0 * 40.0 / 100.0 / 2.0).abs() < 1e-9);
        assert_eq!(reading_averages(&s)[0].readings, 3);
        runs.pop();
        // A quota reset within it leaves nothing to measure.
        runs[1].left_out = Some(REFILLED.into());
        assert_eq!(stretches(&runs)[1].left_out.as_deref(), Some(REFILLED));
        // Readings by the premium models at their levels, and nothing else.
        runs[0].title = "Build it, already".into();
        runs[1].effort = Some("xhigh".into());
        runs[2].model = Some("claude-opus-5-6".into());
        assert_eq!(stretches(&runs).len(), 1);
        runs[2].model = Some("claude-fable-5-2".into());
        assert_eq!(stretches(&runs).len(), 2);
    }

    /// Three days: Fable and the others spend unlike amounts each four hours, and the week falls by 0.15 and 0.04 a
    /// million, Fable's own limit by 0.3.
    fn three_days() -> (String, Vec<TokenUse>) {
        let (mut week, mut own) = (100.0, 100.0);
        let mut lines = Vec::new();
        let mut spent = Vec::new();
        for i in 0..72 * 12 {
            let at = T0 / 1000 + i * 300;
            for (window, left) in [("weekly", week), ("weekly_fable", own)] {
                lines.push(serde_json::json!({"pool": "claude", "window": window, "observed_at": at, "remaining_pct": left}).to_string());
            }
            let span = i / 48;
            let (f, o) = ((span % 3) as f64 * 0.1, (span % 4) as f64 * 0.2);
            spent.extend([(at, 1, f), (at, 0, o)].into_iter().filter(|s| s.2 > 0.0));
            week -= 0.15 * f + 0.04 * o;
            own -= 0.3 * f;
        }
        let all = TokenUse {
            session: "all".into(),
            name: "the others".into(),
            spent,
        };
        (lines.join("\n"), vec![all])
    }

    #[test]
    fn what_a_million_tokens_takes_is_found() {
        let (h, uses) = three_days();
        let mut used: Vec<_> = (uses[0].spent.iter())
            .map(|s| (s.0 * 1000, s.1 != 0, s.2))
            .collect();
        used.sort_by_key(|u| u.0);
        let (week, own) = (pool_readings(&h, "claude"), pool_readings(&h, FABLE_POOL));
        let k = rates(&week, &own, &used);
        let near = |a: Option<f64>, b: f64| (a.unwrap() - b).abs() < 1e-3;
        assert!(
            near(k.week_by_fable, 0.15) && near(k.week_by_other, 0.04) && near(k.fable, 0.3),
            "{k:?}"
        );
        // Too little to go by.
        assert_eq!(rates(&week, &own, &[]), Rates::default());
        assert_eq!(
            rates(&week[..100].to_vec(), &own[..100].to_vec(), &used),
            Rates::default()
        );
        // Opus alone.
        used.retain(|u| !u.1);
        let falls: PoolReadings = (0..72 * 12)
            .map(|i| {
                let at = T0 + i * 300_000;
                (
                    at,
                    100.0 - 0.04 * used.iter().filter(|u| u.0 < at).map(|u| u.2).sum::<f64>(),
                )
            })
            .collect();
        let k = rates(&falls, &Vec::new(), &used);
        assert!(
            near(k.week_by_other, 0.04) && k.week_by_fable.is_none() && k.fable.is_none(),
            "{k:?}"
        );
    }

    #[test]
    fn a_claude_task_is_measured_by_its_own_tokens_with_others_on_the_pool() {
        let db = setup();
        db.with_conn(|c| {
            Ok(c.execute(
                "UPDATE workers SET pool = 'claude', model_kind = 'claude-fable-5-2', effort = 'xhigh' WHERE id = 'astra1-x'",
                [],
            )?)
        })
        .unwrap();
        let (h, mut uses) = three_days();
        let start = T0 + 48 * 60 * M;
        // Half of the first five minutes is the run's, all of the second, nothing of the third.
        let at = start / 1000 - 150;
        uses.push(TokenUse {
            session: "mine".into(),
            name: "astra1-x".into(),
            spent: vec![(at, 1, 0.02), (at + 300, 1, 0.03), (at + 600, 1, 0.5)],
        });
        db.note_token_use(&uses, start).unwrap();
        // Sent again with the first five minutes only in part: nothing is lost, nothing is counted twice.
        uses[1].spent[0].2 = 0.005;
        db.note_token_use(&uses[1..], start).unwrap();
        step(&db, 1, "A", "astra1-x", "working", start);
        db.note_task_runs(&[], String::new, start + M).unwrap();
        let end = start + 450_000;
        step(&db, 2, "A", "astra1-x", "testing", end);
        let mut other = seen("fable2", start + 2 * M);
        other.pool = FABLE_POOL;
        let look = |now| {
            db.note_task_runs(std::slice::from_ref(&other), || h.clone(), now)
                .unwrap();
            db.task_runs(9).unwrap()[0].clone()
        };
        assert!(!look(end + M).settled, "the last minutes are still to come");
        let r = look(end + 6 * M);
        assert_eq!((r.settled, r.left_out.as_deref()), (true, Some("shared")));
        assert!((r.mtok.unwrap() - 0.04).abs() < 1e-9, "{r:?}");
        // At 0.3 percent of Fable's limit a million, and 0.15 of the week.
        let per_million = |pct: Option<f64>| pct.unwrap() / 0.04;
        assert!((per_million(r.fable_pct) - 0.3).abs() < 0.01, "{r:?}");
        assert!((per_million(r.week_pct) - 0.15).abs() < 0.01, "{r:?}");
        let s = stretches(&[r.clone()]);
        assert!(s[0].by_tokens && s[0].left_out.is_none(), "{s:?}");
        let a = &reading_averages(&s)[0];
        assert_eq!(
            (a.readings, Some(a.pct), a.highest_own_pct),
            (1, r.week_pct, r.fable_pct)
        );
        // Not finished: it is shown, and in no average.
        let mut cut = r;
        assert_eq!(s[0].kind, "part");
        cut.left_out = Some(NOT_FINISHED.into());
        let s = stretches(&[cut]);
        assert_eq!(
            (s[0].counted, s[0].left_out.as_deref()),
            (0, Some(NOT_FINISHED))
        );
        assert!(s[0].each_pct.is_some() && reading_averages(&s).is_empty());
    }

    #[test]
    fn the_coordinators_tag_says_what_a_reading_is() {
        let db = setup();
        db.with_conn(|c| {
            Ok(c.execute("UPDATE tasks SET title = 'Backup, then perhaps the cure', tags = '[\"x\",\"reading:whole\"]' WHERE id = 'A'", [])?)
        })
        .unwrap();
        step(&db, 1, "A", "astra2-x", "working", T0);
        db.note_task_runs(&[], String::new, T0 + M).unwrap();
        let mut r = db.task_runs(9).unwrap().remove(0);
        assert_eq!(family(&r), Some(("Astra", "high", "whole")));
        r.effort = Some("medium".into());
        assert_eq!(family(&r), Some(("Astra", "medium", "whole")));
        r.reading = Some("part".into());
        assert_eq!(family(&r), Some(("Astra", "medium", "part")));
        r.reading = None;
        assert_eq!(family(&r), None);
        r.effort = Some("high".into());
        r.title = "A directed reading".into();
        assert_eq!(family(&r), Some(("Astra", "high", "part")));
    }

    #[test]
    fn a_coordinator_sees_whether_one_more_reading_fits() {
        let average = |family, pct, highest_pct, highest_own_pct| ReadingAverage {
            family,
            effort: "xhigh".into(),
            kind: "whole",
            readings: 4,
            time_ms: 120 * M,
            pct,
            highest_pct,
            highest_own_pct,
        };
        let fable = [average("Fable", 2.0, 3.0, Some(6.0))];
        let last = |resets_in_h: i64, own: f64| {
            serde_json::json!({"pools": {
                "claude": {"weekly": {"remaining_pct": 8.0, "resets_at": T0 / 1000 + resets_in_h * 3600, "rate_pct_per_hour": 2.0},
                           "weekly_fable": {"remaining_pct": own, "resets_at": T0 / 1000 + resets_in_h * 3600}},
                "codex": {"weekly": {"remaining_pct": 100.0, "resets_at": null, "rate_pct_per_hour": null}}}})
        };
        let two = [
            average("Astra", 6.0, 11.0, None),
            average("Carbon", 3.0, 4.0, None),
        ];
        let p = plans(&two, &last(5, 43.0), T0);
        // Nothing is said of a pool the poller does not know.
        assert_eq!((p.len(), p[0].model, p[0].how_many_usual), (1, "Astra", 16));
        assert_eq!(
            (p[0].resets_in_h, p[0].left_at_reset_usual_pct),
            (None, None)
        );
        // 8 is left: the reading takes 2, or 3, the others 4 in its two hours and 10 until the reset.
        let p = plans(&fable, &last(5, 43.0), T0).remove(0);
        assert_eq!(
            (p.left_after_usual_pct, p.left_after_highest_pct),
            (2.0, 1.0)
        );
        assert_eq!(
            (p.left_at_reset_usual_pct, p.left_at_reset_highest_pct),
            (Some(-4.0), Some(-5.0))
        );
        assert_eq!((p.how_many_usual, p.resets_before_it_ends), (1, false));
        let shown = serde_json::to_string(&p).unwrap();
        assert!(!shown.contains("fable_limit"), "{shown}");
        // The reset comes half way: half of it, and one hour of the others, is this week's.
        let p = plans(&fable, &last(1, 43.0), T0).remove(0);
        assert!(p.resets_before_it_ends);
        assert_eq!((p.usual_pct, p.others_meanwhile_pct), (2.0, 2.0));
        assert_eq!(
            (p.left_after_usual_pct, p.left_at_reset_usual_pct),
            (5.0, Some(5.0))
        );
        // Fable's own limit is told of where it alone would run out.
        let p = plans(&fable, &last(5, 4.0), T0).remove(0);
        assert_eq!(p.fable_limit_runs_out_first, Some(-2.0));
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

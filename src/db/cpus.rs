//! CPU reservations ( task-CPU-RESERVE, V025, David 2026-12-21 ). A seat reserves processors on a machine right
//! before a heavy step, as a range ( "8 to 16" ), and releases them right after.
//!
//! - `any` counts CPUs: the efficiency ones first, performance ones only when those run out.
//! - `p` and `timing` count whole performance cores, every thread of each. `timing` also asks the machine's side
//!   ( `tg-cpus` ) to move other processes off them; the server grants both alike.
//! - Too few free: the request waits. First come, first served, but one that waits for performance cores does not
//!   hold up a request the efficiency CPUs can serve.
//! - A reservation lives as long as one command: `tools/tg-cpus run` takes it, starts the command on it, says every
//!   half minute what the command uses, and releases it when the command ends. No daemon, no ssh.
//! - It ends on release, when `tg-cpus` has been silent for `SILENT_MS` ( it was killed ), when its seat is gone, when
//!   its task is no longer `working`, or when it is reclaimed: someone waits, the command has used under a tenth of
//!   it for `IDLE_MS`, its seat was asked, and `ANSWER_MS` later it is still idle.
//! - A job that is no seat ( a nightly service ) reserves under a name of its own ( `job` ): the same life, but no
//!   seat to end with and none to ask - idle while another waits, it is taken back after the same nine minutes.
//! - Sharing: an `any` request that would wait gets CPUs that others hold but have left idle, as `share` says. A
//!   holder keeps its hold; no CPU is promised more than twice; `p` and `timing` cores are never shared.
//! - `background` holds nothing and never waits: it may use every CPU at the lowest priority ( the machine's side sees
//!   to it ), but those in `avoid`, held for `p` or `timing`. What it uses counts as idle when CPUs are shared.
//! - A `tg-cpus` the server could not hear ( a network fault ) gets the same CPUs back if they are still free.

use super::worktrees::resolve_machine_in_tx;
use super::{Database, now_ms};
use anyhow::{Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Idle this long while someone waits: the holder is asked.
pub const IDLE_MS: i64 = 6 * 60 * 1000;
/// Asked this long ago and still idle: the CPUs are taken back.
pub const ANSWER_MS: i64 = 3 * 60 * 1000;
/// No word from a reservation's `tg-cpus` for this long: it is dead.
pub const SILENT_MS: i64 = 2 * 60 * 1000;
const SILENT: &str = "silent";
/// CPUs are shared by what was used over this long.
pub const SHARE_WINDOW_MS: i64 = 2 * 60 * 1000;
/// At most one new sharer in this long, so that its use shows before the next.
pub const SHARE_EVERY_MS: i64 = 60 * 1000;
/// No sharing with less than this part of the memory available.
const SHARE_MEMORY: f64 = 0.25;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuLayout {
    pub machine: String,
    pub p_cores: Vec<Vec<u32>>,
    pub e_cpus: Vec<u32>,
    pub can_pin: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CpuReservation {
    pub id: i64,
    pub machine: String,
    pub worker_id: String,
    /// Not a seat: a job under a name of its own.
    pub job: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub kind: String,
    pub min: u32,
    pub max: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// waiting, held or ended.
    pub status: String,
    pub cpus: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub granted_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_at: Option<i64>,
    /// Granted CPUs that another held but left idle.
    pub shared: bool,
    /// What the command last said it uses, in CPUs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<f64>,
    /// For a background job: the CPUs it must stay off.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub avoid: Vec<u32>,
    #[serde(skip)]
    recent: Samples,
}

/// ( time, value ), oldest first.
type Samples = Vec<(i64, f64)>;

/// The samples of the last window, if they tell of most of it.
fn window(s: &Samples, now: i64) -> Option<Vec<f64>> {
    let from = now - SHARE_WINDOW_MS;
    let first = s.iter().find(|x| x.0 >= from)?;
    let last = s.last()?;
    (first.0 <= now - SHARE_WINDOW_MS * 2 / 3 && last.0 >= now - SHARE_WINDOW_MS / 2)
        .then(|| s.iter().filter(|x| x.0 >= from).map(|x| x.1).collect())
}

/// How long a temperature stands for the stats after it which bring none.
const TEMPERATURE_KEPT_MS: i64 = 150_000;

/// `stats` with its temperature's time, `temp_at`; without a temperature, with the last one while that is fresh. On some
/// machines only the `tg-cpus stats` the server asks for once a minute can read the sensors, not the seats' own runs.
fn with_temperature(stats: &serde_json::Value, before: &str, now: i64) -> serde_json::Value {
    let mut stats = stats.clone();
    if stats["temp_c"].is_number() {
        stats["temp_at"] = now.into();
    } else if let Ok(b) = serde_json::from_str::<serde_json::Value>(before)
        && b["temp_c"].is_number()
        && (b["temp_at"].as_i64()).is_some_and(|at| now - at <= TEMPERATURE_KEPT_MS)
    {
        stats["temp_c"] = b["temp_c"].clone();
        stats["temp_at"] = b["temp_at"].clone();
    }
    stats
}

const HISTORY_KEPT_MS: i64 = 30 * 24 * 3600 * 1000;

/// How long the processor was slowed for heat since the stats before, `before_at`: by its own count, `throttled_ms`,
/// which starts anew with the machine; or, where only a limit is told, all the time while it is under 100 %.
fn slowed_ms(
    stats: &serde_json::Value,
    before: &serde_json::Value,
    before_at: i64,
    now: i64,
) -> i64 {
    if let Some(n) = stats["throttled_ms"].as_i64() {
        return (before["throttled_ms"].as_i64()).map_or(0, |b| if n >= b { n - b } else { n });
    }
    let limited = stats["heat_limit"].as_f64().is_some_and(|l| l < 100.0);
    if limited {
        (now - before_at).clamp(0, 60_000)
    } else {
        0
    }
}

/// One stretch of a machine's history: ( its start in ms, highest temperature, mean CPU use in percent, seconds slowed ).
pub type HistoryPoint = (i64, Option<f64>, Option<f64>, f64);

fn with_sample(s: &Samples, now: i64, value: f64) -> Result<String> {
    let mut s: Samples = s
        .iter()
        .filter(|x| x.0 >= now - SHARE_WINDOW_MS)
        .copied()
        .collect();
    s.push((now, value));
    Ok(serde_json::to_string(&s)?)
}

fn most(v: &[f64]) -> f64 {
    v.iter().copied().fold(0.0, f64::max)
}

/// A reservation with its task's title, for the Machines page.
#[derive(Debug, Clone, Serialize)]
pub struct NamedReservation {
    #[serde(flatten)]
    pub reservation: CpuReservation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_title: Option<String>,
}

/// One machine on the Machines page.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MachineOverview {
    pub name: String,
    pub aliases: Vec<String>,
    pub note: Option<String>,
    pub layout: Option<CpuLayout>,
    /// As the machine sent them; None: it never did.
    pub stats: Option<serde_json::Value>,
    pub stats_at: Option<i64>,
    pub reservations: Vec<NamedReservation>,
}

#[derive(Debug, Clone, Default)]
pub struct ReserveInput {
    pub machine: String,
    pub worker_id: String,
    pub task_id: Option<String>,
    pub kind: String,
    pub min: u32,
    pub max: u32,
    pub note: Option<String>,
    pub job: bool,
}

/// What one look at a holder's use led to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleStep {
    Nothing,
    /// Ask the holder now.
    Ask,
    /// It was taken back.
    Reclaimed,
}

/// The CPUs a request gets from `free`, or None when it must wait.
pub fn allocate(
    layout: &CpuLayout,
    free: &BTreeSet<u32>,
    kind: &str,
    min: u32,
    max: u32,
) -> Option<Vec<u32>> {
    let (min, max) = (min as usize, max as usize);
    let whole: Vec<&Vec<u32>> = layout
        .p_cores
        .iter()
        .filter(|c| c.iter().all(|t| free.contains(t)))
        .collect();
    let mut got: Vec<u32> = if kind == "any" {
        // The efficiency CPUs, then what is left of broken performance cores, then whole ones from the last.
        let e = layout.e_cpus.iter().copied();
        let broken = layout
            .p_cores
            .iter()
            .filter(|c| !whole.contains(c))
            .flatten()
            .copied();
        let p = whole.iter().rev().flat_map(|c| c.iter().copied());
        let all: Vec<u32> = e
            .chain(broken)
            .chain(p)
            .filter(|c| free.contains(c))
            .collect();
        if all.len() < min {
            return None;
        }
        all.into_iter().take(max).collect()
    } else {
        if whole.len() < min {
            return None;
        }
        whole.into_iter().take(max).flatten().copied().collect()
    };
    got.sort_unstable();
    Some(got)
}

const COLS: &str = "id, machine, worker_id, task_id, kind, min_count, max_count, note, status, cpus, end_reason, \
                    created_at, granted_at, idle_since, asked_at, job, shared, recent_use";

fn row(r: &Row) -> rusqlite::Result<CpuReservation> {
    let cpus: String = r.get(9)?;
    let recent: String = r.get(17)?;
    let recent: Samples = serde_json::from_str(&recent).unwrap_or_default();
    Ok(CpuReservation {
        id: r.get(0)?,
        machine: r.get(1)?,
        worker_id: r.get(2)?,
        task_id: r.get(3)?,
        kind: r.get(4)?,
        min: r.get(5)?,
        max: r.get(6)?,
        note: r.get(7)?,
        status: r.get(8)?,
        cpus: serde_json::from_str(&cpus).unwrap_or_default(),
        end_reason: r.get(10)?,
        created_at: r.get(11)?,
        granted_at: r.get(12)?,
        idle_since: r.get(13)?,
        asked_at: r.get(14)?,
        job: r.get(15)?,
        shared: r.get(16)?,
        busy: recent.last().map(|x| x.1),
        avoid: Vec::new(),
        recent,
    })
}

fn open_rows(conn: &Connection, machine: Option<&str>) -> Result<Vec<CpuReservation>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM cpu_reservations
         WHERE status != 'ended' AND (?1 IS NULL OR machine = ?1) ORDER BY id"
    ))?;
    let rows = stmt
        .query_map(params![machine], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn one(conn: &Connection, id: i64) -> Result<CpuReservation> {
    conn.query_row(
        &format!("SELECT {COLS} FROM cpu_reservations WHERE id = ?1"),
        params![id],
        row,
    )
    .optional()?
    .ok_or_else(|| anyhow!("no CPU reservation {}", id))
}

/// `one`, and for a background job the CPUs it must stay off.
fn told(conn: &Connection, id: i64) -> Result<CpuReservation> {
    let mut r = one(conn, id)?;
    if r.kind == "background" {
        let open = open_rows(conn, Some(&r.machine))?;
        r.avoid = open
            .iter()
            .filter(|o| o.kind == "p" || o.kind == "timing")
            .flat_map(|o| o.cpus.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
    }
    Ok(r)
}

/// CPUs for an `any` request that finds too few free: the free ones and those that others hold but have left idle
/// for the whole window, as many as the machine as a whole left idle. None: it waits.
fn share(
    conn: &Connection,
    layout: &CpuLayout,
    free: &BTreeSet<u32>,
    want: &CpuReservation,
    now: i64,
) -> Result<Option<Vec<u32>>> {
    let machine = &layout.machine;
    let last: Option<i64> = conn.query_row(
        "SELECT MAX(granted_at) FROM cpu_reservations WHERE machine = ?1 AND shared = 1",
        params![machine],
        |r| r.get(0),
    )?;
    if last.is_some_and(|t| now - t < SHARE_EVERY_MS) {
        return Ok(None);
    }
    let told: Option<(String, String)> = conn
        .query_row(
            "SELECT stats, recent_cpu FROM machine_stats WHERE machine = ?1",
            params![machine],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((stats, recent)) = told else {
        return Ok(None);
    };
    let recent: Samples = serde_json::from_str(&recent).unwrap_or_default();
    let Some(percent) = window(&recent, now) else {
        return Ok(None);
    };
    let stats: serde_json::Value = serde_json::from_str(&stats).unwrap_or_default();
    let memory = |k: &str| stats["memory"][k].as_f64().unwrap_or(0.0);
    if memory("total") <= 0.0 || memory("available") < memory("total") * SHARE_MEMORY {
        return Ok(None);
    }

    let open = open_rows(conn, Some(machine))?;
    let all = layout.p_cores.iter().flatten().count() + layout.e_cpus.len();
    // What the whole machine left idle, whoever used the rest; what background jobs use is as good as idle.
    let mut idle = all as f64 * (1.0 - most(&percent) / 100.0);
    let holders = |c: u32| open.iter().filter(|r| r.cpus.contains(&c)).count();
    let mut lent: Vec<(usize, Vec<u32>)> = Vec::new();
    for r in open.iter().filter(|r| r.status == "held") {
        let used = window(&r.recent, now);
        if r.kind == "background" {
            idle += used.map_or(0.0, |u| u.iter().copied().fold(f64::MAX, f64::min));
            continue;
        }
        let Some(used) = used else {
            idle -= r.cpus.len() as f64; // too new to have shown what it will use
            continue;
        };
        if r.kind != "any" {
            // Its cores are its own, used or not.
            idle -= (r.cpus.len() as f64 - most(&used)).max(0.0);
            continue;
        }
        let alone: Vec<u32> = r
            .cpus
            .iter()
            .copied()
            .filter(|c| holders(*c) == 1)
            .collect();
        let twice = r.cpus.len() - alone.len();
        let spare = (r.cpus.len() as f64 - most(&used)).floor() - twice as f64;
        if spare >= 1.0 {
            lent.push((spare as usize, alone));
        }
    }
    lent.sort_by_key(|l| std::cmp::Reverse(l.0));
    let mut got: Vec<u32> = free.iter().copied().collect();
    for (spare, mut cpus) in lent {
        cpus.sort_by_key(|c| (!layout.e_cpus.contains(c), *c));
        got.extend(cpus.into_iter().take(spare));
    }
    got.truncate((want.max as usize).min(idle.max(0.0) as usize));
    got.sort_unstable();
    Ok((got.len() >= want.min as usize).then_some(got))
}

fn layout_of(conn: &Connection, machine: &str) -> Result<Option<CpuLayout>> {
    Ok(conn
        .query_row(
            "SELECT machine, p_cores, e_cpus, can_pin FROM cpu_layouts WHERE machine = ?1",
            params![machine],
            |r| {
                let (p, e): (String, String) = (r.get(1)?, r.get(2)?);
                Ok(CpuLayout {
                    machine: r.get(0)?,
                    p_cores: serde_json::from_str(&p).unwrap_or_default(),
                    e_cpus: serde_json::from_str(&e).unwrap_or_default(),
                    can_pin: r.get(3)?,
                })
            },
        )
        .optional()?)
}

fn end(conn: &Connection, id: i64, reason: &str, now: i64) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE cpu_reservations SET status = 'ended', end_reason = ?2, ended_at = ?3
         WHERE id = ?1 AND status != 'ended'",
        params![id, reason, now],
    )? > 0)
}

/// End what no longer has a seat or a working task, then grant what fits, oldest first.
fn settle(conn: &Connection, machine: &str, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE cpu_reservations SET status = 'ended', end_reason = 'seat gone', ended_at = ?2
         WHERE machine = ?1 AND status != 'ended' AND job = 0 AND worker_id NOT IN (SELECT id FROM workers)",
        params![machine, now],
    )?;
    conn.execute(
        "UPDATE cpu_reservations SET status = 'ended', end_reason = 'task no longer working', ended_at = ?2
         WHERE machine = ?1 AND status != 'ended' AND task_id IS NOT NULL
           AND task_id NOT IN (SELECT id FROM tasks WHERE status = 'working' AND deleted_at IS NULL)",
        params![machine, now],
    )?;
    conn.execute(
        "UPDATE cpu_reservations SET status = 'ended', end_reason = ?3, ended_at = ?2
         WHERE machine = ?1 AND status != 'ended' AND seen_at < ?4",
        params![machine, now, SILENT, now - SILENT_MS],
    )?;
    let Some(layout) = layout_of(conn, machine)? else {
        return Ok(());
    };
    conn.execute(
        "UPDATE cpu_reservations SET status = 'held', granted_at = ?2
         WHERE machine = ?1 AND status = 'waiting' AND kind = 'background'",
        params![machine, now],
    )?;
    let rows = open_rows(conn, Some(machine))?;
    let mut free: BTreeSet<u32> = layout
        .p_cores
        .iter()
        .flatten()
        .chain(&layout.e_cpus)
        .copied()
        .collect();
    for c in rows.iter().flat_map(|r| &r.cpus) {
        free.remove(c);
    }
    for r in rows.iter().filter(|r| r.status == "waiting") {
        if let Some(cpus) = allocate(&layout, &free, &r.kind, r.min, r.max) {
            for c in &cpus {
                free.remove(c);
            }
            conn.execute(
                "UPDATE cpu_reservations SET status = 'held', cpus = ?2, granted_at = ?3 WHERE id = ?1",
                params![r.id, serde_json::to_string(&cpus)?, now],
            )?;
        } else if r.kind == "any" {
            // While one waits for performance cores, nothing new is shared: they are to come free.
            let cores_wanted = rows
                .iter()
                .any(|o| o.status == "waiting" && o.kind != "any");
            if !cores_wanted && let Some(cpus) = share(conn, &layout, &free, r, now)? {
                conn.execute(
                    "UPDATE cpu_reservations SET status = 'held', cpus = ?2, granted_at = ?3, shared = 1
                     WHERE id = ?1",
                    params![r.id, serde_json::to_string(&cpus)?, now],
                )?;
            }
            break; // nothing later may overtake it
        } else {
            for c in layout.p_cores.iter().flatten() {
                free.remove(c); // kept for it as they come free; the efficiency CPUs go on being dealt
            }
        }
    }
    Ok(())
}

impl Database {
    /// Register or replace a machine's CPUs.
    pub fn set_cpu_layout(&self, l: &CpuLayout) -> Result<CpuLayout> {
        let all: Vec<u32> = l
            .p_cores
            .iter()
            .flatten()
            .chain(&l.e_cpus)
            .copied()
            .collect();
        if all.is_empty() || l.p_cores.iter().any(Vec::is_empty) {
            bail!("a layout names at least one CPU, and no empty core");
        }
        if all.iter().collect::<BTreeSet<_>>().len() != all.len() {
            bail!("a CPU is named twice in the layout");
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let machine = resolve_machine_in_tx(&tx, &l.machine, "machine")?;
            tx.execute(
                "INSERT INTO cpu_layouts (machine, p_cores, e_cpus, can_pin, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(machine) DO UPDATE SET p_cores = ?2, e_cpus = ?3, can_pin = ?4, updated_at = ?5",
                params![
                    machine,
                    serde_json::to_string(&l.p_cores)?,
                    serde_json::to_string(&l.e_cpus)?,
                    l.can_pin,
                    now_ms()
                ],
            )?;
            let out = layout_of(&tx, &machine)?.ok_or_else(|| anyhow!("layout not stored"))?;
            tx.commit()?;
            Ok(out)
        })
    }

    pub fn cpu_layouts(&self) -> Result<Vec<CpuLayout>> {
        self.with_conn(|conn| {
            let names = conn
                .prepare("SELECT machine FROM cpu_layouts ORDER BY machine")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            names
                .iter()
                .filter_map(|m| layout_of(conn, m).transpose())
                .collect()
        })
    }

    /// Ask for CPUs: held at once when enough are free, else waiting.
    pub fn reserve_cpus(&self, i: &ReserveInput) -> Result<CpuReservation> {
        if !matches!(i.kind.as_str(), "any" | "p" | "timing" | "background") {
            bail!("kind is any, p, timing or background, not '{}'", i.kind);
        }
        if i.min == 0 || i.max < i.min {
            bail!("give 1 <= min <= max ( got {} to {} )", i.min, i.max);
        }
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let machine = resolve_machine_in_tx(&tx, &i.machine, "machine")?;
            let layout = layout_of(&tx, &machine)?
                .ok_or_else(|| anyhow!("{} has no CPU layout: register it first", machine))?;
            let cores = layout.p_cores.len();
            let (most, unit) = if i.kind == "any" || i.kind == "background" {
                (layout.p_cores.iter().flatten().count() + layout.e_cpus.len(), "CPUs")
            } else {
                (cores, "performance cores")
            };
            if i.min as usize > most {
                bail!("{} has {} {}: {} can never be granted", machine, most, unit, i.min);
            }
            let seat: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workers WHERE id = ?1)",
                params![i.worker_id],
                |r| r.get(0),
            )?;
            if i.job && (seat || i.worker_id.trim().is_empty()) {
                bail!("a job's name is its own, not a seat's ( '{}' )", i.worker_id);
            }
            if !i.job && !seat {
                bail!(
                    "seat {} is not connected ( a job that is no seat: tg-cpus run --job <name> )",
                    i.worker_id
                );
            }
            if let Some(t) = &i.task_id {
                let status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                        params![t],
                        |r| r.get(0),
                    )
                    .optional()?;
                match status.as_deref() {
                    Some("working") => {}
                    Some(s) => bail!("task {} is {}, not working", t, s),
                    None => bail!("no task {}", t),
                }
            }
            tx.execute(
                "INSERT INTO cpu_reservations
                    (machine, worker_id, task_id, kind, min_count, max_count, note, status, created_at, seen_at, job)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'waiting', ?8, ?8, ?9)",
                params![machine, i.worker_id, i.task_id, i.kind, i.min, i.max, i.note, now, i.job],
            )?;
            let id = tx.last_insert_rowid();
            settle(&tx, &machine, now)?;
            let out = told(&tx, id)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// One reservation as it stands now ( a waiting one is granted here if it has come to fit ).
    pub fn cpu_reservation(&self, id: i64) -> Result<CpuReservation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let machine = one(&tx, id)?.machine;
            settle(&tx, &machine, now_ms())?;
            let out = one(&tx, id)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Give CPUs back ( or stop waiting ). Only the seat that holds them may; releasing twice is no error.
    pub fn release_cpus(&self, id: i64, worker_id: &str) -> Result<CpuReservation> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let r = one(&tx, id)?;
            if r.worker_id != worker_id {
                bail!(
                    "CPU reservation {} is {}'s, not {}'s",
                    id,
                    r.worker_id,
                    worker_id
                );
            }
            end(&tx, id, "released", now)?;
            settle(&tx, &r.machine, now)?;
            let out = one(&tx, id)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// The holder's answer to "are you still using them?": yes. Its idle time starts again.
    pub fn keep_cpus(&self, id: i64, worker_id: &str) -> Result<CpuReservation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let r = one(&tx, id)?;
            if r.worker_id != worker_id {
                bail!(
                    "CPU reservation {} is {}'s, not {}'s",
                    id,
                    r.worker_id,
                    worker_id
                );
            }
            if r.status != "held" {
                bail!("CPU reservation {} is {}: reserve again", id, r.status);
            }
            tx.execute(
                "UPDATE cpu_reservations SET idle_since = NULL, asked_at = NULL WHERE id = ?1",
                params![id],
            )?;
            let out = one(&tx, id)?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// Everything held or waiting, oldest first, each machine settled first.
    pub fn open_cpu_reservations(&self, machine: Option<&str>) -> Result<Vec<CpuReservation>> {
        let now = now_ms();
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let machine = machine
                .map(|m| resolve_machine_in_tx(&tx, m, "machine"))
                .transpose()?;
            let names: BTreeSet<String> = open_rows(&tx, machine.as_deref())?
                .into_iter()
                .map(|r| r.machine)
                .collect();
            for m in &names {
                settle(&tx, m, now)?;
            }
            let out = open_rows(&tx, machine.as_deref())?;
            tx.commit()?;
            Ok(out)
        })
    }

    /// A word from the reservation's `tg-cpus`: it is alive, and its command uses `busy` CPUs' worth ( None while it
    /// waits, or when it cannot tell ). Returns the reservation as it now stands and what to do about idleness.
    pub fn poll_cpus(
        &self,
        id: i64,
        worker_id: &str,
        busy: Option<f64>,
        now: i64,
    ) -> Result<(CpuReservation, IdleStep)> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut r = one(&tx, id)?;
            if r.worker_id != worker_id {
                bail!("CPU reservation {} is {}'s, not {}'s", id, r.worker_id, worker_id);
            }
            if r.status != "ended" {
                tx.execute(
                    "UPDATE cpu_reservations SET seen_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
            }
            settle(&tx, &r.machine, now)?; // whoever else is silent by now holds nothing
            if r.status == "ended" && r.end_reason.as_deref() == Some(SILENT) {
                // It was not dead, only unheard: it has its CPUs again if no one else got one, or its place.
                // ( Sharing them with one other, where either came by them so, is no taking. )
                let open = open_rows(&tx, Some(&r.machine))?;
                let taken = r.cpus.iter().any(|c| {
                    let on: Vec<_> = open.iter().filter(|o| o.cpus.contains(c)).collect();
                    let sharers = r.kind == "any"
                        && on.len() == 1
                        && on[0].kind == "any"
                        && (r.shared || on[0].shared);
                    !on.is_empty() && !sharers
                });
                if !taken {
                    tx.execute(
                        "UPDATE cpu_reservations SET status = ?2, end_reason = NULL, ended_at = NULL WHERE id = ?1",
                        params![id, if r.cpus.is_empty() && r.kind != "background" { "waiting" } else { "held" }],
                    )?;
                }
            }
            tx.execute(
                "UPDATE cpu_reservations SET seen_at = ?2 WHERE id = ?1 AND status != 'ended'",
                params![id, now],
            )?;
            settle(&tx, &r.machine, now)?;
            r = one(&tx, id)?;
            let mut step = IdleStep::Nothing;
            if let (Some(busy), "held") = (busy, r.status.as_str()) {
                tx.execute(
                    "UPDATE cpu_reservations SET recent_use = ?2 WHERE id = ?1",
                    params![id, with_sample(&r.recent, now, busy)?],
                )?;
                let idle = busy < r.cpus.len() as f64 * 0.1;
                let since = idle.then(|| r.idle_since.unwrap_or(now));
                let wanted = open_rows(&tx, Some(&r.machine))?
                    .iter()
                    .any(|o| o.status == "waiting");
                let mut asked = if idle && wanted { r.asked_at } else { None };
                if let Some(a) = asked {
                    if now - a >= ANSWER_MS {
                        end(&tx, id, "reclaimed: idle, no answer", now)?;
                        settle(&tx, &r.machine, now)?;
                        step = IdleStep::Reclaimed;
                    }
                } else if wanted && since.is_some_and(|s| now - s >= IDLE_MS) {
                    asked = Some(now);
                    step = IdleStep::Ask;
                }
                tx.execute(
                    "UPDATE cpu_reservations SET idle_since = ?2, asked_at = ?3 WHERE id = ?1",
                    params![id, since, asked],
                )?;
            }
            r = told(&tx, id)?;
            tx.commit()?;
            Ok((r, step))
        })
    }

    /// What a machine says of itself ( load, memory, disks ): the latest replaces the one before.
    /// Of `cpu_percent` the last two minutes are kept: CPUs are shared by them.
    pub fn set_machine_stats(
        &self,
        machine: &str,
        stats: &serde_json::Value,
        now: i64,
    ) -> Result<()> {
        let text = stats.to_string();
        if !stats.is_object() || text.len() > 16 * 1024 {
            bail!("stats is a JSON object of at most 16 KB");
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let machine = resolve_machine_in_tx(&tx, machine, "machine")?;
            let last: Option<(String, String, i64)> = tx
                .query_row(
                    "SELECT recent_cpu, stats, at FROM machine_stats WHERE machine = ?1",
                    params![machine],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (mut recent, before, before_at) =
                last.unwrap_or_else(|| ("[]".into(), "{}".into(), now));
            let old: serde_json::Value = serde_json::from_str(&before).unwrap_or_default();
            let mut kept = with_temperature(stats, &before, now);
            if !kept["throttled_ms"].is_number() && old["throttled_ms"].is_number() {
                kept["throttled_ms"] = old["throttled_ms"].clone(); // an older tg-cpus does not send it
            }
            let text = kept.to_string();
            tx.execute(
                "INSERT INTO machine_history (machine, at, temp_c, cpu_percent, slowed_ms) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(machine, at) DO UPDATE SET
                     temp_c = MAX(COALESCE(temp_c, excluded.temp_c), COALESCE(excluded.temp_c, temp_c)),
                     cpu_percent = COALESCE(excluded.cpu_percent, cpu_percent),
                     slowed_ms = slowed_ms + excluded.slowed_ms",
                params![
                    machine,
                    now - now.rem_euclid(60_000),
                    stats["temp_c"].as_f64(),
                    stats["cpu_percent"].as_f64(),
                    slowed_ms(stats, &old, before_at, now)
                ],
            )?;
            tx.execute(
                "DELETE FROM machine_history WHERE machine = ?1 AND at < ?2",
                params![machine, now - HISTORY_KEPT_MS],
            )?;
            if let Some(p) = stats["cpu_percent"].as_f64() {
                recent = with_sample(&serde_json::from_str(&recent).unwrap_or_default(), now, p)?;
            }
            tx.execute(
                "INSERT INTO machine_stats (machine, stats, at, recent_cpu) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(machine) DO UPDATE SET stats = ?2, at = ?3, recent_cpu = ?4",
                params![machine, text, now, recent],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Each machine's history since `since`, in stretches of `step` ms; a stretch with nothing sent is left out.
    pub fn machine_history(
        &self,
        since: i64,
        step: i64,
    ) -> Result<std::collections::BTreeMap<String, Vec<HistoryPoint>>> {
        let step = step.max(60_000);
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT machine, at / ?2 * ?2 AS t, MAX(temp_c), AVG(cpu_percent), SUM(slowed_ms) / 1000.0
                 FROM machine_history WHERE at >= ?1 GROUP BY machine, t ORDER BY machine, t",
            )?;
            let rows = stmt.query_map(params![since, step], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
                ))
            })?;
            let mut out = std::collections::BTreeMap::<String, Vec<HistoryPoint>>::new();
            for row in rows {
                let (machine, point) = row?;
                out.entry(machine).or_default().push(point);
            }
            Ok(out)
        })
    }

    /// The Machines page: each machine in use with its CPUs, its last stats, and who holds or waits for its CPUs.
    /// `here`, the server's own machine by name or alias, comes first; the others by name.
    pub fn machines_overview(&self, here: Option<&str>) -> Result<Vec<MachineOverview>> {
        let mut out: Vec<MachineOverview> = self
            .list_machines(false)?
            .into_iter()
            .map(|m| MachineOverview {
                name: m.name,
                aliases: m.aliases,
                note: m.note,
                ..Default::default()
            })
            .collect();
        if let Some(here) = here {
            // A stable sort: false before true.
            out.sort_by_key(|m| {
                !(m.name.eq_ignore_ascii_case(here)
                    || m.aliases.iter().any(|a| a.eq_ignore_ascii_case(here)))
            });
        }
        let open = self.open_cpu_reservations(None)?;
        self.with_conn(|conn| {
            for m in &mut out {
                m.layout = layout_of(conn, &m.name)?;
                let stats: Option<(String, i64)> = conn
                    .query_row(
                        "SELECT stats, at FROM machine_stats WHERE machine = ?1",
                        params![m.name],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((text, at)) = stats {
                    m.stats = serde_json::from_str(&text).ok();
                    m.stats_at = Some(at);
                }
                for r in open.iter().filter(|r| r.machine == m.name) {
                    let task_title = match &r.task_id {
                        Some(t) => conn
                            .query_row("SELECT title FROM tasks WHERE id = ?1", params![t], |r| {
                                r.get(0)
                            })
                            .optional()?,
                        None => None,
                    };
                    m.reservations.push(NamedReservation {
                        reservation: r.clone(),
                        task_title,
                    });
                }
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// At the server's start: no `tg-cpus` could be heard while it was down, so none is silent yet.
    pub fn hear_cpus_afresh(&self) -> Result<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE cpu_reservations SET seen_at = ?1 WHERE status != 'ended'",
                params![now_ms()],
            )?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Database {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|c| {
            c.execute(
                "INSERT INTO machines (name, created_at, updated_at) VALUES ('box', 0, 0)",
                [],
            )?;
            for w in ["a", "b", "c"] {
                c.execute(
                    "INSERT INTO workers (id, registered_at, last_heartbeat) VALUES (?1, 0, 0)",
                    params![w],
                )?;
            }
            Ok(())
        })
        .unwrap();
        // 8 performance cores of two threads ( 0-15 ), 16 efficiency CPUs ( 16-31 ), as VENGEANCE.
        db.set_cpu_layout(&CpuLayout {
            machine: "box".into(),
            p_cores: (0..8).map(|c| vec![2 * c, 2 * c + 1]).collect(),
            e_cpus: (16..32).collect(),
            can_pin: true,
        })
        .unwrap();
        db
    }

    fn ask(db: &Database, who: &str, kind: &str, min: u32, max: u32) -> CpuReservation {
        db.reserve_cpus(&ReserveInput {
            machine: "box".into(),
            worker_id: who.into(),
            kind: kind.into(),
            min,
            max,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn a_temperature_stands_for_a_while() {
        let json = |v: &serde_json::Value| (v["temp_c"].as_f64(), v["temp_at"].as_i64());
        let hot = with_temperature(&serde_json::json!({ "temp_c": 71.3 }), "{}", 1000);
        assert_eq!(json(&hot), (Some(71.3), Some(1000)));
        let none = serde_json::json!({ "cpu_percent": 5.0 });
        let next = with_temperature(&none, &hot.to_string(), 61_000);
        assert_eq!(json(&next), (Some(71.3), Some(1000)));
        let late = with_temperature(&none, &next.to_string(), 200_000);
        assert_eq!(json(&late), (None, None));
    }

    #[test]
    fn a_machines_history_is_kept_by_the_minute() {
        let db = setup();
        let m = 60_000;
        let t0 = 30_000_000 * m;
        let send = |at: i64, stats| db.set_machine_stats("box", &stats, at).unwrap();
        send(
            t0,
            serde_json::json!({"temp_c": 80.0, "cpu_percent": 10.0, "throttled_ms": 5000}),
        );
        send(
            t0 + 30_000,
            serde_json::json!({"temp_c": 90.0, "throttled_ms": 7000}),
        );
        send(t0 + 40_000, serde_json::json!({"cpu_percent": 30.0})); // an older tg-cpus: no heat, no count
        send(
            t0 + m,
            serde_json::json!({"temp_c": 85.0, "cpu_percent": 50.0, "throttled_ms": 7500}),
        );
        send(
            t0 + 5 * m,
            serde_json::json!({"temp_c": 60.0, "throttled_ms": 1000}),
        ); // restarted
        let by = |step| db.machine_history(t0, step).unwrap().remove("box").unwrap();
        assert_eq!(
            by(m),
            [
                (t0, Some(90.0), Some(30.0), 2.0), // what was counted before the first stats is not ours
                (t0 + m, Some(85.0), Some(50.0), 0.5),
                (t0 + 5 * m, Some(60.0), None, 1.0),
            ]
        );
        assert_eq!(by(5 * m)[0], (t0, Some(90.0), Some(40.0), 2.5));
        // Only a limit is told, as on Windows; and what is over 30 days old goes.
        let late = t0 + 31 * 24 * 60 * m;
        send(late, serde_json::json!({"heat_limit": 60}));
        send(late + 30_000, serde_json::json!({"heat_limit": 60}));
        assert_eq!(by(m), [(late, None, None, 90.0)]);
    }

    #[test]
    fn the_machines_page_shows_the_last_stats_and_names_each_holder() {
        let db = setup();
        db.with_conn(|c| {
            c.execute(
                "INSERT INTO tasks (id, title, status, created_at, updated_at) VALUES ('T1', 'Build it', 'working', 0, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let ask_as = |who: &str, task: Option<&str>, job| {
            db.reserve_cpus(&ReserveInput {
                machine: "box".into(),
                worker_id: who.into(),
                task_id: task.map(Into::into),
                kind: "any".into(),
                min: 1,
                max: 1,
                job,
                ..Default::default()
            })
            .unwrap()
        };
        ask_as("a", Some("T1"), false);
        ask_as("pente-daily", None, true);
        assert!(db.machines_overview(None).unwrap()[0].stats.is_none());
        db.set_machine_stats("box", &serde_json::json!({"load": [9.0]}), now_ms())
            .unwrap();
        db.set_machine_stats("BOX", &serde_json::json!({"load": [1.5]}), now_ms())
            .unwrap();
        let all = db.machines_overview(None).unwrap();
        assert_eq!(all.len(), 1);
        let m = serde_json::to_value(&all[0]).unwrap();
        assert_eq!(m["stats"]["load"][0], 1.5);
        assert!(m["stats_at"].is_i64());
        assert_eq!(m["layout"]["p_cores"].as_array().unwrap().len(), 8);
        assert_eq!(m["reservations"][0]["task_id"], "T1");
        assert_eq!(m["reservations"][0]["task_title"], "Build it");
        assert_eq!(m["reservations"][1]["worker_id"], "pente-daily");
        assert_eq!(m["reservations"][1]["job"], true);
        assert!(m["reservations"][1].get("task_title").is_none());

        db.with_conn(|c| {
            c.execute(
                "INSERT INTO machines (name, aliases, created_at, updated_at)
                 VALUES ('attic', '[]', 0, 0), ('zed', '[\"zed-linux\"]', 0, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let names = |here| -> Vec<String> {
            let all = db.machines_overview(here).unwrap();
            all.into_iter().map(|m| m.name).collect()
        };
        assert_eq!(names(None), ["attic", "box", "zed"]);
        assert_eq!(names(Some("Zed-Linux")), ["zed", "attic", "box"]);

        assert!(
            db.set_machine_stats("nowhere", &serde_json::json!({}), now_ms())
                .is_err()
        );
        assert!(
            db.set_machine_stats("box", &serde_json::json!([1]), now_ms())
                .is_err()
        );
    }

    /// Two and a half minutes of half-minute polls, ending at the returned time.
    fn polls(
        db: &Database,
        uses: &[(&CpuReservation, f64)],
        percent: f64,
        free_memory: f64,
    ) -> i64 {
        let start = now_ms();
        let mut t = start;
        for k in 0..6 {
            t = start + k * 30_000;
            for (r, busy) in uses {
                db.poll_cpus(r.id, &r.worker_id, Some(*busy), t).unwrap();
            }
            let stats = serde_json::json!({"cpu_percent": percent,
                "memory": {"total": 100.0, "available": free_memory}});
            db.set_machine_stats("box", &stats, t).unwrap();
        }
        t
    }

    #[test]
    fn idle_reserved_cpus_are_shared_with_one_who_would_wait() {
        let db = setup();
        let a = ask(&db, "a", "any", 20, 20); // 16-31 and four performance threads
        let b = ask(&db, "b", "any", 12, 12);
        let c = ask(&db, "c", "any", 4, 16);
        assert_eq!(
            (a.cpus.len(), b.cpus.len(), c.status.as_str()),
            (20, 12, "waiting")
        );
        // a uses 3.5 of 20, b all of its 12; the machine leaves 40 % idle: 12 CPUs.
        let t = polls(&db, &[(&a, 3.5), (&b, 12.0)], 60.0, 50.0);
        let (c, _) = db.poll_cpus(c.id, "c", None, t).unwrap();
        assert_eq!((c.status.as_str(), c.shared), ("held", true));
        assert_eq!(c.cpus, (16..28).collect::<Vec<u32>>());
        // a holds what it held, and the next one waits a minute, then finds only what is not promised twice.
        assert_eq!(db.cpu_reservation(a.id).unwrap().cpus, a.cpus);
        let d = ask(&db, "b", "any", 5, 8);
        assert_eq!(
            db.poll_cpus(d.id, "b", None, t + 1).unwrap().0.status,
            "waiting"
        );
    }

    #[test]
    fn nothing_is_shared_that_is_used_or_untold_or_short_of_memory() {
        for (use_a, percent, memory, told) in [
            (31.0, 10.0, 50.0, true), // the holder uses them
            (1.0, 95.0, 50.0, true),  // others use the machine, unreserved
            (1.0, 10.0, 20.0, true),  // too little memory
            (1.0, 10.0, 50.0, false), // the holder is too new to tell
        ] {
            let db = setup();
            let a = ask(&db, "a", "any", 32, 32);
            let c = ask(&db, "c", "any", 4, 8);
            let uses = [(&a, use_a)];
            let t = polls(&db, if told { &uses } else { &[] }, percent, memory);
            if !told {
                db.poll_cpus(a.id, "a", Some(use_a), t).unwrap();
            }
            let (c, _) = db.poll_cpus(c.id, "c", None, t).unwrap();
            assert_eq!(c.status, "waiting", "{use_a} {percent} {memory} {told}");
        }
    }

    #[test]
    fn timing_cores_are_never_shared_and_one_who_waits_for_them_stops_sharing() {
        let db = setup();
        let p = ask(&db, "a", "timing", 8, 8);
        let e = ask(&db, "b", "any", 16, 16);
        let c = ask(&db, "c", "any", 4, 32);
        let t = polls(&db, &[(&p, 1.0), (&e, 0.0)], 5.0, 50.0);
        let (c, _) = db.poll_cpus(c.id, "c", None, t).unwrap();
        assert!(c.shared && c.cpus.iter().all(|x| *x >= 16), "{:?}", c.cpus);

        let db = setup();
        let a = ask(&db, "a", "any", 32, 32);
        let c = ask(&db, "c", "any", 4, 8);
        let b = ask(&db, "b", "timing", 1, 1);
        let t = polls(&db, &[(&a, 1.0), (&b, 0.0)], 5.0, 50.0);
        assert_eq!(
            db.poll_cpus(c.id, "c", None, t).unwrap().0.status,
            "waiting"
        );
    }

    #[test]
    fn a_background_job_holds_nothing_stays_off_timing_cores_and_counts_as_idle() {
        let db = setup();
        let g = db
            .reserve_cpus(&ReserveInput {
                machine: "box".into(),
                worker_id: "showcase".into(),
                kind: "background".into(),
                min: 1,
                max: 32,
                job: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!((g.status.as_str(), g.cpus.len()), ("held", 0));
        let a = ask(&db, "a", "any", 32, 32);
        assert_eq!(a.cpus.len(), 32);
        let c = ask(&db, "c", "any", 4, 8);
        // The machine is full, but 28 of its 32 are the background job's.
        let t = polls(&db, &[(&g, 28.0), (&a, 2.0)], 100.0, 50.0);
        let (c, _) = db.poll_cpus(c.id, "c", None, t).unwrap();
        assert_eq!((c.shared, c.cpus.len()), (true, 8));

        for (id, who) in [(a.id, "a"), (c.id, "c")] {
            db.release_cpus(id, who).unwrap();
        }
        let p = ask(&db, "a", "timing", 2, 2);
        db.poll_cpus(p.id, "a", None, t).unwrap();
        let (g, step) = db.poll_cpus(g.id, "showcase", Some(0.0), t).unwrap();
        assert_eq!((g.avoid, step), (p.cpus, IdleStep::Nothing));
    }

    #[test]
    fn any_takes_efficiency_cpus_first_then_performance_ones() {
        let db = setup();
        assert_eq!(
            ask(&db, "a", "any", 4, 12).cpus,
            (16..28).collect::<Vec<_>>()
        );
        assert_eq!(
            ask(&db, "b", "any", 4, 6).cpus,
            vec![14, 15, 28, 29, 30, 31]
        );
    }

    #[test]
    fn performance_cores_come_whole_and_as_many_as_are_free_in_the_range() {
        let db = setup();
        assert_eq!(
            ask(&db, "a", "timing", 4, 6).cpus,
            (0..12).collect::<Vec<_>>()
        );
        assert_eq!(ask(&db, "b", "p", 1, 4).cpus, vec![12, 13, 14, 15]);
    }

    #[test]
    fn a_wait_for_performance_cores_lets_efficiency_work_pass_but_not_onto_them() {
        let db = setup();
        let held = ask(&db, "a", "p", 5, 5);
        let waits = ask(&db, "b", "timing", 6, 6);
        assert_eq!(waits.status, "waiting");
        assert_eq!(
            ask(&db, "c", "any", 4, 32).cpus,
            (16..32).collect::<Vec<_>>()
        );
        assert_eq!(
            ask(&db, "c", "any", 1, 2).status,
            "waiting",
            "the last cores are kept for b"
        );
        db.release_cpus(held.id, "a").unwrap();
        assert_eq!(db.cpu_reservation(waits.id).unwrap().cpus.len(), 12);
    }

    #[test]
    fn a_waiting_any_request_is_not_overtaken() {
        let db = setup();
        let big = ask(&db, "a", "any", 30, 30);
        let b = ask(&db, "b", "any", 8, 8);
        let c = ask(&db, "c", "any", 1, 1);
        assert_eq!(
            (b.status.as_str(), c.status.as_str()),
            ("waiting", "waiting")
        );
        db.release_cpus(big.id, "a").unwrap();
        assert_eq!(db.cpu_reservation(b.id).unwrap().status, "held");
        assert_eq!(db.cpu_reservation(c.id).unwrap().status, "held");
    }

    #[test]
    fn a_hold_ends_with_its_seat_and_with_its_task() {
        let db = setup();
        db.with_conn(|c| {
            c.execute(
                "INSERT INTO tasks (id, title, status, created_at, updated_at) VALUES ('t', 't', 'working', 0, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let gone = ask(&db, "a", "any", 2, 2);
        let tied = db
            .reserve_cpus(&ReserveInput {
                machine: "box".into(),
                worker_id: "b".into(),
                task_id: Some("t".into()),
                kind: "any".into(),
                min: 2,
                max: 2,
                note: None,
                job: false,
            })
            .unwrap();
        db.with_conn(|c| {
            c.execute("DELETE FROM workers WHERE id = 'a'", [])?;
            c.execute("UPDATE tasks SET status = 'testing' WHERE id = 't'", [])?;
            Ok(())
        })
        .unwrap();
        assert!(db.open_cpu_reservations(None).unwrap().is_empty());
        let why = |id| db.cpu_reservation(id).unwrap().end_reason.unwrap();
        assert_eq!(why(gone.id), "seat gone");
        assert_eq!(why(tied.id), "task no longer working");
    }

    #[test]
    fn an_idle_holder_is_asked_then_loses_them_only_when_someone_waits_and_it_stays_idle() {
        let db = setup();
        let h = ask(&db, "a", "p", 8, 8);
        let t0 = now_ms();
        let waiter = std::cell::Cell::new(None);
        // Every half minute, as tg-cpus does; returns the minutes ( from t0 ) at which something happened.
        let run = |from: i64, to: i64, busy: f64| -> Vec<(f64, IdleStep)> {
            (from * 2..to * 2)
                .filter_map(|k| {
                    let now = t0 + k * 30_000;
                    if let Some(w) = waiter.get() {
                        db.poll_cpus(w, "b", None, now).unwrap();
                    }
                    let (_, s) = db.poll_cpus(h.id, "a", Some(busy), now).unwrap();
                    (s != IdleStep::Nothing).then_some((k as f64 / 2.0, s))
                })
                .collect()
        };
        assert_eq!(run(0, 20, 0.1), vec![], "no one waits");
        waiter.set(Some(ask(&db, "b", "p", 1, 1).id));
        assert_eq!(run(20, 22, 0.1), vec![(20.0, IdleStep::Ask)]);
        assert_eq!(run(22, 24, 9.0), vec![], "busy at the check: it keeps them");
        assert_eq!(
            run(24, 31, 0.1),
            vec![(30.0, IdleStep::Ask)],
            "six minutes again"
        );
        db.keep_cpus(h.id, "a").unwrap();
        assert_eq!(
            run(31, 41, 0.1),
            vec![(37.0, IdleStep::Ask), (40.0, IdleStep::Reclaimed)],
            "an answer starts it again; then six and three"
        );
        let w = waiter.get().unwrap();
        assert_eq!(
            db.poll_cpus(w, "b", None, t0 + 41 * 60_000)
                .unwrap()
                .0
                .status,
            "held"
        );
    }

    #[test]
    fn a_silent_one_is_taken_for_dead_and_gets_its_cpus_back_only_if_they_are_free() {
        let db = setup();
        let t0 = now_ms();
        let h = ask(&db, "a", "p", 8, 8);
        let w = ask(&db, "b", "p", 8, 8);
        let at = |id, who: &str, s: i64| db.poll_cpus(id, who, None, t0 + s * 1000).unwrap().0;
        assert_eq!(at(w.id, "b", 110).status, "waiting");
        assert_eq!(
            at(w.id, "b", 125).status,
            "held",
            "a said nothing for two minutes"
        );
        let late = at(h.id, "a", 130);
        assert_eq!(
            (late.status.as_str(), late.end_reason.as_deref()),
            ("ended", Some("silent"))
        );
        // b falls silent, and no one took its CPUs: it has them again.
        assert_eq!(
            at(h.id, "a", 400).status,
            "held",
            "b is silent too by now, so a's are free"
        );
        assert_eq!(at(w.id, "b", 410).status, "ended");
    }

    #[test]
    fn a_server_restart_ends_nothing() {
        let db = setup();
        let h = ask(&db, "a", "p", 8, 8);
        db.with_conn(|c| Ok(c.execute("UPDATE cpu_reservations SET seen_at = 0", [])?))
            .unwrap();
        db.hear_cpus_afresh().unwrap();
        assert_eq!(db.cpu_reservation(h.id).unwrap().status, "held");
    }

    #[test]
    fn only_the_seat_that_holds_them_may_speak_for_them() {
        let db = setup();
        let h = ask(&db, "a", "any", 1, 1);
        assert!(db.release_cpus(h.id, "b").is_err());
        assert!(db.poll_cpus(h.id, "b", None, now_ms()).is_err());
        assert!(db.keep_cpus(h.id, "b").is_err());
        db.release_cpus(h.id, "a").unwrap();
        assert_eq!(db.release_cpus(h.id, "a").unwrap().status, "ended");
    }

    #[test]
    fn a_job_that_is_no_seat_reserves_under_its_own_name_and_is_taken_back_unasked() {
        let db = setup();
        let job = |name: &str| {
            db.reserve_cpus(&ReserveInput {
                machine: "box".into(),
                worker_id: name.into(),
                kind: "p".into(),
                min: 8,
                max: 8,
                job: true,
                ..Default::default()
            })
        };
        assert!(job("a").is_err(), "a seat's name is not a job's");
        let j = job("nightly").unwrap();
        assert_eq!((j.status.as_str(), j.job), ("held", true));
        assert_eq!(
            db.open_cpu_reservations(None).unwrap().len(),
            1,
            "no seat to end with"
        );
        let w = ask(&db, "b", "p", 1, 1);
        let t0 = now_ms();
        let steps: Vec<IdleStep> = (0..20)
            .map(|k| {
                let now = t0 + k * 30_000;
                db.poll_cpus(w.id, "b", None, now).unwrap();
                db.poll_cpus(j.id, "nightly", Some(0.0), now).unwrap().1
            })
            .filter(|s| *s != IdleStep::Nothing)
            .collect();
        assert_eq!(steps, vec![IdleStep::Ask, IdleStep::Reclaimed]);
    }

    #[test]
    fn what_can_never_be_granted_is_refused() {
        let db = setup();
        let r = |kind: &str, min, max, who: &str| {
            db.reserve_cpus(&ReserveInput {
                machine: "box".into(),
                worker_id: who.into(),
                kind: kind.into(),
                min,
                max,
                ..Default::default()
            })
        };
        assert!(r("p", 9, 9, "a").is_err());
        assert!(r("any", 33, 40, "a").is_err());
        assert!(r("any", 4, 2, "a").is_err());
        assert!(r("fast", 1, 1, "a").is_err());
        assert!(r("any", 1, 1, "nobody").is_err());
    }
}

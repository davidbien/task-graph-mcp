//! A machine's heat ( David, 2026-12-25: one stands where nobody is near it ): the machines of TG_HEAT_ALERT,
//! "machine=85,machine2=99" in degrees C, each with its own maximum, are watched. The coordinators of the seats at work on
//! one are told when it stays that hot or is slowed for heat, for they can act at once ( David, 2026-12-31 ), and when it
//! is in use and sends no temperature. The owner's phone is told only when no coordinator could be.
//! TG_STATS_COMMANDS, "ssh name=command;name2=command2", has the server ask machines for their stats
//! once a minute ( `tg-cpus stats` there ), as they send them by themselves only while a `tg-cpus` command runs.

use crate::db::Database;
use anyhow::Result;
use std::collections::{BTreeMap, HashMap};

/// How long a machine must stay hot before it is told ( two readings a minute apart ), how often it is told again while it
/// stays so, and how far it must cool before it counts as a new time.
const HOT_FOR_MS: i64 = 45_000;
const AGAIN_MS: i64 = 10 * 60_000;
const COOLED_BY: f64 = 8.0;
/// A machine in use with no temperature for so long is told of.
const SILENT_MS: i64 = 6 * 60_000;

#[derive(Debug, Default)]
struct State {
    hot_since: Option<i64>,
    told_at: Option<i64>,
    told_silent: bool,
}

#[derive(Debug)]
pub struct HeatWatch {
    limits: HashMap<String, f64>,
    states: HashMap<String, State>,
}

/// One spelling of a machine's name: Windows gives nucbox_k12 for nucbox-k12.
fn plain(machine: &str) -> String {
    machine.trim().to_lowercase().replace('_', "-")
}

impl HeatWatch {
    pub fn new(limits: &str) -> Self {
        let limits = limits
            .split(',')
            .filter_map(|p| p.split_once('='))
            .filter_map(|(m, t)| Some((plain(m), t.trim().parse().ok()?)))
            .collect();
        Self {
            limits,
            states: HashMap::new(),
        }
    }

    pub fn machines(&self) -> Vec<String> {
        self.limits.keys().cloned().collect()
    }

    /// Take a machine's stats; what to tell, when it stays too hot, and again every 10 minutes while it does.
    pub fn take(&mut self, machine: &str, stats: &serde_json::Value, now: i64) -> Option<String> {
        let machine = plain(machine);
        let limit = *self.limits.get(&machine)?;
        let temp = stats["temp_c"].as_f64()?;
        let speed = stats["heat_limit"].as_f64().filter(|l| *l < 100.0);
        let s = self.states.entry(machine.clone()).or_default();
        if temp < limit && speed.is_none() {
            s.hot_since = None;
            if temp <= limit - COOLED_BY {
                s.told_at = None;
            }
            return None;
        }
        let since = *s.hot_since.get_or_insert(now);
        if now - since < HOT_FOR_MS || s.told_at.is_some_and(|at| now - at < AGAIN_MS) {
            return None;
        }
        let still = if s.told_at.is_some() { "STILL " } else { "" };
        s.told_at = Some(now);
        let slowed = speed.map(|l| format!(", slowed to {l:.0}% for heat"));
        Some(format!(
            "{machine} is {still}TOO HOT: {temp:.0} \u{b0}C{}; its maximum is {limit:.0}. Act now: stop or pause what runs there, and start \
             nothing on it until it is under {:.0}.",
            slowed.unwrap_or_default(),
            limit - COOLED_BY
        ))
    }

    /// What to tell of a machine which is in use and whose last temperature is of `last`: once, until it sends one again
    /// or nobody uses it.
    pub fn silent(
        &mut self,
        machine: &str,
        last: Option<i64>,
        in_use: bool,
        now: i64,
    ) -> Option<String> {
        let s = self.states.entry(plain(machine)).or_default();
        if !in_use || last.is_some_and(|at| now - at < SILENT_MS) {
            s.told_silent = false;
            return None;
        }
        if std::mem::replace(&mut s.told_silent, true) {
            return None;
        }
        let since = last.map_or("has never sent its temperature".into(), |at| {
            format!(
                "has sent no temperature for {} minutes",
                (now - at) / 60_000
            )
        });
        Some(format!(
            "{machine} {since}, and it is in use: nobody sees how hot it gets. Look whether it answers over ssh; until its temperature is \
             back, start nothing heavy there."
        ))
    }
}

/// Who is at work on a machine: each connected seat with a tree there or CPUs held by `tg-cpus`, and what.
pub fn holders(db: &Database, machine: &str) -> Result<BTreeMap<String, Vec<String>>> {
    db.with_conn(|c| {
        let mut stmt = c.prepare(
            "SELECT w.id, t.machine, t.path FROM worktrees t JOIN workers w ON w.id = t.active_worker_id WHERE t.retired = 0
             UNION ALL
             SELECT w.id, r.machine, json_array_length(r.cpus) || ' CPUs' || COALESCE(': ' || r.note, '')
             FROM cpu_reservations r JOIN workers w ON w.id = r.worker_id WHERE r.status = 'held'",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in rows {
            let (seat, on, what) = row?;
            if plain(&on) == plain(machine) {
                out.entry(seat).or_default().push(what);
            }
        }
        Ok(out)
    })
}

/// When a machine last sent a temperature.
pub fn last_temperature(db: &Database, machine: &str) -> Result<Option<i64>> {
    db.with_conn(|c| {
        Ok(c.query_row(
            "SELECT MAX(at) FROM machine_history WHERE REPLACE(LOWER(machine), '_', '-') = ?1 AND temp_c IS NOT NULL",
            [plain(machine)],
            |r| r.get(0),
        )?)
    })
}

/// Tell the coordinators of the seats at work on `machine`. Gives whom it told: nobody, and the caller tells the phone.
pub fn tell(db: &Database, machine: &str, text: &str) -> Result<Vec<String>> {
    let on = holders(db, machine)?;
    let mut to: Vec<String> = on
        .keys()
        .map(|s| format!("coordinators:{}", crate::remote_links::seat_project(s)))
        .collect();
    to.dedup();
    if to.is_empty() {
        return Ok(Vec::new());
    }
    let who: Vec<String> = on
        .iter()
        .map(|(s, w)| format!("{s} ( {} )", w.join("; ")))
        .collect();
    let text = format!("{text} On it: {}.", who.join(", "));
    let told = db.post_notice(&to, &[], "heat-watch", &text)?;
    Ok(told.into_iter().map(|(_, seat)| seat).collect())
}

/// TG_STATS_COMMANDS: ( ssh name or `local`, command ).
pub fn stats_commands(raw: &str) -> Vec<(String, String)> {
    raw.split(';')
        .filter_map(|p| p.split_once('='))
        .map(|(h, c)| (h.trim().to_string(), c.trim().to_string()))
        .filter(|(h, c)| !h.is_empty() && !h.starts_with('-') && !c.is_empty())
        .collect()
}

/// Have a machine send its stats. False when it did not. The host `local` is this machine: no ssh.
pub fn ask_for_stats(host: &str, command: &str) -> bool {
    if host == "local" {
        return std::process::Command::new("sh")
            .args(["-c", command])
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
    }
    std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=8"])
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
        .args([host, command])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn it_is_told_when_a_machine_stays_hot_and_again_while_it_does() {
        let mut w = HeatWatch::new("nucbox-k12=85,vengeance-linux=99");
        let mut at = |m: &str, t: f64, limit: i64, min: i64| {
            w.take(
                m,
                &json!({ "temp_c": t, "heat_limit": limit }),
                min * 60_000,
            )
        };
        assert_eq!(at("nucbox_k12", 90.0, 100, 0), None); // a moment is nothing
        assert_eq!(at("nucbox_k12", 70.0, 100, 1), None);
        assert_eq!(at("nucbox_k12", 85.0, 100, 2), None);
        let told = at("nucbox_k12", 91.0, 100, 3).unwrap();
        assert!(
            told.starts_with("nucbox-k12 is TOO HOT: 91 \u{b0}C; its maximum is 85."),
            "{told}"
        );
        assert!(told.ends_with("until it is under 77."), "{told}");
        assert_eq!(at("nucbox_k12", 92.0, 100, 4), None);
        assert!(
            at("nucbox_k12", 92.0, 100, 13)
                .unwrap()
                .contains("STILL TOO HOT")
        );
        assert_eq!(at("nucbox_k12", 81.0, 100, 14), None); // not yet cooled
        assert_eq!(at("nucbox_k12", 90.0, 100, 15), None);
        assert_eq!(at("nucbox_k12", 90.0, 100, 16), None);
        assert_eq!(at("nucbox_k12", 60.0, 100, 17), None); // cooled: a new time
        assert_eq!(at("nucbox_k12", 80.0, 70, 18), None);
        assert!(
            at("nucbox_k12", 80.0, 70, 19)
                .unwrap()
                .contains("slowed to 70%")
        );
        for min in 0..30 {
            assert_eq!(at("vengeance-linux", 98.0, 100, min), None); // its own maximum
            assert_eq!(at("other", 120.0, 100, min), None);
        }
    }

    #[test]
    fn a_machine_in_use_without_a_temperature_is_told_once() {
        let mut w = HeatWatch::new("box=85");
        let mut at = |last, used, min: i64| w.silent("box", last, used, min * 60_000);
        assert_eq!(at(Some(0), true, 5), None);
        assert_eq!(at(Some(0), false, 7), None);
        assert!(
            at(Some(0), true, 8)
                .unwrap()
                .contains("no temperature for 8 minutes")
        );
        assert_eq!(at(Some(0), true, 9), None);
        assert_eq!(at(Some(10 * 60_000), true, 10), None);
        assert!(at(Some(10 * 60_000), true, 16).is_some());
        assert!(at(None, false, 17).is_none());
        assert!(at(None, true, 18).unwrap().contains("never"));
    }

    #[test]
    fn the_coordinators_of_the_seats_on_it_are_told() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|c| {
            for (id, tags) in [
                ("orc-x", r#"["coordinator"]"#),
                ("orc-y", r#"["coordinator"]"#),
                ("orc-z", r#"["coordinator"]"#),
                ("w1-x", "[]"),
                ("w1-y", "[]"),
                ("w1-z", "[]"),
            ] {
                c.execute(
                    "INSERT INTO workers ( id, tags, registered_at, last_heartbeat ) VALUES ( ?1, ?2, 0, 0 )",
                    [id, tags],
                )?;
            }
            c.execute_batch(
                "INSERT INTO worktrees ( id, machine, path, active_worker_id, created_at, updated_at ) VALUES
                     ( 'a', 'NucBox_K12', 'C:\\a', 'w1-x', 0, 0 ), ( 'b', 'elsewhere', '/b', 'w1-z', 0, 0 );
                 INSERT INTO cpu_reservations ( machine, worker_id, kind, min_count, max_count, status, cpus, created_at, seen_at )
                 VALUES ( 'nucbox-k12', 'w1-y', 'any', 2, 4, 'held', '[0,1,2]', 0, 0 ),
                        ( 'nucbox-k12', 'w1-z', 'any', 2, 4, 'ended', '[]', 0, 0 );
                 INSERT INTO machine_history ( machine, at, temp_c ) VALUES ( 'nucbox-k12', 5, 40 ), ( 'nucbox-k12', 9, NULL );",
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(tell(&db, "nucbox-k12", "Hot.").unwrap(), ["orc-x", "orc-y"]);
        assert_eq!(holders(&db, "nucbox-k12").unwrap()["w1-y"], ["3 CPUs"]);
        assert!(tell(&db, "desktop", "Hot.").unwrap().is_empty());
        assert_eq!(last_temperature(&db, "nucbox-k12").unwrap(), Some(5));
        assert_eq!(last_temperature(&db, "desktop").unwrap(), None);
    }

    #[test]
    fn the_commands_are_read() {
        let c = stats_commands("box=python C:\\x\\tg-cpus stats; -oX=y ;b=c d");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].1, "python C:\\x\\tg-cpus stats");
    }

    #[test]
    fn this_machine_is_asked_without_ssh() {
        assert!(ask_for_stats("local", "true"));
        assert!(!ask_for_stats("local", "exit 3"));
    }
}

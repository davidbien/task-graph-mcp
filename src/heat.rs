//! A machine's heat ( David, 2026-12-25: one stands where nobody is near it ): the machines of TG_HEAT_ALERT,
//! "machine=88,machine2=90" in degrees C, are watched, and the owner's phone is told when one stays that hot or is
//! slowed for heat. TG_STATS_COMMANDS, "ssh name=command;name2=command2", has the server ask machines for their stats
//! once a minute ( `tg-cpus stats` there ), as they send them by themselves only while a `tg-cpus` command runs.

use std::collections::HashMap;

/// How long a machine must stay hot before the phone is told, and how far it must cool before it is told again.
const HOT_FOR_MS: i64 = 90_000;
const COOLED_BY: f64 = 8.0;

#[derive(Debug, Default)]
struct State {
    hot_since: Option<i64>,
    told: bool,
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

    /// Take a machine's stats; the text for the phone, once each time it gets too hot.
    pub fn take(&mut self, machine: &str, stats: &serde_json::Value, now: i64) -> Option<String> {
        let machine = plain(machine);
        let limit = *self.limits.get(&machine)?;
        let temp = stats["temp_c"].as_f64()?;
        let speed = stats["heat_limit"].as_f64().filter(|l| *l < 100.0);
        let s = self.states.entry(machine.clone()).or_default();
        if temp < limit && speed.is_none() {
            s.hot_since = None;
            if temp <= limit - COOLED_BY {
                s.told = false;
            }
            return None;
        }
        let since = *s.hot_since.get_or_insert(now);
        if s.told || now - since < HOT_FOR_MS {
            return None;
        }
        s.told = true;
        let slowed = speed.map(|l| format!(", slowed to {l:.0}% for heat"));
        Some(format!(
            "{machine} is hot: {temp:.0} \u{b0}C{}",
            slowed.unwrap_or_default()
        ))
    }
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
    fn the_phone_is_told_once_when_a_machine_stays_hot() {
        let mut w = HeatWatch::new("nucbox-k12=88");
        let mut at = |m: &str, t: f64, limit: i64, s: i64| {
            w.take(m, &json!({ "temp_c": t, "heat_limit": limit }), s * 1000)
        };
        assert_eq!(at("nucbox_k12", 90.0, 100, 0), None); // a moment is nothing
        assert_eq!(at("nucbox_k12", 70.0, 100, 60), None);
        assert_eq!(at("nucbox_k12", 89.0, 100, 120), None);
        let told = at("nucbox_k12", 91.0, 100, 240).unwrap();
        assert_eq!(told, "nucbox-k12 is hot: 91 \u{b0}C");
        assert_eq!(at("nucbox_k12", 92.0, 100, 300), None); // once
        assert_eq!(at("nucbox_k12", 84.0, 100, 360), None); // not yet cooled
        assert_eq!(at("nucbox_k12", 90.0, 100, 420), None);
        assert_eq!(at("nucbox_k12", 90.0, 100, 540), None);
        assert_eq!(at("nucbox_k12", 60.0, 100, 600), None); // cooled: a new time
        assert_eq!(at("nucbox_k12", 80.0, 70, 660), None);
        assert!(
            at("nucbox_k12", 80.0, 70, 780)
                .unwrap()
                .contains("slowed to 70%")
        );
        assert_eq!(at("other", 99.0, 100, 0), None);
        assert_eq!(at("other", 99.0, 100, 900), None);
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

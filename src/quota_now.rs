//! What is left of each pool now and how fast it falls, from the quota poller's `last.json`: for coordinators.

use serde_json::{Map, Value, json};

/// The spans the poller gives a rate for ( `shown_rates` ), as they are named here.
const SPANS: [(i64, &str, &str); 3] = [
    (30, "30min", "30 min"),
    (60, "1h", "1 h"),
    (180, "3h", "3 h"),
];

/// The poller's last status; Null where there is none.
pub fn read() -> Value {
    std::fs::read_to_string(crate::dashboard::quota_dir().join("last.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn clock(at_s: i64, now_s: i64) -> String {
    let form = if at_s - now_s < 20 * 3600 {
        "%H:%M"
    } else {
        "%a %H:%M"
    };
    chrono::DateTime::from_timestamp(at_s, 0)
        .map(|t| t.with_timezone(&chrono::Local).format(form).to_string())
        .unwrap_or_else(|| "?".into())
}

/// When this window was read, in epoch seconds.
fn read_at(last: &Value, w: &Value) -> Option<i64> {
    Some(last["updated_at_s"].as_i64()? - w["reading_age_s"].as_i64()?)
}

fn rate(w: &Value, minutes: i64) -> Option<&Value> {
    w["rates"]
        .as_array()?
        .iter()
        .find(|r| r["minutes"] == minutes)
}

/// When it would be empty at this rate, if that is before its reset.
fn empty_at(last: &Value, w: &Value, minutes: i64) -> Option<i64> {
    let r = rate(w, minutes)?;
    let at = last["updated_at_s"].as_i64()? + r["empty_in_s"].as_i64()?;
    (at < w["resets_at"].as_i64()?).then_some(at)
}

/// The 5-hour window of `pool` in one line; None for a pool without one.
pub fn five_hour_line(last: &Value, pool: &str, now_s: i64) -> Option<String> {
    let w = &last["pools"][pool]["five_hour"];
    let left = w["remaining_pct"].as_f64()?;
    let age = (now_s - read_at(last, w)?).max(0) / 60;
    let resets = w["resets_at"].as_i64();
    if let Some(at) = resets.filter(|at| *at <= now_s) {
        return Some(format!(
            "{pool} 5h: reset at {}, not read since",
            clock(at, now_s)
        ));
    }
    let mut line = format!("{pool} 5h: {left:.0} % left");
    if let Some(at) = resets {
        line.push_str(&format!(", resets {}", clock(at, now_s)));
    }
    line.push_str(&format!(", read {age} min ago; falling"));
    for (i, (minutes, _, name)) in SPANS.iter().enumerate() {
        let r = rate(w, *minutes).and_then(|r| r["rate_pct_per_hour"].as_f64());
        let r = r.map_or("?".into(), |r| format!("{r:.1}"));
        let (comma, unit) = if i == 0 { ("", " %/h") } else { (",", "") };
        line.push_str(&format!("{comma} {r}{unit} over {name}"));
    }
    let soonest = SPANS
        .iter()
        .filter_map(|(m, _, name)| Some((empty_at(last, w, *m)?, *name)))
        .min();
    if let Some((at, name)) = soonest {
        line.push_str(&format!(
            "; EMPTY {} at the {name} rate, before the reset",
            clock(at, now_s)
        ));
    }
    Some(line)
}

/// Every pool and window, for the `quota` tool.
pub fn overview(last: &Value, now_s: i64) -> Value {
    let mut pools = Map::new();
    for (pool, p) in last["pools"].as_object().into_iter().flatten() {
        let mut out = Map::new();
        out.insert("state".into(), p["state"].clone());
        for (name, w) in p.as_object().into_iter().flatten() {
            let Some(left) = w["remaining_pct"].as_f64() else {
                continue;
            };
            let resets = w["resets_at"].as_i64();
            let mut falling = Map::new();
            let mut empty = Map::new();
            for (minutes, key, _) in SPANS {
                let r = rate(w, minutes).map_or(Value::Null, |r| r["rate_pct_per_hour"].clone());
                falling.insert(key.into(), r);
                if let Some(at) = empty_at(last, w, minutes) {
                    empty.insert(key.into(), json!(clock(at, now_s)));
                }
            }
            let mut o = json!({
                "left_pct": left,
                "resets": resets.map(|at| clock(at, now_s)),
                "resets_in_min": resets.map(|at| (at - now_s) / 60),
                "read_min_ago": read_at(last, w).map(|at| (now_s - at).max(0) / 60),
                "falling_pct_per_hour_over": falling,
            });
            if !empty.is_empty() {
                o["empty_before_reset_at_rate_of"] = Value::Object(empty);
            }
            out.insert(name.clone(), o);
        }
        pools.insert(pool.clone(), Value::Object(out));
    }
    Value::Object(pools)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> Value {
        json!({ "updated_at_s": 1_000_000, "pools": {
            "claude": { "state": "OK", "five_hour": null, "weekly": {
                "remaining_pct": 55.0, "resets_at": 1_300_000, "reading_age_s": 60, "rates": [] } },
            "claude_company": { "state": "OK", "five_hour": {
                "remaining_pct": 84.0, "resets_at": 1_012_000, "reading_age_s": 120, "rates": [
                    { "minutes": 30, "rate_pct_per_hour": 28.8, "empty_in_s": 10_500, "after_reset_s": -1500 },
                    { "minutes": 60, "rate_pct_per_hour": 13.25, "empty_in_s": 22_823, "after_reset_s": 10_823 },
                    { "minutes": 180, "rate_pct_per_hour": null } ] } } } })
    }

    #[test]
    fn a_five_hour_window_in_a_line() {
        let now = 1_000_060;
        let line = five_hour_line(&sample(), "claude_company", now).unwrap();
        let want = format!(
            "claude_company 5h: 84 % left, resets {}, read 3 min ago; falling 28.8 %/h over 30 min, 13.2 over 1 h, ? over 3 h; \
             EMPTY {} at the 30 min rate, before the reset",
            clock(1_012_000, now),
            clock(1_010_500, now)
        );
        assert_eq!(line, want);
        assert_eq!(five_hour_line(&sample(), "claude", now), None);
        assert_eq!(five_hour_line(&Value::Null, "claude_company", now), None);
        let after = five_hour_line(&sample(), "claude_company", 1_012_001).unwrap();
        assert!(after.ends_with("not read since"), "{after}");
    }

    #[test]
    fn every_window_in_the_overview() {
        let o = overview(&sample(), 1_000_060);
        assert_eq!(o["claude"]["weekly"]["left_pct"], 55.0);
        assert!(o["claude"].get("five_hour").is_none());
        let w = &o["claude_company"]["five_hour"];
        assert_eq!(
            w["falling_pct_per_hour_over"],
            json!({ "30min": 28.8, "1h": 13.25, "3h": null })
        );
        assert_eq!(w["read_min_ago"], 3);
        assert_eq!(
            w["empty_before_reset_at_rate_of"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
    }
}

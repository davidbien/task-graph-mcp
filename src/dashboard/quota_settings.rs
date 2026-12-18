//! The quota settings page's file ( `settings.json` in the quota poller's state directory ).
//!
//! A port of `quota_common.clean_settings` / `load_settings` / `save_settings` in ai_memory/quota: the same
//! checks field for field, and the same file ( `json.dumps(indent=1, sort_keys=True)` plus a newline ), so a file
//! written by ai-monitor-web's /settings reads the same here, and one written here reads the same there.

use serde_json::{Map, Value, json};
use std::path::Path;

/// `qc.POOLS`.
pub const POOLS: [&str; 3] = ["claude", "antigravity_claude_gpt", "antigravity_gemini"];
/// The keys of `qc.SEVERITY`: the states an override may force.
pub const SEVERITY: [&str; 5] = ["STAND_DOWN", "WIND_DOWN", "STALE", "UNKNOWN", "OK"];
/// The numeric settings of a pool, in `clean_settings`' order.
pub const NUMBER_KEYS: [&str; 5] = [
    "wind_down_pct",
    "stand_down_pct",
    "worker_reserve_pct",
    "wind_down_minutes",
    "stand_down_minutes",
];
pub const SETTINGS_FILE: &str = "settings.json";

/// `qc.DEFAULT_SETTINGS`: used when the file is missing, unreadable or not an object.
pub fn default_settings() -> Value {
    json!({"schema": 1, "pools": {"claude": {"worker_reserve_pct": 25}}, "overrides": {}})
}

/// Python's `float(v)`: numbers, bools ( True is 1 ) and strings with surrounding blanks.
fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Python's truth of a JSON value.
fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `int(v) if v == int(v) else v`.
fn py_number(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9.0e15 {
        json!(v as i64)
    } else {
        json!(v)
    }
}

/// `qc.clean_settings`: unknown keys dropped, numbers as numbers ( >= 0 ), an empty value as none.
pub fn clean_settings(raw: &Value) -> Value {
    let mut pools = Map::new();
    if let Some(rp) = raw.get("pools").and_then(Value::as_object) {
        for (p, ps) in rp {
            let (true, Some(ps)) = (POOLS.contains(&p.as_str()), ps.as_object()) else {
                continue;
            };
            let mut c = Map::new();
            for k in NUMBER_KEYS {
                let Some(v) = ps.get(k) else { continue };
                if v.is_null() || v.as_str() == Some("") {
                    continue;
                }
                // Python would crash on inf ( int(inf) ); here it is dropped, as nan is there.
                if let Some(f) = py_float(v).filter(|f| f.is_finite() && *f >= 0.0) {
                    c.insert(k.to_string(), py_number(f));
                }
            }
            if let Some(s) = ps.get("swap") {
                let off = matches!(s.as_str(), Some("0" | "false" | "off" | ""));
                c.insert("swap".into(), Value::Bool(py_truthy(s) && !off));
            }
            if let Some(alts) = ps.get("switch_to").filter(|v| !v.is_null()) {
                let names: Vec<String> = match alts {
                    Value::String(s) => s
                        .replace(',', " ")
                        .split_whitespace()
                        .map(String::from)
                        .collect(),
                    Value::Array(a) => a
                        .iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect(),
                    Value::Object(o) => o.keys().cloned().collect(),
                    _ => Vec::new(),
                };
                let keep: Vec<Value> = names
                    .into_iter()
                    .filter(|a| POOLS.contains(&a.as_str()) && a != p)
                    .map(Value::String)
                    .collect();
                c.insert("switch_to".into(), Value::Array(keep));
            }
            if !c.is_empty() {
                pools.insert(p.clone(), Value::Object(c));
            }
        }
    }
    let mut overrides = Map::new();
    if let Some(ro) = raw.get("overrides").and_then(Value::as_object) {
        for (p, ov) in ro {
            if !(POOLS.contains(&p.as_str()) || p == "*") {
                continue;
            }
            let Some(ov) = ov.as_object() else { continue };
            if !ov
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|s| SEVERITY.contains(&s))
            {
                continue;
            }
            let kept: Map<String, Value> = ["state", "until", "reason"]
                .into_iter()
                .filter_map(|k| {
                    let v = ov.get(k)?;
                    (!v.is_null() && v.as_str() != Some("")).then(|| (k.to_string(), v.clone()))
                })
                .collect();
            overrides.insert(p.clone(), Value::Object(kept));
        }
    }
    json!({"schema": 1, "pools": pools, "overrides": overrides})
}

/// `qc.load_settings`: the file, whole and checked; the default when it is missing or not an object.
pub fn load_settings(path: &Path) -> Value {
    let raw = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(default_settings);
    clean_settings(&raw)
}

/// Keys sorted at every level ( `sort_keys=True` ), whatever map order serde_json was built with.
fn sorted(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            let mut m = Map::new();
            for k in keys {
                m.insert(k.clone(), sorted(&o[k]));
            }
            Value::Object(m)
        }
        Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
        _ => v.clone(),
    }
}

/// The file's text as Python writes it: one-space indent, sorted keys, a final newline.
pub fn settings_text(clean: &Value) -> String {
    use serde::Serialize;
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(
        &mut buf,
        serde_json::ser::PrettyFormatter::with_indent(b" "),
    );
    sorted(clean)
        .serialize(&mut ser)
        .expect("a JSON value serializes");
    let mut s = String::from_utf8(buf).expect("serde_json writes UTF-8");
    s.push('\n');
    s
}

/// `qc.save_settings`: checks raw as `load_settings` does and writes it whole ( atomically ); returns what was written.
pub fn save_settings(path: &Path, raw: &Value) -> std::io::Result<Value> {
    let clean = clean_settings(raw);
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(SETTINGS_FILE);
    let tmp = dir.join(format!(".{}.{}.tmp", name, std::process::id()));
    std::fs::write(&tmp, settings_text(&clean))?;
    std::fs::rename(&tmp, path)?;
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mirrors test_quota.py QuotaSettings.test_clean_drops_what_is_not_a_setting.
    #[test]
    fn clean_drops_what_is_not_a_setting() {
        let got = clean_settings(&json!({
            "pools": {"claude": {"worker_reserve_pct": "25", "bogus": 1, "stand_down_pct": ""},
                      "nopool": {"swap": true}},
            "overrides": {"claude": {"state": "STAND_DOWN"}, "x": {"state": "NO"}}}));
        assert_eq!(
            got,
            json!({"schema": 1, "pools": {"claude": {"worker_reserve_pct": 25}},
                   "overrides": {"claude": {"state": "STAND_DOWN"}}})
        );
    }

    // Mirrors test_quota.py QuotaSettings.test_missing_file_is_the_default_reserve.
    #[test]
    fn missing_file_is_the_default_reserve() {
        let d = tempfile::tempdir().unwrap();
        let s = load_settings(&d.path().join("settings.json"));
        assert_eq!(s["pools"]["claude"]["worker_reserve_pct"], json!(25));
        let path = d.path().join("s").join("settings.json");
        save_settings(&path, &json!({"pools": {"claude": {"stand_down_pct": 5}}})).unwrap();
        assert_eq!(
            load_settings(&path)["pools"],
            json!({"claude": {"stand_down_pct": 5}})
        );
        // Not JSON, or not an object: the default, as load_json's default is.
        std::fs::write(&path, "[1, 2]").unwrap();
        assert_eq!(load_settings(&path), clean_settings(&default_settings()));
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(load_settings(&path), clean_settings(&default_settings()));
    }

    // Mirrors the clean_settings calls of test_swap_off_means_no_switch and test_pct_marks_judge_a_window.
    #[test]
    fn swap_and_marks_as_test_quota_gives_them() {
        assert_eq!(
            clean_settings(&json!({"pools": {"antigravity_gemini": {"swap": false}}}))["pools"],
            json!({"antigravity_gemini": {"swap": false}})
        );
        assert_eq!(
            clean_settings(&json!({})),
            json!({"schema": 1, "pools": {}, "overrides": {}})
        );
        assert_eq!(
            clean_settings(&json!({"pools": {"claude": {"wind_down_pct": 20}}}))["pools"]["claude"],
            json!({"wind_down_pct": 20})
        );
    }

    #[test]
    fn swap_parsing_matches_python_truth() {
        let swap = |v: Value| {
            clean_settings(&json!({"pools": {"claude": {"swap": v}}}))["pools"]["claude"]["swap"]
                .clone()
        };
        for (v, want) in [
            (json!(true), true),
            (json!(false), false),
            (json!(null), false),
            (json!(1), true),
            (json!(0), false),
            (json!("1"), true),
            (json!("on"), true),
            (json!("0"), false),
            (json!("false"), false),
            (json!("off"), false),
            (json!(""), false),
            (json!("False"), true), // Python's test is case-sensitive
            (json!([]), false),
        ] {
            assert_eq!(swap(v.clone()), json!(want), "swap {v}");
        }
    }

    #[test]
    fn numbers_and_switch_to_as_python_reads_them() {
        let got = clean_settings(&json!({"pools": {
            "claude": {"wind_down_pct": " 12.5 ", "stand_down_pct": -1, "worker_reserve_pct": "x",
                       "wind_down_minutes": true, "stand_down_minutes": "nan",
                       "switch_to": "antigravity_gemini, claude bogus"},
            "antigravity_gemini": {"switch_to": ["claude", "antigravity_gemini", 3]},
            "antigravity_claude_gpt": {"switch_to": null}}}));
        assert_eq!(
            got["pools"],
            json!({"claude": {"wind_down_pct": 12.5, "wind_down_minutes": 1, "switch_to": ["antigravity_gemini"]},
                   "antigravity_gemini": {"switch_to": ["claude"]}})
        );
    }

    #[test]
    fn overrides_keep_state_until_reason_only() {
        let got = clean_settings(&json!({"overrides": {
            "*": {"state": "WIND_DOWN", "until": "2026-12-18T05:00:00Z", "reason": ""},
            "claude": {"state": "OK", "reason": "r", "extra": 1, "until": null},
            "antigravity_gemini": {"state": "NOPE"},
            "antigravity_claude_gpt": "STAND_DOWN"}}));
        assert_eq!(
            got["overrides"],
            json!({"*": {"state": "WIND_DOWN", "until": "2026-12-18T05:00:00Z"},
                   "claude": {"state": "OK", "reason": "r"}})
        );
    }

    /// What `qc.save_settings` writes for this raw input ( python3, quota_common.py of 2026-12-17 ), byte for byte.
    const PYTHON_WROTE: &str = "{\n \"overrides\": {\n  \"*\": {\n   \"state\": \"WIND_DOWN\",\n   \"until\": \"2026-12-18T05:00:00Z\"\n  },\n  \"claude\": {\n   \"reason\": \"r\",\n   \"state\": \"OK\"\n  }\n },\n \"pools\": {\n  \"antigravity_gemini\": {\n   \"swap\": true,\n   \"switch_to\": [\n    \"claude\"\n   ],\n   \"wind_down_minutes\": 1\n  },\n  \"claude\": {\n   \"swap\": false,\n   \"switch_to\": [\n    \"antigravity_gemini\"\n   ],\n   \"wind_down_pct\": 12.5,\n   \"worker_reserve_pct\": 25\n  }\n },\n \"schema\": 1\n}\n";

    fn python_raw() -> Value {
        json!({"pools": {
            "claude": {"worker_reserve_pct": "25", "wind_down_pct": 12.5, "stand_down_pct": "", "swap": "off",
                       "switch_to": "antigravity_gemini, claude bogus"},
            "antigravity_gemini": {"swap": 1, "wind_down_minutes": true, "stand_down_minutes": -3,
                                   "switch_to": ["claude", "antigravity_gemini"]},
            "antigravity_claude_gpt": {"bogus": 1}, "nopool": {"swap": true}},
            "overrides": {"*": {"state": "WIND_DOWN", "until": "2026-12-18T05:00:00Z", "reason": ""},
                          "claude": {"state": "OK", "reason": "r", "extra": 1},
                          "antigravity_gemini": {"state": "NOPE"}}})
    }

    #[test]
    fn this_page_writes_the_file_python_writes() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        save_settings(&path, &python_raw()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PYTHON_WROTE);
    }

    #[test]
    fn a_file_python_wrote_reads_the_same_here_and_again_after_a_save() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("settings.json");
        std::fs::write(&path, PYTHON_WROTE).unwrap();
        let read = load_settings(&path);
        assert_eq!(read, clean_settings(&python_raw()));
        // Saving what was read changes nothing: clean_settings is idempotent.
        save_settings(&path, &read).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PYTHON_WROTE);
    }
}

//! Remote Control links read from the seats' tmux panes ( David, 2026-12-18 ).
//!
//! Seats run under tmux on the server's machine in a session named for the seat ( `neon1-linux-invalid` ): agy
//! prints `https://antigravity.google.com/r/...` and Claude Code `https://claude.ai/code/session_...` when remote
//! control is on. A seat may not see its own link, and the slim worker profile has no `connect`, so the dashboard
//! reads the panes itself: the newest link in each session's scrollback, cached for half a minute.
//!
//! A fallback only ( David, 2026-12-18 ): the link a seat sends wins. Claude Code redraws its screen and keeps no
//! scrollback, so its link leaves the pane; for it the session file Claude Code keeps,
//! `~/.claude/sessions/<pid>.json` ( `name`, `bridgeSessionId` ), gives `https://claude.ai/code/<bridgeSessionId>`
//! while its process lives.

use std::collections::HashMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Link prefixes a pane's Remote Control line begins with.
const PREFIXES: &[&str] = &[
    "https://antigravity.google.com/r/",
    "https://claude.ai/code/session_",
];

/// How long a reading of the panes is kept.
const TTL: Duration = Duration::from_secs(30);

static CACHE: Mutex<Option<(Instant, HashMap<String, String>)>> = Mutex::new(None);

/// The newest Remote Control link in `text`, if any.
pub fn find_link(text: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for p in PREFIXES {
        if let Some(at) = text.rfind(p) {
            let link: String = text[at..]
                .chars()
                .take_while(|c| {
                    !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>' | '`' | ')' | ']')
                })
                .collect();
            let link = link.trim_end_matches(['.', ',', ';', ':']).to_string();
            if link.len() > p.len()
                && crate::tools::agents::valid_remote_url(&link)
                && best.as_ref().is_none_or(|(b, _)| at > *b)
            {
                best = Some((at, link));
            }
        }
    }
    best.map(|(_, l)| l)
}

fn tmux(args: &[&str]) -> Option<String> {
    let out = Command::new("tmux").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read every tmux session's pane: session name -> its newest Remote Control link.
fn read_panes() -> HashMap<String, String> {
    let mut links = HashMap::new();
    let Some(sessions) = tmux(&["list-sessions", "-F", "#{session_name}"]) else {
        return links;
    };
    for s in sessions.lines().map(str::trim).filter(|s| !s.is_empty()) {
        // -J joins a link wrapped across lines; the target `=name:` matches the session name exactly.
        let target = format!("={}:", s);
        if let Some(text) = tmux(&["capture-pane", "-p", "-J", "-S", "-5000", "-t", &target])
            && let Some(link) = find_link(&text)
        {
            links.insert(s.to_string(), link);
        }
    }
    links
}

/// Claude Code sessions on this machine with Remote Control on: session name -> its link. Only a live process's
/// file counts ( /proc/<pid> exists ).
fn read_claude_sessions() -> HashMap<String, String> {
    let mut links = HashMap::new();
    let Some(home) = std::env::var_os("HOME") else {
        return links;
    };
    let dir = std::path::Path::new(&home).join(".claude").join("sessions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return links;
    };
    for e in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let (Some(name), Some(bridge), Some(pid)) = (
            v.get("name").and_then(|x| x.as_str()),
            v.get("bridgeSessionId").and_then(|x| x.as_str()),
            v.get("pid").and_then(|x| x.as_u64()),
        ) else {
            continue;
        };
        let link = format!("https://claude.ai/code/{}", bridge);
        if !name.is_empty()
            && bridge.starts_with("session_")
            && std::path::Path::new(&format!("/proc/{}", pid)).exists()
            && crate::tools::agents::valid_remote_url(&link)
        {
            links.insert(name.to_string(), link);
        }
    }
    links
}

/// Session name -> Remote Control link on this machine, cached for 30 s: Claude Code's session files, and the tmux
/// panes where those give none.
pub fn local_remote_links() -> HashMap<String, String> {
    let Ok(mut cache) = CACHE.lock() else {
        return HashMap::new();
    };
    if let Some((at, links)) = cache.as_ref()
        && at.elapsed() < TTL
    {
        return links.clone();
    }
    let mut links = read_panes();
    links.extend(read_claude_sessions());
    *cache = Some((Instant::now(), links.clone()));
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_newest_link_of_either_kind() {
        let text = "Remote control: https://antigravity.google.com/r/aaa-v2?p=c%2F111\n\
                    later\nhttps://claude.ai/code/session_01Xko).\nmore";
        assert_eq!(
            find_link(text).as_deref(),
            Some("https://claude.ai/code/session_01Xko")
        );
        let text = "x https://claude.ai/code/session_01 y https://antigravity.google.com/r/bbb-v2?p=c%2F2.";
        assert_eq!(
            find_link(text).as_deref(),
            Some("https://antigravity.google.com/r/bbb-v2?p=c%2F2")
        );
        assert_eq!(find_link("no link https://example.com/r/x"), None);
        assert_eq!(find_link("https://claude.ai/code/session_"), None);
    }
}

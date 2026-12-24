//! Remote Control links read from the seats' tmux panes.
//!
//! Seats run under tmux on the server's machine in a session named for the seat ( `neon1-box-alpha` ): agy
//! prints `https://antigravity.google.com/r/...` and Claude Code `https://claude.ai/code/session_...` when remote
//! control is on. A seat may not see its own link, and the slim worker profile has no `connect`, so the dashboard
//! reads the panes itself: the newest link in each session's scrollback, cached for half a minute.
//!
//! A fallback only: the link a seat sends wins. Claude Code redraws its screen and keeps no
//! scrollback, so its link leaves the pane; for it the session file Claude Code keeps,
//! `~/.claude/sessions/<pid>.json` ( `name`, `bridgeSessionId` ), gives `https://claude.ai/code/<bridgeSessionId>`
//! while its process lives.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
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
static PROMPTS: Mutex<Option<(Instant, HashMap<String, String>)>> = Mutex::new(None);

/// How long a reading of the seats' screens for a question is kept.
const PROMPT_TTL: Duration = Duration::from_secs(15);

/// Footer words only a client's question or menu shows ( task-SEAT-QUESTION-1, read from live screens on
/// 2026-12-18 ): Claude Code `↑/↓ to navigate · enter to select · esc to cancel`, `enter to confirm · esc to ...`;
/// agy `↑/↓ Navigate · enter Select · esc Skip`.
const PROMPT_FOOTERS: &[&str] = &["enter to select", "enter to confirm", "enter select"];

fn is_option_line(l: &str) -> bool {
    let t = l.trim_start();
    let rest = t
        .strip_prefix('\u{276f}')
        .or_else(|| t.strip_prefix('>'))
        .map(str::trim_start);
    rest.is_some_and(|r| r.starts_with("1.") || r.starts_with("1)"))
}

fn clean(l: &str) -> String {
    l.trim_matches(|c: char| c.is_whitespace() || c == '\u{2502}')
        .to_string()
}

/// The question a client's screen is blocked on, if it shows one ( task-SEAT-QUESTION-1 ): Claude Code's
/// multiple-choice question or permission prompt, agy's question or approval ( its status line says
/// `⚑ 1 needs you` ). Gives the line above the choices ( `Should the color be red or blue?`, `Run this command?` ), with
/// the command when agy asks to run one.
pub fn find_prompt(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(40)..];
    let lower: Vec<String> = tail.iter().map(|l| l.to_lowercase()).collect();
    let agy_needs = lower
        .iter()
        .any(|l| l.contains('\u{2691}') && l.contains("needs you"));
    let option_at = tail.iter().position(|l| is_option_line(l));
    let footer = lower.iter().enumerate().any(|(i, l)| {
        PROMPT_FOOTERS.iter().any(|f| l.contains(f))
            || (option_at.is_some_and(|o| i > o) && l.contains("esc to cancel"))
    });
    if !agy_needs && !footer {
        return None;
    }
    // The question: the line above the first choice ( the menu's first line when no choice is numbered ).
    let first_choice = option_at.or_else(|| {
        tail.iter()
            .rposition(|l| PROMPT_FOOTERS.iter().any(|f| l.to_lowercase().contains(f)))
            .and_then(|f| {
                tail[..f]
                    .iter()
                    .rposition(|l| l.trim_start().starts_with('\u{276f}'))
            })
    });
    let mut question = first_choice
        .and_then(|c| {
            tail[..c]
                .iter()
                .rev()
                .map(|l| clean(l))
                .find(|l| !l.is_empty())
        })
        .unwrap_or_else(|| "waits for an answer".to_string());
    if let Some(r) = lower
        .iter()
        .rposition(|l| l.trim().starts_with("requesting permission for"))
        && let Some(cmd) = tail.get(r + 1).map(|l| clean(l))
        && !cmd.is_empty()
    {
        question = format!("{} {}", question, cmd);
    }
    Some(question)
}

/// Seats ( tmux sessions on this machine ) whose screen shows a question: session name -> the question. Reads the
/// visible screen only, cached 15 s.
pub fn local_prompts() -> HashMap<String, String> {
    let Ok(mut cache) = PROMPTS.lock() else {
        return HashMap::new();
    };
    if let Some((at, p)) = cache.as_ref()
        && at.elapsed() < PROMPT_TTL
    {
        return p.clone();
    }
    let mut prompts = HashMap::new();
    if let Some(sessions) = tmux(&["list-sessions", "-F", "#{session_name}"]) {
        for s in sessions.lines().map(str::trim).filter(|s| !s.is_empty()) {
            let target = format!("={}:", s);
            if let Some(text) = tmux(&["capture-pane", "-p", "-J", "-t", &target])
                && let Some(q) = find_prompt(&text)
            {
                prompts.insert(s.to_string(), q);
            }
        }
    }
    *cache = Some((Instant::now(), prompts.clone()));
    prompts
}

/// The Codex seats on this machine: seat -> the tmux pane Codex runs in. A Codex seat has no link of its own, and is
/// known by the `helper` window which tg-start-seat opens beside it ( tools/tg-codex-seat ).
pub fn local_codex_seats() -> HashMap<String, String> {
    tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{session_name}\t#{window_name}\t#{pane_id}",
    ])
    .map(|t| codex_seats(&t))
    .unwrap_or_default()
}

fn codex_seats(panes: &str) -> HashMap<String, String> {
    let rows: Vec<Vec<&str>> = panes.lines().map(|l| l.split('\t').collect()).collect();
    let mut seats = HashMap::new();
    for r in rows.iter().filter(|r| r.len() == 3 && r[1] != "helper") {
        if rows
            .iter()
            .any(|h| h.len() == 3 && h[0] == r[0] && h[1] == "helper")
        {
            seats
                .entry(r[0].to_string())
                .or_insert_with(|| r[2].to_string());
        }
    }
    seats
}

/// The other machines whose Codex seats the dashboard shows: TG_SEAT_HOSTS, "machine=ssh name,machine2=name2", by
/// task-graph's names for the machines.
pub fn seat_hosts() -> HashMap<String, String> {
    parse_hosts(&std::env::var("TG_SEAT_HOSTS").unwrap_or_default())
}

fn parse_hosts(raw: &str) -> HashMap<String, String> {
    raw.split(',')
        .filter_map(|p| p.split_once('='))
        .map(|(m, h)| (m.trim().to_string(), h.trim().to_string()))
        .filter(|(m, h)| !m.is_empty() && !h.is_empty() && !h.starts_with('-'))
        .collect()
}

/// What to do with a seat.
pub enum SeatOp {
    Read,
    Type(String),
    Press(String),
}

/// A seat on another machine, by ssh: the answer of seat_screen.py there, or None when the machine did not answer.
pub fn remote_seat(host: &str, seat: &str, op: &SeatOp) -> Option<serde_json::Value> {
    let mut q = serde_json::json!({ "seat": seat });
    match op {
        SeatOp::Read => {}
        SeatOp::Type(t) => {
            let line = one_line(t);
            if line.is_empty() {
                return Some(serde_json::json!({ "ok": false }));
            }
            q["text"] = line.into();
        }
        SeatOp::Press(k) if KEYS.contains(&k.as_str()) => q["key"] = k.as_str().into(),
        SeatOp::Press(_) => return Some(serde_json::json!({ "ok": false })),
    }
    let mut child = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=6"])
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"])
        // One connection kept for a minute: the page asks again and again.
        .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
        .args(["-o", "ControlPath=~/.ssh/tg-seat-%C"])
        .args([host, &remote_command()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // The request goes in by stdin: no shell there reads it, and cmd.exe takes no line over 8,191 characters.
    let mut stdin = child.stdin.take()?;
    writeln!(stdin, "{q}").ok()?;
    drop(stdin);
    let out = child.wait_with_output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
}

/// The command line for the other machine's shell, sh or cmd.exe: the script as base64, which neither reads wrongly.
fn remote_command() -> String {
    use base64::Engine;
    let code = base64::engine::general_purpose::STANDARD.encode(include_str!("seat_screen.py"));
    let run = format!("-c \"import base64;exec(base64.b64decode('{code}'))\"");
    format!("python3 {run} || py -3 {run}")
}

/// The screen of a pane, with some of what scrolled off it.
pub fn screen(pane: &str) -> Option<String> {
    tmux(&["capture-pane", "-p", "-J", "-S", "-400", "-t", pane])
}

/// Type a line into a pane and send it. Control characters are dropped and line breaks made spaces: a line break would
/// send half of it.
pub fn type_line(pane: &str, text: &str) -> bool {
    let line = one_line(text);
    if line.is_empty() || tmux(&["send-keys", "-t", pane, "-l", "--", &line]).is_none() {
        return false;
    }
    // Codex makes a long line into a "[Pasted Content]" box first, and drops an Enter which comes before that.
    std::thread::sleep(Duration::from_millis(if line.len() > 500 {
        2000
    } else {
        700
    }));
    tmux(&["send-keys", "-t", pane, "Enter"]).is_some()
}

fn one_line(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The few keys a menu or a running turn needs.
const KEYS: [&str; 4] = ["Enter", "Escape", "Up", "Down"];

/// Press one of KEYS.
pub fn press(pane: &str, key: &str) -> bool {
    KEYS.contains(&key) && tmux(&["send-keys", "-t", pane, key]).is_some()
}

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

/// A seat's project: its name's last part ( `neon2-box-alpha` -> `alpha` ).
pub fn seat_project(seat: &str) -> &str {
    seat.rsplit_once('-').map(|(_, p)| p).unwrap_or(seat)
}

/// What one look at the seats' screens did ( task-SEAT-QUESTION-1 ).
#[derive(Debug, Default, PartialEq)]
pub struct QuestionAlerts {
    /// ( seat, question, its coordinators told ).
    pub alerted: Vec<(String, String, Vec<String>)>,
}

/// Tell the owner and the coordinators of each seat whose client shows a question nobody has answered: once a question,
/// again only when the seat shows another. `seen` keeps seat -> question between looks; a seat whose screen no
/// longer asks is taken out of it. `prompts` and `links` are the screens' questions and the seats' Remote Control
/// links; `ntfy` sends the phone notice ( title, body, link ).
pub fn alert_new_questions(
    db: &crate::db::Database,
    seen: &mut HashMap<String, String>,
    prompts: &HashMap<String, String>,
    links: &HashMap<String, String>,
    ntfy: &dyn Fn(&str, &str, Option<&str>),
) -> QuestionAlerts {
    seen.retain(|seat, q| prompts.get(seat) == Some(q));
    let mut out = QuestionAlerts::default();
    let mut fresh: Vec<(&String, &String)> = prompts
        .iter()
        .filter(|(seat, q)| seen.get(*seat) != Some(*q))
        .collect();
    fresh.sort();
    if fresh.is_empty() {
        return out;
    }
    let workers = db.get_active_workers().unwrap_or_default();
    for (seat, q) in fresh {
        let link = links.get(seat).map(String::as_str);
        let body = match link {
            Some(l) => format!("{}\nAnswer it at {}", q, l),
            None => format!("{}\n( no Remote Control link: tmux attach -t {} )", q, seat),
        };
        ntfy(&format!("{} asks: {}", seat, q), &body, link);
        let coords: Vec<String> = workers
            .iter()
            .filter(|w| {
                w.is_coordinator && w.id != *seat && seat_project(&w.id) == seat_project(seat)
            })
            .map(|w| w.id.clone())
            .collect();
        if !coords.is_empty() {
            let text = format!(
                "{} waits on a question in its client, not through task-graph: {} | {}",
                seat,
                q,
                link.map(|l| format!("answer it at {}", l))
                    .unwrap_or_else(|| format!("tmux attach -t {}", seat))
            );
            let _ = db.post_notice(&coords, &[], seat, &text);
        }
        seen.insert(seat.clone(), q.clone());
        out.alerted.push((seat.clone(), q.clone(), coords));
    }
    out
}

/// Send a notice to the owner's phone by ntfy ( `url` the topic's, `TASK_GRAPH_NTFY_URL` ), as the Claude hooks do.
pub fn send_ntfy(url: &str, title: &str, body: &str, click: Option<&str>) {
    let title = title.replace(['\n', '\r'], " ");
    let mut cmd = Command::new("curl");
    cmd.args([
        "-s",
        "-m",
        "10",
        "-H",
        &format!("Title: {}", title),
        "-H",
        "Tags: question",
    ]);
    if let Some(c) = click {
        cmd.args(["-H", &format!("Click: {}", c)]);
    }
    cmd.args(["--data-binary", body, url]);
    let _ = cmd.output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_seats_are_the_sessions_with_a_helper() {
        let seats = super::codex_seats(
            "a1-x\tcodex\t%3\na1-x\thelper\t%4\nopus1-x\tclaude\t%5\nb1-x\thelper\t%7\nb1-x\tpy\t%6\n",
        );
        assert_eq!(seats.len(), 2);
        assert_eq!(seats["a1-x"], "%3");
        assert_eq!(seats["b1-x"], "%6");
    }

    #[test]
    fn hosts_are_read_and_no_option_passes_for_one() {
        let h = super::parse_hosts("box-a=a, box-b = b,bad,=x,box-c=-oProxyCommand=x");
        assert_eq!(h.len(), 2);
        assert_eq!(h["box-b"], "b");
    }

    #[test]
    fn the_command_is_plain_to_sh_and_to_cmd() {
        let cmd = super::remote_command();
        assert!(!cmd.contains(['%', '&', '$', '`', '^', '\n']));
        assert!(cmd.len() < 8191, "{} is too long for cmd.exe", cmd.len());
    }

    #[test]
    fn a_typed_line_has_no_control_characters() {
        assert_eq!(super::one_line(" go\non\u{1b}[A\tnow "), "go on [A now");
    }

    // Screens read from live probe seats on 2026-12-18.
    const CLAUDE_ASK: &str = "\u{276f} Use the AskUserQuestion tool to ask me.\n\u{2500}\u{2500}\u{2500}\n  Ask \u{b7} Color\n  Should the color be red or blue?\n  \u{276f} 1. Red\n       Use red as the color.\n    2. Blue\n    3. Type something else\n  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel\n";
    const CLAUDE_MENU: &str = "  Claude in Chrome extension detected\n  Claude will use your Chrome browser by default.\n  \u{276f} No, keep browser tools off\n    Yes, use my browser\n  enter to confirm \u{b7} esc to keep browser tools off\n";
    const AGY_PERMISSION: &str = "> Run the shell command: ls -la\nCommand\n\u{2500}\u{2500}\nRequesting permission for:\n   ls -la\nRun this command?\n> 1. Yes, run command\n  2. Yes, and always allow in this conversation\n  4. No, cancel\n  \u{2191}/\u{2193} Navigate \u{b7} tab Amend \u{b7} ctrl+g edit/expand command\nesc to cancel        accept-edits \u{b7} Gemini Neon \u{b7} medium \u{b7} \u{2691} 1 needs you \u{b7} alt+[ agents\n";
    const AGY_QUESTION: &str = "? Should the color be red or blue?\nQuestion\nQuestion 1/1: Should the color be red or blue?\n> 1. Red\n  2. Blue\n  3. Write-in...\n  \u{2191}/\u{2193} Navigate \u{b7} enter Select \u{b7} esc Skip\nesc to cancel   auto \u{b7} Gemini Neon \u{b7} medium \u{b7} \u{2691} 1 needs you\n";
    const CLAUDE_IDLE: &str = "\u{2733} Worked for 19s\n\u{2500}\u{2500}\n\u{276f}             \n\u{2500}\u{2500}\n  Opus 5.5 | ctx 22%\n  \u{23f5}\u{23f5} bypass permissions on \u{b7} 1 shell \u{b7} \u{2193} to manage\n";
    const AGY_WORKING: &str = "\u{25cb} Running (cmake --build ...) (ctrl+o to expand)\n  Still compiling.\n\u{2500}\u{2500}\n>\n\u{2500}\u{2500}\n? for shortcuts      auto \u{b7} Gemini Neon \u{b7} medium \u{b7} 3 task(s) \u{b7} /tasks\n";

    #[test]
    fn finds_a_question_on_either_client_screen() {
        assert_eq!(
            find_prompt(CLAUDE_ASK).as_deref(),
            Some("Should the color be red or blue?")
        );
        assert_eq!(
            find_prompt(CLAUDE_MENU).as_deref(),
            Some("Claude will use your Chrome browser by default.")
        );
        assert_eq!(
            find_prompt(AGY_PERMISSION).as_deref(),
            Some("Run this command? ls -la")
        );
        assert_eq!(
            find_prompt(AGY_QUESTION).as_deref(),
            Some("Question 1/1: Should the color be red or blue?")
        );
        assert_eq!(find_prompt(CLAUDE_IDLE), None);
        assert_eq!(find_prompt(AGY_WORKING), None);
    }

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

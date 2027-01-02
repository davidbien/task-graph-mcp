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

use std::collections::{BTreeMap, HashMap, HashSet};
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
/// agy `↑/↓ Navigate · enter Select · esc Skip`; Codex ( 2026-12-24 ) `Press enter to confirm or esc to cancel`.
const PROMPT_FOOTERS: &[&str] = &["enter to select", "enter to confirm", "enter select"];

fn is_option_line(l: &str) -> bool {
    let t = l.trim_start();
    let rest = t
        .strip_prefix(['\u{276f}', '\u{203a}'])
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
            || (option_at.is_some_and(|o| i > o)
                && (l.contains("esc to cancel") || l.contains("enter continue")))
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
    // Codex shows the command on the line above the choices.
    if let Some(cmd) = question.strip_prefix("$ ") {
        question = format!("Run this command? {}", cmd);
    }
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

/// The pane a seat's client runs in on this machine, whichever client it is.
pub fn local_seat_pane(seat: &str) -> Option<String> {
    let fmt = "#{session_name}\t#{window_name}\t#{pane_id}";
    seat_pane(&tmux(&["list-panes", "-a", "-F", fmt])?, seat)
}

fn seat_pane(panes: &str, seat: &str) -> Option<String> {
    panes
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .find(|r| r.len() == 3 && r[0] == seat && r[1] != "helper")
        .map(|r| r[2].to_string())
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
    /// Typed with no Enter after it: a menu's number or letter, or words for a field inside a menu.
    Put(String),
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
        SeatOp::Put(t) => {
            let text = printable(t);
            if text.is_empty() {
                return Some(serde_json::json!({ "ok": false }));
            }
            q["put"] = text.into();
        }
        SeatOp::Press(k) if KEYS.contains(&k.as_str()) => q["key"] = k.as_str().into(),
        SeatOp::Press(_) => return Some(serde_json::json!({ "ok": false })),
    }
    ask_host(host, &q)
}

/// One look at a machine's seats: the questions on their screens, and the links its Claude sessions have now.
#[derive(Debug, Default)]
pub struct Look {
    pub prompts: HashMap<String, String>,
    pub claude_links: HashMap<String, String>,
    pub seen: Seen,
}

/// What a look tells of the seats' links, kept until the next one at that machine.
#[derive(Debug, Default)]
pub struct Seen {
    /// The ids of agy's Remote Control links which Google refuses now.
    pub refused: HashSet<String>,
    /// The links of the Claude sessions on the company's account: they open only where the app is signed in to it.
    pub company: HashSet<String>,
    /// The tmux sessions with a client's pane: what our own page can show.
    pub panes: HashSet<String>,
}

static SEEN: Mutex<BTreeMap<String, Seen>> = Mutex::new(BTreeMap::new());

/// Keep what a look at `machine` said.
pub fn note_seen(machine: &str, seen: Seen) {
    if let Ok(mut all) = SEEN.lock() {
        all.insert(machine.to_string(), seen);
    }
}

fn any_seen(test: impl Fn(&Seen) -> bool) -> bool {
    SEEN.lock().is_ok_and(|all| all.values().any(test))
}

/// Whether our own page, `/seat/<id>`, can show this seat: a session in VS Code has no terminal to show.
pub fn has_page(seat: &str) -> bool {
    any_seen(|s| s.panes.contains(seat))
}

/// The app a seat's own link opens in, with the account it must be signed in to: an app shows only its own account's
/// sessions, and the owner keeps a device for each ( David, 2026-12-31 ).
pub fn app_name(link: &str) -> &'static str {
    if is_chat_link(link) {
        "ChatGPT app"
    } else if link.starts_with(PREFIXES[0]) {
        "Gemini app"
    } else if any_seen(|s| s.company.contains(link)) {
        "company app"
    } else {
        "personal app"
    }
}

/// Whether `link` is a Remote Control link of agy's which Google refuses now: an account has about 10 open at once, and
/// a session over that number is told 429 until another ends ( David, 2026-12-25 ). The seat's own page serves meanwhile.
pub fn link_refused(link: &str) -> bool {
    let Some(rest) = link.strip_prefix(PREFIXES[0]) else {
        return false;
    };
    let id = rest.split(['?', '/', '#']).next().unwrap_or(rest);
    any_seen(|s| s.refused.contains(id))
}

fn refused_from(v: &serde_json::Value) -> HashSet<String> {
    let states = v.get("agy").and_then(|a| a.as_object());
    states
        .into_iter()
        .flatten()
        .filter(|(_, up)| up.as_bool() == Some(false))
        .map(|(id, _)| id.clone())
        .collect()
}

/// This machine's refused links, by the same script as the other machines'. No Python: none known.
fn local_refused() -> HashSet<String> {
    let mut cmd = Command::new("python3");
    cmd.args(["-c", include_str!("seat_screen.py")]);
    ask(cmd, &serde_json::json!({ "agy": true }))
        .map(|v| refused_from(&v))
        .unwrap_or_default()
}

/// This machine's.
pub fn local_look() -> Look {
    Look {
        prompts: local_prompts(),
        claude_links: read_claude_sessions(),
        seen: Seen {
            refused: local_refused(),
            company: read_claude_folder(COMPANY_FOLDER).into_values().collect(),
            panes: local_panes(),
        },
    }
}

/// The pool a seat draws on, by the name the Quota page gives it: by its model and its link, else by what it said of itself.
pub fn pool_name<'a>(
    model: Option<&str>,
    link: Option<&str>,
    stored: Option<&'a str>,
) -> Option<&'a str> {
    let model = model.unwrap_or_default().to_lowercase();
    let is = |names: &[&str]| names.iter().any(|n| model.contains(n));
    let link = link.unwrap_or_default();
    let agy = link.starts_with(PREFIXES[0]);
    let claude = is(&["claude", "opus", "sonnet", "haiku", "fable"]);
    let gpt = is(&["gpt", "astra", "luna"]);
    // Antigravity sells other makers' models too, from a pool of their own.
    if agy && (claude || gpt) {
        return Some("antigravity_claude_gpt");
    }
    if gpt || is_chat_link(link) {
        return Some("codex");
    }
    if claude || link.starts_with(PREFIXES[1]) {
        return Some(if app_name(link) == "company app" {
            "claude_company"
        } else {
            "claude"
        });
    }
    if agy || is(&["gemini", "neon", "carbon", "helium"]) {
        return Some("antigravity_gemini");
    }
    stored
}

fn local_panes() -> HashSet<String> {
    let fmt = "#{session_name}\t#{window_name}";
    tmux(&["list-panes", "-a", "-F", fmt])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter(|(_, window)| *window != "helper")
        .map(|(session, _)| session.to_string())
        .collect()
}

/// Another machine's; None when it did not answer.
pub fn remote_look(host: &str) -> Option<Look> {
    look_from(&ask_host(host, &serde_json::json!({ "all": true }))?)
}

fn look_from(v: &serde_json::Value) -> Option<Look> {
    let links = v.get("links").and_then(|l| l.as_object());
    let screens = v.get("screens")?.as_object()?;
    let company = v.get("company").and_then(|c| c.as_array());
    Some(Look {
        prompts: screens
            .iter()
            .filter_map(|(seat, text)| Some((seat.clone(), find_prompt(text.as_str()?)?)))
            .collect(),
        claude_links: links
            .into_iter()
            .flatten()
            .filter_map(|(name, id)| {
                let id = id.as_str().filter(|i| i.starts_with("session_"))?;
                Some((name.clone(), format!("https://claude.ai/code/{id}")))
            })
            .filter(|(_, l)| crate::tools::agents::valid_remote_url(l))
            .collect(),
        seen: Seen {
            refused: refused_from(v),
            company: company
                .into_iter()
                .flatten()
                .filter_map(|id| Some(format!("https://claude.ai/code/{}", id.as_str()?)))
                .collect(),
            panes: screens.keys().cloned().collect(),
        },
    })
}

/// Set right the link of each known seat whose Claude session has another now: one restarted, or connected again, gets
/// a new link, and the one it sent opens an archived session ( David, 2026-12-24 ). Gives the seats changed.
pub fn correct_links(db: &crate::db::Database, live: &HashMap<String, String>) -> Vec<String> {
    let stored = db.worker_remote_urls().unwrap_or_default();
    let mut changed: Vec<String> = live
        .iter()
        .filter(|(seat, link)| stored.get(*seat) != Some(*link))
        .filter(|(seat, _)| matches!(db.get_worker(seat), Ok(Some(_))))
        .filter(|(seat, link)| db.set_worker_remote_url(seat, Some(link)).is_ok())
        .map(|(seat, _)| seat.clone())
        .collect();
    changed.sort();
    changed
}

/// Run seat_screen.py on `host` with the request `q`: its answer.
fn ask_host(host: &str, q: &serde_json::Value) -> Option<serde_json::Value> {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=6"])
        .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=2"])
        // One connection kept for a minute: the page asks again and again.
        .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
        .args(["-o", "ControlPath=~/.ssh/tg-seat-%C"])
        .args([host, &remote_command()]);
    ask(cmd, q)
}

/// Run `cmd`, which is seat_screen.py, with the request `q`: its answer.
fn ask(mut cmd: Command, q: &serde_json::Value) -> Option<serde_json::Value> {
    let mut child = cmd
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

/// The command line for the other machine's shell, sh or cmd.exe: the script packed and as base64, which neither reads wrongly.
fn remote_command() -> String {
    use base64::Engine;
    let script: Vec<&str> = include_str!("seat_screen.py")
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    let packed = z
        .write_all(script.join("\n").as_bytes())
        .and_then(|_| z.finish())
        .unwrap_or_default();
    let code = base64::engine::general_purpose::STANDARD.encode(packed);
    let run =
        format!("-c \"import base64,zlib;exec(zlib.decompress(base64.b64decode('{code}')))\"");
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

/// Type into a pane and send nothing: SeatOp::Put.
pub fn put(pane: &str, text: &str) -> bool {
    let text = printable(text);
    !text.is_empty() && tmux(&["send-keys", "-t", pane, "-l", "--", &text]).is_some()
}

/// The text with each control character made a space; unlike `one_line` its own spaces stay.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The keys a menu, a dialog or a running turn needs, by tmux's names. No C-c: twice, it ends a client.
const KEYS: [&str; 15] = [
    "Enter", "Escape", "Up", "Down", "Left", "Right", "Tab", "BTab", "Space", "BSpace", "PPage",
    "NPage", "Home", "End", "C-u",
];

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

/// Whether a process of this id runs: by /proc on Linux, by `ps` where there is none ( macOS ).
fn process_runs(pid: u64) -> bool {
    let proc = std::path::Path::new("/proc");
    if proc.join("self").exists() {
        return proc.join(pid.to_string()).exists();
    }
    Command::new("ps")
        .args(["-o", "pid=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Claude Code keeps each account in a folder of its own: this is the company's.
const COMPANY_FOLDER: &str = ".claude-company";

/// Claude Code sessions on this machine with Remote Control on, of every account: session name -> its link.
fn read_claude_sessions() -> HashMap<String, String> {
    let mut links = read_claude_folder(".claude");
    links.extend(read_claude_folder(COMPANY_FOLDER));
    links
}

/// Those of one account's folder. Only a live process's file counts.
fn read_claude_folder(folder: &str) -> HashMap<String, String> {
    let mut links = HashMap::new();
    let Some(home) = std::env::var_os("HOME") else {
        return links;
    };
    let sessions = std::path::Path::new(&home).join(folder).join("sessions");
    for e in std::fs::read_dir(sessions).into_iter().flatten().flatten() {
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
            && process_runs(pid)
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

/// A seat's page on our dashboard, which shows its screen: a Codex seat's only link, and any other's while its own is refused.
pub fn codex_link(id: &str) -> String {
    let id: String = id
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("/seat/{id}")
}

/// Whether a link opens a Codex chat in the ChatGPT desktop app: `codex://threads/<chat>`, with
/// `?hostId=remote-control%3A<environment>` for a chat on another machine, paired with the one the app runs on. The app
/// takes this form though OpenAI does not document it ( tried on 2026-12-30, app 26.1218 ). Nothing else of codex:// is a
/// seat's link: others change the app's settings.
pub fn is_chat_link(u: &str) -> bool {
    let word = |s: &str, more: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || more.contains(&b))
    };
    let Some(rest) = u.strip_prefix("codex://threads/") else {
        return false;
    };
    let (chat, host) = match rest.split_once("?hostId=remote-control%3A") {
        Some((c, h)) => (c, Some(h)),
        None => (rest, None),
    };
    chat.len() == 36 && word(chat, b"-") && host.is_none_or(|h| h.len() <= 100 && word(h, b"_-"))
}

/// The links seats have without sending one: the Remote Control pages in this machine's tmux sessions, and our own page
/// for each Codex seat, here or on a machine of TG_SEAT_HOSTS.
pub fn local_links(db: &crate::db::Database) -> std::collections::HashMap<String, String> {
    let mut links = local_remote_links();
    let hosts = seat_hosts();
    let elsewhere = db.codex_seat_machines().unwrap_or_default();
    let elsewhere = elsewhere
        .into_iter()
        .filter(|(_, machine)| hosts.contains_key(machine))
        .map(|(seat, _)| seat);
    let here = local_codex_seats().into_keys();
    for seat in here.chain(elsewhere) {
        let link = codex_link(&seat);
        links.entry(seat).or_insert(link);
    }
    links
}

/// Every seat's link as the supervisor's phone can open it: our page of it at TG_DASHBOARD_URL, which works whatever
/// account the phone's app is signed in to; with no such address, or no terminal to show, the seat's own link. A Codex
/// chat's link opens on a paired computer only: never that.
pub fn phone_links(db: &crate::db::Database) -> HashMap<String, String> {
    let base = std::env::var("TG_DASHBOARD_URL").ok();
    let mut links = local_links(db);
    links.extend(db.worker_remote_urls().unwrap_or_default());
    links
        .into_iter()
        .filter_map(|(seat, l)| {
            let ours = (link_refused(&l) || is_chat_link(&l) || has_page(&seat))
                .then(|| absolute(&codex_link(&seat), base.as_deref()))
                .flatten();
            let link = ours.or_else(|| {
                (!is_chat_link(&l))
                    .then(|| absolute(&l, base.as_deref()))
                    .flatten()
            })?;
            Some((seat, link))
        })
        .collect()
}

fn absolute(link: &str, base: Option<&str>) -> Option<String> {
    if link.starts_with('/') {
        return base.map(|b| format!("{}{}", b.trim_end_matches('/'), link));
    }
    Some(link.to_string())
}

/// The owner's ntfy topic, TASK_GRAPH_NTFY_URL.
pub fn ntfy_url() -> Option<String> {
    std::env::var("TASK_GRAPH_NTFY_URL")
        .ok()
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
}

/// TG_PHONE_COORDINATORS_ONLY: the phone rings for coordinators alone. What a worker asks or its screen shows goes to
/// its coordinators, and what the server itself would report goes to its log; but a coordinator whose wait has died is
/// still told of ( `deaf` ), as it cannot tell it itself.
pub fn phone_for_coordinators_only() -> bool {
    std::env::var("TG_PHONE_COORDINATORS_ONLY")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

/// The topic for what comes from no coordinator: none under TG_PHONE_COORDINATORS_ONLY.
pub fn ntfy_url_for_others() -> Option<String> {
    ntfy_url().filter(|_| !phone_for_coordinators_only())
}

/// The phone notice of a seat which needs the supervisor ( the person over the coordinators; `ask` with
/// `needs_supervisor` ): title, body.
pub fn needs_supervisor_notice(seat: &str, question: &str, link: Option<&str>) -> (String, String) {
    let line = one_line(question);
    let mut title: String = line.chars().take(120).collect();
    if title.len() < line.len() {
        title.push('\u{2026}');
    }
    let body = match link {
        Some(l) => format!("{}\n\nAnswer it at {}", question.trim(), l),
        None => format!("{}\n\n( {} has no link )", question.trim(), seat),
    };
    (format!("{} needs you: {}", seat, title), body)
}

/// A seat's project: its name's last part ( `neon2-box-alpha` -> `alpha` ).
pub fn seat_project(seat: &str) -> &str {
    seat.rsplit_once('-').map(|(_, p)| p).unwrap_or(seat)
}

/// Whether a tmux session is a seat: task-graph knows it ( tg-start-seat registers it before it starts ), or it is named
/// for a registered project.
fn is_seat(db: &crate::db::Database, name: &str) -> bool {
    matches!(db.get_worker(name), Ok(Some(_)))
        || (name.contains('-')
            && db
                .list_projects()
                .is_ok_and(|ps| ps.iter().any(|p| p.key == seat_project(name))))
}

/// The questions which stood on their screens at the look before too ( `last`, which becomes this one's ): one there for a
/// moment is being answered, as Claude Code's folder-trust screen is by tg-start-seat.
pub fn standing(
    last: &mut HashMap<String, String>,
    now: HashMap<String, String>,
) -> HashMap<String, String> {
    let both = now
        .iter()
        .filter(|(seat, q)| last.get(*seat) == Some(*q))
        .map(|(seat, q)| (seat.clone(), q.clone()))
        .collect();
    *last = now;
    both
}

/// What one look at the seats' screens did ( task-SEAT-QUESTION-1 ).
#[derive(Debug, Default, PartialEq)]
pub struct QuestionAlerts {
    /// ( seat, question, its coordinators told ).
    pub alerted: Vec<(String, String, Vec<String>)>,
}

/// Tell the owner and the coordinators of each seat whose client shows a question nobody has answered: once a question,
/// again only when the seat shows another. `seen` keeps seat -> question between looks; a seat whose screen no
/// longer asks is taken out of it. A tmux session which is no seat is nobody's business ( David, 2026-12-24: a
/// throwaway probe's screen reached his phone ). `machine` is where the screens are. `prompts` and `links` are the screens' questions and the seats' Remote Control
/// links; `ntfy` sends the phone notice ( title, body, link ), with `coordinators_only` for a coordinator's screen alone.
pub fn alert_new_questions(
    db: &crate::db::Database,
    seen: &mut HashMap<String, String>,
    prompts: &HashMap<String, String>,
    links: &HashMap<String, String>,
    machine: &str,
    coordinators_only: bool,
    ntfy: &dyn Fn(&str, &str, Option<&str>),
) -> QuestionAlerts {
    seen.retain(|seat, q| prompts.get(seat) == Some(q));
    let mut out = QuestionAlerts::default();
    let mut fresh: Vec<(&String, &String)> = prompts
        .iter()
        .filter(|(seat, q)| seen.get(*seat) != Some(*q) && is_seat(db, seat))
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
            None => format!(
                "{}\n( no link; on {}: tmux attach -t {} )",
                q, machine, seat
            ),
        };
        let by_coordinator = || {
            db.with_conn(|c| Ok(crate::db::directives::seat_is_coordinator(c, seat)))
                .unwrap_or(false)
        };
        if !coordinators_only || by_coordinator() {
            ntfy(&format!("{} asks: {}", seat, q), &body, link);
        }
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
                    .unwrap_or_else(|| format!("on {}: tmux attach -t {}", machine, seat))
            );
            let _ = db.post_notice(&coords, &[], seat, &text);
        }
        seen.insert(seat.clone(), q.clone());
        out.alerted.push((seat.clone(), q.clone(), coords));
    }
    out
}

/// Send a notice to the owner's phone by ntfy ( `url` the topic's, `TASK_GRAPH_NTFY_URL` ), as the Claude hooks do.
/// Whether ntfy took it.
pub fn send_ntfy(url: &str, title: &str, body: &str, click: Option<&str>) -> bool {
    let title = title.replace(['\n', '\r'], " ");
    let mut cmd = Command::new("curl");
    cmd.args([
        "-s",
        "-f",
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
    cmd.output().is_ok_and(|o| o.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_there_for_a_moment_is_none() {
        let look = |q: &str| HashMap::from([("a1-x".to_string(), q.to_string())]);
        let mut last = HashMap::new();
        assert!(standing(&mut last, look("Trust this folder?")).is_empty());
        assert!(standing(&mut last, HashMap::new()).is_empty());
        assert!(standing(&mut last, look("Run this?")).is_empty());
        assert_eq!(standing(&mut last, look("Run this?")), look("Run this?"));
        assert!(standing(&mut last, look("Another?")).is_empty());
    }

    #[test]
    fn a_codex_seats_link_is_whole_on_the_phone() {
        let base = Some("https://box.ts.net/");
        assert_eq!(
            absolute("/seat/a1-x", base).as_deref(),
            Some("https://box.ts.net/seat/a1-x")
        );
        assert_eq!(absolute("/seat/a1-x", None), None);
        let claude = "https://claude.ai/code/session_1";
        assert_eq!(absolute(claude, base).as_deref(), Some(claude));
    }

    #[test]
    fn the_phone_notice_names_the_seat_and_carries_its_link() {
        let q = "Unlock the Studio's keychain:\nsecurity unlock-keychain";
        let (title, body) =
            needs_supervisor_notice("sol1-box-alpha", q, Some("https://box/seat/s"));
        assert_eq!(
            title,
            "sol1-box-alpha needs you: Unlock the Studio's keychain: security unlock-keychain"
        );
        assert!(body.starts_with(q) && body.ends_with("https://box/seat/s"));
        assert!(
            needs_supervisor_notice("a", &"\u{e9}".repeat(300), None)
                .0
                .ends_with('\u{2026}')
        );
    }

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
    fn any_clients_pane_is_found_but_no_helpers() {
        let panes = "b1-x\thelper\t%7\nb1-x\tpy\t%6\nneon1-x\tagy\t%5\n";
        assert_eq!(super::seat_pane(panes, "b1-x").as_deref(), Some("%6"));
        assert_eq!(super::seat_pane(panes, "neon1-x").as_deref(), Some("%5"));
        assert_eq!(super::seat_pane(panes, "neon1"), None);
    }

    #[test]
    fn a_refused_link_is_known_until_the_next_look() {
        let v =
            serde_json::json!({ "screens": {}, "agy": { "t-down-v2": false, "t-up-v2": true } });
        super::note_seen("t-box", super::look_from(&v).unwrap().seen);
        let link = |id: &str| format!("https://antigravity.google.com/r/{id}");
        assert!(super::link_refused(&link("t-down-v2")));
        assert!(super::link_refused(&link("t-down-v2?p=c%2F1")));
        assert!(!super::link_refused(&link("t-up-v2")));
        assert!(!super::link_refused(
            "https://claude.ai/code/session_t-down-v2"
        ));
        super::note_seen("t-box", Default::default());
        assert!(!super::link_refused(&link("t-down-v2")));
    }

    #[test]
    fn a_companys_link_is_told_from_a_personal_one() {
        let v = serde_json::json!({ "screens": { "t-co1": "" }, "company": ["session_tco1"],
            "links": { "t-co1": "session_tco1", "t-co2": "session_tco2" } });
        super::note_seen("t-co-box", super::look_from(&v).unwrap().seen);
        let app = |id: &str| super::app_name(&format!("https://claude.ai/code/{id}"));
        assert_eq!(app("session_tco1"), "company app");
        assert_eq!(app("session_tco2"), "personal app");
        assert!(super::has_page("t-co1") && !super::has_page("t-co2"));
        let pool = |model: &str, link: &str| super::pool_name(Some(model), Some(link), None);
        let claude = |n: u8| format!("https://claude.ai/code/session_tco{n}");
        let agy = "https://antigravity.google.com/r/x-v2";
        assert_eq!(pool("claude-opus-5-6", &claude(1)), Some("claude_company"));
        assert_eq!(pool("claude-opus-5-6", &claude(2)), Some("claude"));
        assert_eq!(pool("gemini-4-neon", agy), Some("antigravity_gemini"));
        assert_eq!(
            pool("claude-sonnet-5-6", agy),
            Some("antigravity_claude_gpt")
        );
        assert_eq!(pool("gpt-6.3-astra", ""), Some("codex"));
        let stored = |p| super::pool_name(None, None, Some(p));
        assert_eq!(stored("claude_company"), Some("claude_company"));
        assert_eq!(super::pool_name(None, None, None), None);
    }

    /// The script itself, over the session files of two accounts.
    #[test]
    fn the_script_tells_the_companys_sessions() {
        let home = tempfile::tempdir().unwrap();
        for (folder, n) in [(".claude", 1), (".claude-company", 2)] {
            let dir = home.path().join(folder).join("sessions");
            std::fs::create_dir_all(&dir).unwrap();
            let s = serde_json::json!({ "name": format!("s{n}"), "updatedAt": 1, "bridgeSessionId": format!("session_{n}") });
            std::fs::write(dir.join("9.json"), s.to_string()).unwrap();
        }
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-c", include_str!("seat_screen.py")])
            .env("HOME", home.path())
            .env("TMUX_TMPDIR", home.path());
        let v = super::ask(cmd, &serde_json::json!({ "all": true })).unwrap();
        assert_eq!(v["company"], serde_json::json!(["session_2"]));
        assert_eq!(
            v["links"],
            serde_json::json!({ "s1": "session_1", "s2": "session_2" })
        );
    }

    /// The script itself, over logs like agy's.
    #[test]
    fn the_script_reads_which_links_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".gemini/antigravity-cli/log");
        std::fs::create_dir_all(&dir).unwrap();
        let id = |n: u8| format!("{n}1111111-1111-1111-1111-111111111111-v2");
        let log = |n: u8, tail: &[&str]| {
            let text: String = tail
                .iter()
                .map(|l| {
                    format!(
                        "I0101 01:00:00.000001 9 r.go:1] [remote-control-{}] {l}\n",
                        id(n)
                    )
                })
                .collect();
            std::fs::write(dir.join(format!("cli-{n}.log")), text).unwrap();
        };
        let (up, down) = (
            "Connection status: Connected",
            "Reconnection attempt 4 failed. Retrying in 5s...",
        );
        log(1, &[up, down, up, down]);
        log(2, &[up, down, up, "Applying refreshed keys"]);
        log(3, &["Applying refreshed keys"]);
        std::fs::write(
            dir.join("cli-4.log"),
            "I0101 01:00:00.0 9 s.go:1] no remote control\n",
        )
        .unwrap();
        let mut cmd = std::process::Command::new("python3");
        cmd.args(["-c", include_str!("seat_screen.py")])
            .env("HOME", home.path());
        let v = super::ask(cmd, &serde_json::json!({ "agy": true })).unwrap();
        assert_eq!(
            v["agy"],
            serde_json::json!({ (id(1)): false, (id(2)): true, (id(3)): true })
        );
    }

    #[test]
    fn a_running_process_is_told_from_one_which_ended() {
        assert!(super::process_runs(std::process::id().into()));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        assert!(!super::process_runs(child.id().into()));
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

    #[test]
    fn a_menus_field_keeps_its_spaces_and_only_known_keys_are_pressed() {
        assert_eq!(super::printable(" a\n b\u{1b}"), " a  b ");
        for refused in ["C-c", "C-d", "kill-server", ""] {
            assert!(!super::KEYS.contains(&refused));
            assert!(!super::press("no-such-pane", refused));
        }
        assert!(
            ["Tab", "BTab", "Space", "Left"]
                .iter()
                .all(|k| super::KEYS.contains(k))
        );
    }

    // Screens read from live probe seats on 2026-12-18.
    const CLAUDE_ASK: &str = "\u{276f} Use the AskUserQuestion tool to ask me.\n\u{2500}\u{2500}\u{2500}\n  Ask \u{b7} Color\n  Should the color be red or blue?\n  \u{276f} 1. Red\n       Use red as the color.\n    2. Blue\n    3. Type something else\n  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel\n";
    const CLAUDE_MENU: &str = "  Claude in Chrome extension detected\n  Claude will use your Chrome browser by default.\n  \u{276f} No, keep browser tools off\n    Yes, use my browser\n  enter to confirm \u{b7} esc to keep browser tools off\n";
    const AGY_PERMISSION: &str = "> Run the shell command: ls -la\nCommand\n\u{2500}\u{2500}\nRequesting permission for:\n   ls -la\nRun this command?\n> 1. Yes, run command\n  2. Yes, and always allow in this conversation\n  4. No, cancel\n  \u{2191}/\u{2193} Navigate \u{b7} tab Amend \u{b7} ctrl+g edit/expand command\nesc to cancel        accept-edits \u{b7} Gemini Neon \u{b7} medium \u{b7} \u{2691} 1 needs you \u{b7} alt+[ agents\n";
    const AGY_QUESTION: &str = "? Should the color be red or blue?\nQuestion\nQuestion 1/1: Should the color be red or blue?\n> 1. Red\n  2. Blue\n  3. Write-in...\n  \u{2191}/\u{2193} Navigate \u{b7} enter Select \u{b7} esc Skip\nesc to cancel   auto \u{b7} Gemini Neon \u{b7} medium \u{b7} \u{2691} 1 needs you\n";
    const CLAUDE_IDLE: &str = "\u{2733} Worked for 19s\n\u{2500}\u{2500}\n\u{276f}             \n\u{2500}\u{2500}\n  Opus 5.5 | ctx 22%\n  \u{23f5}\u{23f5} bypass permissions on \u{b7} 1 shell \u{b7} \u{2193} to manage\n";
    const AGY_WORKING: &str = "\u{25cb} Running (cmake --build ...) (ctrl+o to expand)\n  Still compiling.\n\u{2500}\u{2500}\n>\n\u{2500}\u{2500}\n? for shortcuts      auto \u{b7} Gemini Neon \u{b7} medium \u{b7} 3 task(s) \u{b7} /tasks\n";

    // Read from Codex 0.180.0 on 2026-12-24.
    const CODEX_APPROVAL: &str = "\u{203a} Run touch hello.txt\n    \u{25b8} Running touch hello.txt\n  Would you like to run the following command?\n  Environment: local\n  $ touch hello.txt\n\u{203a} 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `touch hello.txt` (p)\n  3. No, and tell Codex what to do differently (esc)\n  Press enter to confirm or esc to cancel\n";
    const CODEX_TRUST: &str = "  Folder access\n  Trust this folder?\n\u{203a} 1. Trust and continue\n  2. Back to Agent Command Center\n  enter continue \u{b7} esc back \u{b7} ^c quit\n";

    #[test]
    fn finds_a_codex_question() {
        assert_eq!(
            find_prompt(CODEX_APPROVAL).as_deref(),
            Some("Run this command? touch hello.txt")
        );
        assert_eq!(
            find_prompt(CODEX_TRUST).as_deref(),
            Some("Trust this folder?")
        );
    }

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

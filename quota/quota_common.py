"""Shared by quota-poller, quota-hook, quota-signal and the tests: readings, the policy, the directives, settings,
seats and the task-graph sync.

Python 3.9 or later, standard library only: no `X | Y` types, no `match`.
"""
import base64
import datetime
import fnmatch
import json
import os
import re
import socket
import time

# Claude ( Claude Code ), OpenAI ( Codex CLI, David 2026-12-24 ) and Gemini ( Antigravity, whose one account has two pools ).
POOLS = ("claude", "claude_company", "codex", "antigravity_claude_gpt", "antigravity_gemini")
# Claude Code keeps each account in a folder of its own ( $CLAUDE_CONFIG_DIR ): each is a pool ( David, 2026-12-31 ).
CLAUDE_FOLDERS = {"claude": ".claude", "claude_company": ".claude-company"}
WINDOWS = ("five_hour", "weekly")
# A pool's weekly limit of one model ( `weekly_fable` ): shown, never judged - it stops that model, not the pool.
MODEL_WEEK = "weekly_"
WINDOW_SECONDS = {"five_hour": 5 * 3600, "weekly": 7 * 86400}

# Worst first. STALE and UNKNOWN are "we do not know": never treated as healthy, never a reason to stop.
SEVERITY = {"STAND_DOWN": 4, "WIND_DOWN": 3, "STALE": 2, "UNKNOWN": 1, "OK": 0}

# Where the poller keeps its state ( history.jsonl, last.json, settings.json, status.* ): the --dir flag, else this
#  environment variable, else DEFAULT_STATE_DIR. The task-graph dashboard reads the same variable and default.
STATE_DIR_ENV = "TASK_GRAPH_QUOTA_DIR"
DEFAULT_STATE_DIR = "~/.local/share/quota-poller"

DEFAULT_POLICY = {
    # A pool is spent, not saved: what matters is whether it lasts to its reset at the rate it is being used, not
    # how much of it is left. 3% with three hours to the reset may last the hours.
    "rate_minutes": 45,              # the burn rate is the readings' slope over this many minutes
    "rate_min_span_minutes": 15,     # ... once they span this much; before that, the window's average
    "rate_long_minutes": 180,        # too few readings for that ( sparse Claude readings ): the slope over this
    "rate_long_min_span_minutes": 60,  # ... once they span this much. The week's average knows nothing of the
                                     # last hours, and reads far too low after a quiet start
    "shown_rates": [[30, 15], [60, 20], [180, 60]],  # the burn rates shown: the slope over each many minutes, once
                                     # the readings span the second number; and when each would empty the window.
                                     # The shortest first, to see a change of load soon
    "rate_min_elapsed_minutes": 30,  # the window's average is used only once this much of the window has passed
    "wind_down_minutes": 30,         # projected empty within this, before the reset: WIND_DOWN
    "stand_down_minutes": 10,        # projected empty within this, before the reset: STAND_DOWN
    "stand_down_pct_credits": 1,     # the stand-down mark a pool gets when the settings page gives none: 1 % where
    "stand_down_pct_no_credits": 2,  # credit use is allowed ( a hand-off that overruns goes on credits ), else 2 %
    "no_rate_wind_down_pct": 10,     # with no rate to judge by: WIND_DOWN under this
    "no_rate_stand_down_pct": 3,     # ... and STAND_DOWN under this
    "stale_minutes": 30,             # a reading older than this is STALE
    "ease_polls": 3,                 # a pool's WIND_DOWN or STAND_DOWN eases only after this many polls in a row
                                     # judge it milder: Antigravity's figure bounces ( 1.54, 0.55, 1.31 % in four
                                     # minutes, 2026-12-19 ). Getting stricter takes one poll
    "stand_up_hold_minutes": 60,     # a STAND_UP directive stays listed this long after the pool recovers
    "signal_default_hours": 5,       # a reported quota error counts this long unless it says until when
    "history_days": 8,               # the poller keeps its readings this long ( history.jsonl )
}

def state_dir(given=None):
    """The poller's state directory: `given` ( the --dir flag ), else $TASK_GRAPH_QUOTA_DIR, else
    ~/.local/share/quota-poller. Always absolute, `~` expanded."""
    d = given or os.environ.get(STATE_DIR_ENV) or DEFAULT_STATE_DIR
    return os.path.abspath(os.path.expanduser(d))


def config_path(given=None, sdir=None):
    """The config file: `given` ( --config ), else $QUOTA_CONFIG, else config.json in the state directory. The file
    need not exist: every key has a default."""
    return os.path.abspath(os.path.expanduser(given or os.environ.get("QUOTA_CONFIG")
                                              or os.path.join(sdir or state_dir(), "config.json")))


def status_path(sdir=None):
    """The status file the hook and the status line read: $QUOTA_STATUS_FILE, else status.json in the state
    directory."""
    return os.path.expanduser(os.environ.get("QUOTA_STATUS_FILE") or os.path.join(sdir or state_dir(), "status.json"))


def quota_now_path():
    """Where the status line writes this machine's reading of the account this session runs on."""
    return os.environ.get("QUOTA_NOW_FILE") or os.path.join(
        os.environ.get("CLAUDE_CONFIG_DIR") or os.path.expanduser(os.path.join("~", ".claude")), "quota-now.json")


def claude_pool():
    """The pool of the account this session runs on, by its $CLAUDE_CONFIG_DIR."""
    folder = os.path.basename(os.path.normpath(os.environ.get("CLAUDE_CONFIG_DIR") or ".claude"))
    return next((p for p, f in CLAUDE_FOLDERS.items() if f == folder), "claude")


def effective_policy(cfg):
    policy = dict(DEFAULT_POLICY)
    policy.update((cfg or {}).get("policy") or {})
    return policy


# The settings page's: when each pool's seats wind down and stand down, whether its credits may be used, whether
#  the burn rate's time limit applies, a manual override, and a pool's reserve for coordinators. Kept in the poller's state directory
#  ( settings.json ), written by the task-graph dashboard's Settings page, read each poll, and copied into
#  status.json so a status shows what was in force. The dashboard's port ( src/dashboard/quota_settings.rs ) checks
#  the file field for field as clean_settings does: change both together.
SETTINGS_FILE = "settings.json"
POOL_SETTING_KEYS = {
    "wind_down_pct": "WIND_DOWN at or under this %% left, whatever the rate ( empty: none )",
    "stand_down_pct": "STAND_DOWN at or under this %% left, whatever the rate ( empty: 1 with credits allowed, else "
                      "2; 0: none, run into credits )",
    "wind_down_minutes": "WIND_DOWN when the burn rate empties the pool within this many minutes, before its reset",
    "stand_down_minutes": "STAND_DOWN when it empties within this many minutes",
    "worker_reserve_pct": "workers ( every seat but the coordinators ) stand down at or under this %% left, so the "
                          "coordinators keep the rest ( empty: none )",
    "allow_credits": "credit use is allowed on this pool: its stand-down mark is 1 %% by default, else 2 %%",
    "time_limit": "the burn rate's time limit: wind down and stand down when it empties the pool within the "
                  "minutes below ( default on )",
}
DEFAULT_SETTINGS = {
    "schema": 1,
    # Where coordinators run on Claude, its workers stop first so the coordinators never run dry.
    "pools": {"claude": {"worker_reserve_pct": 25}},
    "overrides": {},
}


def load_settings(path):
    """settings.json, whole and checked: unknown keys dropped, numbers as numbers, an empty value as none."""
    raw = load_json(path, None)
    return clean_settings(raw if isinstance(raw, dict) else DEFAULT_SETTINGS)


def clean_settings(raw):
    out = {"schema": 1, "pools": {}, "overrides": {}}
    for p, ps in ((raw or {}).get("pools") or {}).items():
        if p not in POOLS or not isinstance(ps, dict):
            continue
        c = {}
        for k in ("wind_down_pct", "stand_down_pct", "worker_reserve_pct", "wind_down_minutes", "stand_down_minutes"):
            v = ps.get(k)
            if v is None or v == "":
                continue
            try:
                v = float(v)
            except (TypeError, ValueError):
                continue
            if v >= 0:
                c[k] = int(v) if v == int(v) else v
        for k in ("allow_credits", "time_limit"):
            if k in ps:
                c[k] = bool(ps[k]) and ps[k] not in ("0", "false", "off", "")
        if c:
            out["pools"][p] = c
    for p, ov in ((raw or {}).get("overrides") or {}).items():
        if (p in POOLS or p == "*") and isinstance(ov, dict) and ov.get("state") in SEVERITY:
            out["overrides"][p] = {k: ov[k] for k in ("state", "until", "reason") if ov.get(k) not in (None, "")}
    return out


def settings_path(where=None):
    """settings.json in the state directory. `where`: a state directory, or None for the resolved one."""
    if isinstance(where, dict):          # an older caller's config dict
        where = where.get("state_dir")
    return os.path.join(state_dir(where), SETTINGS_FILE)


def save_settings(path, raw):
    """Checks raw as load_settings does and writes it whole; returns what was written."""
    clean = clean_settings(raw)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    write_atomic(path, json.dumps(clean, indent=1, sort_keys=True) + "\n")
    return clean


def pool_policy(policy, settings, pool):
    """The policy of one pool: the config's, with the settings page's numbers of that pool over it. Its stand-down
    mark, when the page gives none, is the config's for a pool whose credits may be used, or for one whose may not."""
    out = dict(policy)
    ps = ((settings or {}).get("pools") or {}).get(pool) or {}
    for k, v in ps.items():
        if k in ("wind_down_pct", "stand_down_pct", "wind_down_minutes", "stand_down_minutes", "worker_reserve_pct",
                 "allow_credits", "time_limit"):
            out[k] = v
    if out.get("stand_down_pct") is None:
        out["stand_down_pct"] = policy["stand_down_pct_credits" if ps.get("allow_credits") else
                                       "stand_down_pct_no_credits"]
    return out


def least_left(pool_status):
    """The least % left of a pool's windows which have a reading, or None."""
    left = [w["remaining_pct"] for w in (pool_status.get(x) for x in WINDOWS) if w and w.get("remaining_pct") is not None]
    return min(left) if left else None


def short_host(name=None):
    return (name or socket.gethostname()).split(".")[0].lower()


def now_s():
    return int(time.time())


def iso(t):
    if t is None:
        return None
    return datetime.datetime.fromtimestamp(t, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_time(v):
    """Epoch seconds from epoch seconds, epoch milliseconds or an ISO-8601 text; None if absent."""
    if v is None or v == "":
        return None
    if isinstance(v, (int, float)):
        return int(v / 1000) if v > 1e11 else int(v)
    s = str(v).strip()
    if s.isdigit():
        return parse_time(int(s))
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    d = datetime.datetime.fromisoformat(s)
    if d.tzinfo is None:
        d = d.replace(tzinfo=datetime.timezone.utc)
    return int(d.timestamp())


def first_json_object(text):
    """The first JSON object in text which may have other lines around it; None if there is none."""
    dec = json.JSONDecoder()
    i = text.find("{")
    while i >= 0:
        try:
            obj, _ = dec.raw_decode(text[i:])
            if isinstance(obj, dict):
                return obj
        except ValueError:
            pass
        i = text.find("{", i + 1)
    return None


# ---------------------------------------------------------------- readings

def reading(pool, window, remaining_pct, resets_at, observed_at, host, source):
    return {"pool": pool, "window": window, "remaining_pct": round(float(remaining_pct), 2),
            "resets_at": resets_at, "observed_at": observed_at, "host": host, "source": source}


def claude_readings(quota_now, host, pool="claude"):
    """Readings of a Claude pool from a quota-now.json record ( written by quota-statusline )."""
    out = []
    if not isinstance(quota_now, dict):
        return out
    rl = quota_now.get("rate_limits") or {}
    at = parse_time(quota_now.get("written_at"))
    for key, window in (("five_hour", "five_hour"), ("seven_day", "weekly")):
        w = rl.get(key)
        if isinstance(w, dict) and w.get("used_percentage") is not None:
            out.append(reading(pool, window, 100.0 - float(w["used_percentage"]),
                               parse_time(w.get("resets_at")), at, quota_now.get("host") or host, "statusline"))
    return out


USAGE_LINE = re.compile(r"^Current (session|week)(?: \(([^)]*)\))?: *([0-9.]+)% used(?:.*?resets ([^\n]*))?", re.M)
USAGE_RESET = re.compile(r"(?:([A-Z][a-z]{2}) (\d{1,2})(?:, (\d{4}))?(?:,| at) *)?(\d{1,2})(?::(\d\d))? *([ap]m) *\(([^)]+)\)", re.I)


def usage_reset(text, now):
    """Epoch seconds of `/usage`'s "Dec 28, 9am ( zone )", "Jan 4, 2027, 9am ( zone )" ( a date of another year ) or
    "9:30pm ( zone )": the first such time after now."""
    m = USAGE_RESET.search(text or "")
    if not m:
        return None
    try:
        import zoneinfo
        tz = zoneinfo.ZoneInfo(m.group(7).strip())
        here = datetime.datetime.fromtimestamp(now, tz)
        t = here.replace(hour=int(m.group(4)) % 12 + (12 if m.group(6).lower() == "pm" else 0),
                         minute=int(m.group(5) or 0), second=0, microsecond=0)
        if m.group(1):
            t = t.replace(month=MONTHS.index(m.group(1).lower()) + 1, day=int(m.group(2)))
            if m.group(3):
                t = t.replace(year=int(m.group(3)))
            elif t < here - datetime.timedelta(days=1):
                t = t.replace(year=t.year + 1)
        elif t < here:
            t += datetime.timedelta(days=1)
        return int(t.timestamp())
    except (ImportError, ValueError, KeyError):   # an unknown zone ( ZoneInfoNotFoundError is a KeyError ) or day
        return None


MONTHS = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]


def usage_readings(text, host, now, pool="claude"):
    """Readings of a Claude pool from the text of Claude Code's `/usage`. A week of one model ( "Current week
    (Fable)" ) is the window `weekly_fable`: Claude Code gives it nowhere else, its status line not either."""
    out = []
    for kind, scope, used, resets in USAGE_LINE.findall(text or ""):
        if kind == "session":
            window = "five_hour"
        elif scope.lower() in ("", "all models"):
            window = "weekly"
        else:
            window = MODEL_WEEK + re.sub(r"[^a-z0-9]+", "_", scope.lower()).strip("_")
        out.append(reading(pool, window, 100.0 - float(used), usage_reset(resets, now), now, host, "usage"))
    return out


def codex_readings(result, host, now):
    """The answer of Codex's own server to `account/rateLimits/read` -> readings. A window is known by its length, as a
    plan may have the week alone; a limit beside the account's own ( one model's ) is shown as a weekly_<name>."""
    out = []
    limits = (result or {}).get("rateLimitsByLimitId") or {"codex": (result or {}).get("rateLimits") or {}}
    for lid, lim in sorted(limits.items()):
        for w in (lim.get("primary"), lim.get("secondary")):
            if not w or w.get("usedPercent") is None:
                continue
            window = "weekly" if (w.get("windowDurationMins") or 0) >= 1440 else "five_hour"
            if lid != "codex":
                if window != "weekly":
                    continue
                window = MODEL_WEEK + re.sub(r"[^a-z0-9]+", "_", (lim.get("limitName") or lid).lower()).strip("_")
            out.append(reading("codex", window, max(0.0, 100.0 - float(w["usedPercent"])), w.get("resetsAt"), now, host,
                               "codex app-server"))
    return out


def agy_pool_of(group_name, bucket_id):
    b = (bucket_id or "").lower()
    g = (group_name or "").lower()
    if b.startswith("gemini") or "gemini" in g:
        return "antigravity_gemini"
    if b.startswith("3p") or "claude" in g or "gpt" in g:
        return "antigravity_claude_gpt"
    return None


def agy_window_of(window, bucket_id, name):
    s = " ".join(x or "" for x in (window, bucket_id, name)).lower()
    if "week" in s:
        return "weekly"
    if "5h" in s or "five" in s:
        return "five_hour"
    return None


def agy_readings(text, host, observed_at):
    """( readings, error ) from the output of `agy usage --json` ( schema: samples/agy-usage.json )."""
    obj = first_json_object(text or "")
    if obj is None:
        msg = (text or "").strip().splitlines()
        return [], (msg[-1] if msg else "no output")[:200]
    if obj.get("status") not in (None, "SUCCESS"):
        return [], ("agy status %s: %s" % (obj.get("status"), str(obj.get("response") or "")[:150]))
    data = ((obj.get("command") or {}).get("data")) or {}
    out = []
    for g in data.get("groups") or []:
        for b in g.get("buckets") or []:
            pool = agy_pool_of(g.get("name"), b.get("id"))
            window = agy_window_of(b.get("window"), b.get("id"), b.get("name"))
            if not pool or not window:
                continue
            if b.get("remaining_fraction") is not None:
                rem = 100.0 * float(b["remaining_fraction"])
            elif b.get("remaining_percent") is not None:
                rem = float(b["remaining_percent"])
            elif b.get("remaining") is not None and b.get("limit"):
                rem = 100.0 * float(b["remaining"]) / float(b["limit"])   # a count, should a bucket give one
            else:
                continue
            out.append(reading(pool, window, rem, parse_time(b.get("reset_time")), observed_at, host, "agy"))
    if not out:
        return [], "agy gave no buckets"
    return out, None


def newest(readings):
    """The newest reading of each ( pool, window )."""
    best = {}
    for r in readings:
        k = (r["pool"], r["window"])
        if k not in best or (r["observed_at"] or 0) > (best[k]["observed_at"] or 0):
            best[k] = r
    return best


# ---------------------------------------------------------------- policy

def same_period(a, b):
    """Two readings of one window are of the same period when their resets agree ( agy's drift by seconds )."""
    if a.get("resets_at") is None or b.get("resets_at") is None:
        return a.get("resets_at") is None and b.get("resets_at") is None
    return abs(a["resets_at"] - b["resets_at"]) <= 300


# A rise of this many points within one period is a refill, given early with the reset's time left as it was ( Gemini on
#  2026-12-24, Claude on 2026-12-25 ); a smaller one is two machines' readings disagreeing.
REFILL_PTS = 10


def since_refill(r, history):
    """( this period's readings up to r, oldest first, from its last refill on; whether there was a refill )."""
    pts = [h for h in (history or ()) if h["pool"] == r["pool"] and h["window"] == r["window"] and same_period(h, r)]
    pts = sorted({h["observed_at"] or 0: h for h in pts + [r]}.values(), key=lambda h: h["observed_at"] or 0)
    for i in range(len(pts) - 1, 0, -1):
        if pts[i]["remaining_pct"] - pts[i - 1]["remaining_pct"] >= REFILL_PTS:
            return pts[i:], True
    return pts, False


def slope_over(r, history, now, minutes, min_span_minutes):
    """( percentage points an hour, basis ): the least-squares slope of this period's readings over the last
    `minutes`, once they span `min_span_minutes`; else None."""
    pts = [h for h in since_refill(r, history)[0] if (h["observed_at"] or 0) >= now - minutes * 60 or h is r]
    if len(pts) < 2 or pts[-1]["observed_at"] - pts[0]["observed_at"] < min_span_minutes * 60:
        return None
    ts = [(h["observed_at"] - pts[0]["observed_at"]) / 3600.0 for h in pts]
    ys = [h["remaining_pct"] for h in pts]
    mt, my = sum(ts) / len(ts), sum(ys) / len(ys)
    var = sum((t - mt) ** 2 for t in ts)
    slope = sum((t - mt) * (y - my) for t, y in zip(ts, ys)) / var
    return max(0.0, -slope), "last %d min, %d readings" % (
        round((pts[-1]["observed_at"] - pts[0]["observed_at"]) / 60.0), len(pts))


def shown_rates(r, history, now, policy):
    """The burn rates shown for one window: for each of policy's shown_rates, its minutes, the rate ( None with
    too few readings ), and, at that rate, the seconds until empty and the seconds by which that is after the
    reset ( negative: empty before it )."""
    out = []
    for minutes, min_span in policy.get("shown_rates") or ():
        f = slope_over(r, history, now, minutes, min_span)
        e = {"minutes": minutes, "rate_pct_per_hour": None if f is None else round(f[0], 2)}
        if f and f[0] > 0:
            e["empty_in_s"] = int(r["remaining_pct"] / f[0] * 3600)
            if r.get("resets_at"):
                e["after_reset_s"] = now + e["empty_in_s"] - r["resets_at"]
        out.append(e)
    return out


def burn_rate(r, history, now, policy):
    """( percentage points an hour, basis ) at which a window is being used; ( None, why ) if it can't be told.
    The faster of the recorded readings' slopes over the last rate_minutes and rate_long_minutes, of this period
    only; else the window's average ( used over elapsed ), which knows nothing of the last hour."""
    found = [f for f in (slope_over(r, history, now, policy[span_key], policy[min_key])
                         for span_key, min_key in (("rate_minutes", "rate_min_span_minutes"),
                                                   ("rate_long_minutes", "rate_long_min_span_minutes"))) if f]
    if found:
        # The faster of the two: the short slope catches a burst, the long one sparse, coarse readings ( two 1%
        # steps 30 min apart read 2%/h while 3%/h was spent ).
        return max(found, key=lambda f: f[0])
    if r.get("resets_at") and not since_refill(r, history)[1]:   # after a refill the window's start says nothing
        length = WINDOW_SECONDS.get(r["window"], WINDOW_SECONDS["weekly"])
        elapsed = now - (r["resets_at"] - length)
        if policy["rate_min_elapsed_minutes"] * 60 <= elapsed < length:
            return (100.0 - r["remaining_pct"]) / (elapsed / 3600.0), "the window's average"
    return None, "no rate yet"


def hm(seconds):
    m = int(max(0, seconds) // 60)
    if m >= 24 * 60:
        return "%dd %dh" % (m // 1440, m // 60 % 24)
    return "%dh%02d" % (m // 60, m % 60) if m >= 60 else "%d min" % m


def judge_window(r, now, policy, history=None):
    """( state, reason, facts ) of one window's newest reading. facts: the rate and when it runs out."""
    if r is None:
        return "UNKNOWN", "no reading", {}
    age = now - (r["observed_at"] or 0)
    if r.get("resets_at") and r["resets_at"] <= now:
        return "STALE", "the window reset at %s; no reading since" % iso(r["resets_at"]), {}
    if age > policy["stale_minutes"] * 60:
        return "STALE", "reading %d min old" % (age // 60), {}
    rem = r["remaining_pct"]
    rate, basis = burn_rate(r, history, now, policy)
    facts = {"rate_pct_per_hour": None if rate is None else round(rate, 2), "rate_basis": basis,
             "rates": shown_rates(r, history, now, policy)}
    resets = r.get("resets_at")
    # When it runs out is told whatever the settings say: the time limit switched off only keeps it from standing down.
    # Not being used, or so slowly that it would outlast a year ( and its date the calendar ): no such time.
    empties = now + int(rem / rate * 3600) if rate and rate > 0 and rem / rate <= 24 * 365 else None
    if empties:
        facts["empties_at"] = empties
        facts["empties_at_iso"] = iso(empties)
    if rate is not None:
        facts["lasts_to_reset"] = empties is None or bool(resets and empties >= resets)
    # The stand-down mark ( pool_policy's; 0: none - the pool runs into its credits ).
    sd = policy.get("stand_down_pct")
    if sd is None:
        sd = policy.get("stand_down_pct_credits" if policy.get("allow_credits") else "stand_down_pct_no_credits")
    if sd and rem <= sd:
        return "STAND_DOWN", "%.2f%% left: at the stand-down mark of %s%%" % (rem, sd), facts
    if policy.get("wind_down_pct") is not None and rem <= policy["wind_down_pct"]:
        return "WIND_DOWN", "%.2f%% left: at the wind-down mark of %s%%" % (rem, policy["wind_down_pct"]), facts
    if policy.get("time_limit") is False:
        return "OK", "%.2f%% left; the time limit is off" % rem, facts
    if rate is None:
        if rem < policy["no_rate_stand_down_pct"]:
            return "STAND_DOWN", "%.2f%% left, no rate yet" % rem, facts
        if rem < policy["no_rate_wind_down_pct"]:
            return "WIND_DOWN", "%.2f%% left, no rate yet" % rem, facts
        return "OK", "%.2f%% left, no rate yet" % rem, facts
    if empties is None:
        return "OK", "%.2f%% left, not being used" % rem, facts
    if resets and empties >= resets:
        return "OK", "%.2f%% left at %.1f%%/h: lasts to the reset ( %s of use left, reset in %s )" % (
            rem, rate, hm(empties - now), hm(resets - now)), facts
    left = empties - now
    why = "%.2f%% left at %.1f%%/h ( %s ): empty in %s, %s before the reset" % (
        rem, rate, basis, hm(left), hm(resets - empties) if resets else "?")
    if left <= policy["stand_down_minutes"] * 60:
        return "STAND_DOWN", why, facts
    if left <= policy["wind_down_minutes"] * 60:
        return "WIND_DOWN", why, facts
    return "OK", why, facts


def judge_pool(pool, windows, signals, override, now, policy, history=None):
    """A pool's status. windows: {window: newest reading or None}. The weekly window outranks the 5-hour one:
    on a tie of severity it is the weekly window's reason that is given."""
    judged = {w: judge_window(windows.get(w), now, policy, history) for w in WINDOWS}
    if any(windows.get(w) for w in WINDOWS):
        # A window with no reading is one the source leaves out ( Claude Code gives no 5-hour window on some
        # plans, and drops a window once it resets ): it says nothing, so it may not outrank one that does.
        for w in WINDOWS:
            if windows.get(w) is None:
                judged[w] = ("OK", "no such window", {})
    order = sorted(WINDOWS, key=lambda w: (SEVERITY[judged[w][0]], w == "weekly"), reverse=True)
    lead = order[0]
    state, reason = judged[lead][:2]
    until = None
    if state in ("WIND_DOWN", "STAND_DOWN"):
        resets = [windows[w]["resets_at"] for w in WINDOWS
                  if judged[w][0] in ("WIND_DOWN", "STAND_DOWN") and windows.get(w) and windows[w].get("resets_at")]
        until = max(resets) if resets else None
        reason = "%s: %s" % ("weekly" if lead == "weekly" else "5-hour", reason)
    for s in signals:
        if s.get("pool") == pool and (s.get("until") or 0) > now:
            state = "STAND_DOWN"
            reason = "quota error reported on %s at %s%s" % (s.get("host"), iso(s.get("at")),
                                                                   (": " + s["note"]) if s.get("note") else "")
            until = max(until or 0, s["until"])
    forced = False
    if override and (override.get("until") is None or override["until"] > now) and override.get("state") in SEVERITY:
        state = override["state"]
        reason = "manual override%s" % ((": " + override["reason"]) if override.get("reason") else "")
        until = override.get("until")
        forced = True
    out = {"state": state, "reason": reason, "until": until, "until_iso": iso(until), "forced": forced}
    for w in WINDOWS:
        r = windows.get(w)
        out[w] = None if r is None else {
            "remaining_pct": r["remaining_pct"], "resets_at": r.get("resets_at"), "resets_at_iso": iso(r.get("resets_at")),
            "state": judged[w][0], "reason": judged[w][1], "host": r["host"],
            "reading_age_s": max(0, now - (r["observed_at"] or 0))}
        if r is not None:
            out[w].update(judged[w][2])
    for w, r in sorted(windows.items()):
        if w.startswith(MODEL_WEEK) and r and not (r.get("resets_at") and r["resets_at"] <= now):
            rate, basis = burn_rate(r, history, now, policy)
            out[w] = {"remaining_pct": r["remaining_pct"], "resets_at": r.get("resets_at"),
                      "resets_at_iso": iso(r.get("resets_at")), "host": r["host"],
                      "reading_age_s": max(0, now - (r["observed_at"] or 0)),
                      "rate_pct_per_hour": None if rate is None else round(rate, 2), "rate_basis": basis,
                      "rates": shown_rates(r, history, now, policy)}
            if rate and r["remaining_pct"] / rate <= 24 * 365:
                out[w]["empties_at"] = now + int(r["remaining_pct"] / rate * 3600)
    return out


def hold_easing(cur, prev, now, polls):
    """`cur`, a pool's status this poll, held at `prev`'s WIND_DOWN or STAND_DOWN until `polls` polls in a row judge
    it milder ( David, 2026-12-19 ). Getting stricter is at once; so is easing on a manual override, or once the
    window that caused the state has reset. `cur["easing"]`: the milder polls counted so far."""
    cur = dict(cur)
    cur.pop("easing", None)
    if not prev or cur.get("forced") or polls <= 1:
        return cur
    held = prev.get("state")
    if held not in ("WIND_DOWN", "STAND_DOWN") or SEVERITY[cur["state"]] >= SEVERITY[held]:
        return cur
    if prev.get("until") and prev["until"] <= now:
        return cur
    n = int(prev.get("easing") or 0) + 1
    if n >= polls:
        return cur
    cur.update({"state": held, "until": prev.get("until"), "until_iso": iso(prev.get("until")), "easing": n,
                "reason": "%s - held at %s: %d of %d polls milder" % (cur["reason"], held, n, polls)})
    return cur


def directives(pools, previous_pools, now, policy, settings=None, workers=None):
    """The directives of this poll; STAND_UP is carried while the hold lasts ( its start in pools[p]['stand_up_since'] ).
    settings: the settings page's ( the worker reserve ). workers: { pool: [ the names of that pool's seats which are
    not coordinators ] } - a pool at its worker reserve stands each of them down by name, the coordinators not. Work
    does not move by itself: the coordinators stand a pool's seats down and start seats on another in the same trees."""
    out = []
    for p in POOLS:
        st = pools.get(p)
        if st is None:
            continue
        prev = (previous_pools or {}).get(p) or {}
        reserve = pool_policy(policy, settings, p).get("worker_reserve_pct")
        left = least_left(st)
        if (st["state"] not in ("WIND_DOWN", "STAND_DOWN") and reserve is not None and left is not None
                and left <= reserve):
            why = "%s at %.2f%% left, at its reserve for coordinators of %s%%: workers stand down" % (p, left, reserve)
            low = [st[w] for w in WINDOWS if st.get(w) and st[w].get("remaining_pct") is not None
                   and st[w]["remaining_pct"] <= reserve]
            until = max((w.get("resets_at_iso") for w in low if w.get("resets_at_iso")), default=None)
            for name in sorted((workers or {}).get(p) or []):
                out.append({"target": name, "pool": p, "action": "STAND_DOWN", "reason": why, "until": until})
            continue
        if st["state"] in ("WIND_DOWN", "STAND_DOWN"):
            out.append({"target": "*", "pool": p, "action": st["state"], "reason": st["reason"], "until": st["until_iso"]})
        elif st["state"] == "OK":
            since = None
            if prev.get("state") in ("WIND_DOWN", "STAND_DOWN"):
                since = now
            elif prev.get("stand_up_since") and now - prev["stand_up_since"] < policy["stand_up_hold_minutes"] * 60:
                since = prev["stand_up_since"]
            if since:
                st["stand_up_since"] = since
                out.append({"target": "*", "pool": p, "action": "STAND_UP", "since": iso(since),
                            "reason": "%s is OK again: %s" % (p, st["reason"])})
    return out


def read_history(path):
    hist = []
    try:
        with open(path, encoding="utf-8") as f:
            for line in f:
                try:
                    hist.append(json.loads(line))
                except ValueError:
                    pass
    except OSError:
        pass
    return hist


def record_history(path, readings, now, days, write=True):
    """Add this poll's readings to the record ( a JSON line a reading ), drop what is older than days, and give
    back the whole record: the burn rate is read from it, and the dashboard's Quota page draws it.
    write=False: the same answer, the file left as it is."""
    hist = read_history(path)
    seen = {(h["pool"], h["window"], h["observed_at"], h.get("host")) for h in hist}
    for r in readings:
        k = (r["pool"], r["window"], r["observed_at"], r.get("host"))
        if r.get("observed_at") and k not in seen:
            seen.add(k)
            hist.append({x: r.get(x) for x in ("pool", "window", "remaining_pct", "resets_at", "observed_at", "host", "source")})
    hist = [h for h in hist if (h.get("observed_at") or 0) >= now - days * 86400]
    hist.sort(key=lambda h: h["observed_at"])
    if write:
        write_atomic(path, "".join(json.dumps(h, sort_keys=True) + "\n" for h in hist))
    return hist


def drop_outdated(readings, history):
    """`readings` without the status lines' that tell of the past: a session draws its status line again with the limits
    of its own last answer, but with the time of now. Such a one is of an earlier period than one already known, or has
    more left than was read since the last `/usage`, which asks the service itself and so alone may show a refill."""
    def outdated(r):
        if r.get("source") != "statusline":
            return False
        known = [h for h in list(history or ()) + readings if h is not r and h["pool"] == r["pool"] and h["window"] == r["window"]]
        if r.get("resets_at") and any((h.get("resets_at") or 0) > r["resets_at"] + 300 for h in known):
            return True
        known = [h for h in known if same_period(h, r)]
        asked = max((h["observed_at"] or 0 for h in known if h.get("source") == "usage"), default=None)
        if asked is None or (r["observed_at"] or 0) < asked:
            return False
        # One point: each source rounds for itself.
        return r["remaining_pct"] > min(h["remaining_pct"] for h in known if (h["observed_at"] or 0) >= asked) + 1
    return [r for r in readings if not outdated(r)]


def load_json(path, default=None):
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except (OSError, ValueError):
        return default


def write_atomic(path, text):
    d = os.path.dirname(path) or "."
    os.makedirs(d, exist_ok=True)
    tmp = os.path.join(d, ".%s.%d.tmp" % (os.path.basename(path), os.getpid()))
    with open(tmp, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)
    os.replace(tmp, path)


# ---------------------------------------------------------------- sessions
# Which model and effort each Claude session runs, read from its own transcript: every reply's line carries "model"
#  and "effort", and the session's name ( /rename ) recurs through the file. No AI is asked.
#  SESSIONS_READER runs on each machine ( sent over SSH, nothing installed ); it prints one "S {json}" line a session.
#  The poller's own Claude probe ( quota-claude-reading ) runs in a folder whose name ends in PROBE_DIR_NAME, and
#  its transcripts are left out.
#  A "U {json}" line a session tells what it spent, its subagents' part with it: [ start of the 5 minutes, 1 for Fable
#  else 0, millions of tokens ] for the last USE_MINUTES, the tokens weighed as their prices are ( input 1, cache written
#  1.25 or for an hour 2, cache read 0.1, output 5 ). So weighed they follow the week's fall closely ( 2026-12-28: 0.98 ).

#  A "K {json}" line a compaction in the last USE_MINUTES: the tokens before and after it, and `how` ( auto, manual; None
#  where the client does not say ). `key` names it within its session. Of agy the time is not known, only that it was
#  among the chat's last replies: `at` is None.

PROBE_DIR_NAME = "quota-poller-claude-probe"

SESSIONS_READER = r'''
import calendar, glob, json, os, re, time
roots = {p: os.path.join(os.path.expanduser("~"), d, "projects") for p, d in FOLDERS.items()}
now = time.time()
USE_MINUTES = 120
since = time.strftime("%Y-%m-%dT%H:%M", time.gmtime(now - USE_MINUTES * 60))
def compacted(tool, name, sid, key, at, before, after, how=None):
    print("K " + json.dumps({"tool": tool, "name": name, "id": sid, "key": key, "at": at, "before": before, "after": after, "how": how}))
def spent(f, boundaries):
    ids = {}
    for g in [f] + glob.glob(os.path.join(glob.escape(f[:-6]), "**", "*.jsonl"), recursive=True):
        try:
            if now - os.path.getmtime(g) > USE_MINUTES * 60:
                continue
            fh = open(g, "rb")
            fh.seek(max(0, os.path.getsize(g) - (1 << 25)))
        except OSError:
            continue
        with fh:
            for l in fh:
                if b'"usage"' not in l and b'"compact_boundary"' not in l:
                    continue
                try:
                    d = json.loads(l)
                    if d.get("subtype") == "compact_boundary":
                        if g == f and d["timestamp"] >= since:
                            boundaries[d["timestamp"]] = d["compactMetadata"]
                        continue
                    m, t = d["message"], d["timestamp"]
                    if d["type"] != "assistant" or m["model"] == "<synthetic>" or t < since:
                        continue
                    u = m["usage"]
                    w, h = u.get("cache_creation_input_tokens") or 0, (u.get("cache_creation") or {}).get("ephemeral_1h_input_tokens") or 0
                    at = calendar.timegm(time.strptime(t[:16], "%Y-%m-%dT%H:%M"))
                    # a reply is written line by line, each with the tokens so far: the last one counts
                    ids[m.get("id") or d["uuid"]] = (at - at % 300, int("fable" in m["model"]), (u.get("input_tokens") or 0)
                        + 1.25 * (w - h) + 2 * h + .1 * (u.get("cache_read_input_tokens") or 0) + 5 * (u.get("output_tokens") or 0))
                except Exception:
                    continue
    out = {}
    for at, fable, n in ids.values():
        out[at, fable] = out.get((at, fable), 0) + n
    return [[a, b, round(n / 1e6, 4)] for (a, b), n in sorted(out.items())]
pats = {k: re.compile(p) for k, p in (("model", r'"model":"(claude-[^"]+)"'), ("effort", r'"effort":"([a-z]+)"'),
        ("title", r'"customTitle":"([^"]+)"'), ("agent", r'"agentName":"([^"]+)"'), ("cwd", r'"cwd":"([^"]+)"'))}
confs = {}
for pool, root in roots.items():
    try:
        confs[pool] = json.load(open(os.path.join(os.path.dirname(root), "settings.json"), encoding="utf-8"))
    except Exception:
        confs[pool] = {}
def window(model, name, conf):  # what its seat was started with ( tg-start-seat ), else its machine is set to; None: Claude Code's own
    try:
        return int(open(os.path.join(os.path.expanduser("~"), ".cache", "task-graph-mcp", "context-" + name)).read())
    except (OSError, ValueError):
        pass
    n = ((conf.get("modelSettings") or {}).get(model) or {}).get("autoCompactWindow") or conf.get("autoCompactWindow")
    return n if isinstance(n, int) else None
for pool, f in [(p, f) for p, r in roots.items() for f in glob.glob(os.path.join(r, "*", "*.jsonl"))]:
    if "quota-poller-claude-probe" in f:
        continue
    try:
        mt = os.path.getmtime(f)
        if now - mt > max(MINUTES, USE_MINUTES) * 60:
            continue
        size = os.path.getsize(f)
        with open(f, "rb") as fh:
            fh.seek(max(0, size - (1 << 20)))
            tail = fh.read().decode("utf-8", "replace")
    except OSError:
        continue
    got = {}
    for k, p in pats.items():
        ms = p.findall(tail)
        got[k] = ms[-1] if ms else None
    if not got["model"]:
        continue
    cwd = (got["cwd"] or "").replace("\\\\", "/").rstrip("/")
    ctx = None  # its context: what the last reply read and wrote, or what a compaction since then left
    for l in reversed(tail.splitlines()):
        if '"usage"' not in l and '"compact_boundary"' not in l:
            continue
        try:
            d = json.loads(l)
            if d.get("subtype") == "compact_boundary":
                ctx = d["compactMetadata"].get("postTokens")
                break
            if d.get("type") == "assistant" and not d.get("isSidechain") and d["message"].get("model") != "<synthetic>":
                u = d["message"]["usage"]
                ctx = sum(u.get(k) or 0 for k in ("input_tokens", "cache_read_input_tokens",
                                                  "cache_creation_input_tokens", "output_tokens"))
                break
        except Exception:
            continue
    name = got["title"] or got["agent"] or (cwd.split("/")[-1] if cwd else os.path.basename(os.path.dirname(f)))
    cuts = {}
    use = spent(f, cuts)
    for t, m in cuts.items():
        compacted("claude", name, os.path.basename(f)[:8], t, t, m.get("preTokens"), m.get("postTokens"), m.get("trigger"))
    if use and pool == "claude":  # what a token costs is worked out from the first account's week alone
        print("U " + json.dumps({"session": os.path.basename(f)[:8], "name": name, "use": use}))
    if now - mt > MINUTES * 60:
        continue
    print("S " + json.dumps({"tool": "claude", "pool": pool, "name": name, "model": got["model"], "effort": got["effort"],
                             "last_s": int(mt), "cwd": got["cwd"], "id": os.path.basename(f)[:8], "context": ctx,
                             "context_limit": window(got["model"], name, confs[pool])}))

# Antigravity ( agy, the IDE ): ~/.gemini/antigravity*/conversation_summaries.db names each conversation ( title ),
#  and its conversations/<id>.db holds a protobuf per generation, in gen_metadata: field 3.28 is the model with its
#  level ( "gemini-4-neon-high" ), on the generations that carry the full settings; 1.19 the bare model; 1.9.10 the
#  context: .1 the tokens in it, .4 its limit. Found by
#  reading the files: no documented format, so a new agy may move it; the model then shows "?".
import calendar, sqlite3
def _varint(b, i):
    r = sh = 0
    while True:
        c = b[i]; i += 1; r |= (c & 0x7f) << sh; sh += 7
        if c < 0x80:
            return r, i
def _field(b, want):
    i = 0
    while i < len(b):
        k, i = _varint(b, i); f, t = k >> 3, k & 7
        if t == 0:
            v, i = _varint(b, i)
            if f == want: return v
        elif t == 1: i += 8
        elif t == 5: i += 4
        elif t == 2:
            n, i = _varint(b, i)
            if f == want:
                return b[i:i + n]
            i += n
        else:
            return None
    return None
def _path(b, *fs):
    for f in fs:
        b = _field(b, f) if b else None
    return b
def _rows(p, sql):
    # On a Mac a database which agy has closed for now ( no -wal beside it ) opens only as one nobody writes.
    try:
        return sqlite3.connect("file:%s?mode=ro" % p, uri=True).execute(sql).fetchall()
    except sqlite3.OperationalError:
        if os.path.exists(p + "-wal"):
            raise
        return sqlite3.connect("file:%s?immutable=1" % p, uri=True).execute(sql).fetchall()
LEVELS = ("low", "medium", "high", "xhigh", "max", "minimal")
for base in glob.glob(os.path.join(os.path.expanduser("~"), ".gemini", "antigravity*")):
    try:
        rows = _rows(os.path.join(base, "conversation_summaries.db"), "select conversation_id, title, last_modified_time,"
                     " workspace_uris from conversation_summaries where killed = 0")
    except Exception:
        continue
    for cid, title, lmt, ws in rows:
        try:
            last = calendar.timegm(time.strptime(str(lmt)[:19], "%Y-%m-%d %H:%M:%S"))
        except ValueError:
            continue
        if now - last > MINUTES * 60:
            continue
        model = effort = ctx = lim = newer = None
        try:
            rows = _rows(os.path.join(base, "conversations", cid + ".db"), "select data, idx from gen_metadata order by idx desc limit 200")
            for data, idx in rows:
                try:
                    n = _path(data, 1, 9, 10, 1)
                except (IndexError, TypeError):
                    continue
                if isinstance(n, int) and n:
                    if newer and n > 100000 and newer[0] < n / 2:
                        compacted("agy", title or cid[:8], cid[:8], newer[1], None, n, newer[0])
                    newer = n, idx
            for data, idx in rows:
                try:
                    full = _path(data, 3, 28)
                    bare = model or _path(data, 1, 19)
                    if not ctx:
                        ctx, lim = _path(data, 1, 9, 10, 1), _path(data, 1, 9, 10, 4)
                except (IndexError, TypeError):
                    continue
                if bare and not model:
                    model = bare.decode("utf-8", "replace")
                if full:
                    full = full.decode("utf-8", "replace"); bits = full.rsplit("-", 1)
                    model, effort = (bits[0], bits[1]) if len(bits) == 2 and bits[1] in LEVELS else (full, None)
                    break
        except Exception:
            pass
        try:
            cwd = (json.loads(ws) or [""])[0].replace("file://", "")
        except Exception:
            cwd = ""
        print("S " + json.dumps({"tool": "agy", "name": title or cid[:8], "model": model or "?", "effort": effort,
                                 "last_s": int(last), "cwd": cwd, "id": cid[:8],
                                 "context": ctx if isinstance(ctx, int) else None,
                                 "context_limit": lim if isinstance(lim, int) else None}))

# Codex ( OpenAI's CLI ): ~/.codex/state_<n>.sqlite names each chat and its transcript, whose "token_count" lines hold
#  the context: what the last request read and wrote, and the model's window.
for f in sorted(glob.glob(os.path.join(os.path.expanduser("~"), ".codex", "state_*.sqlite")), key=os.path.getmtime)[-1:]:
    try:
        c = sqlite3.connect("file:%s?mode=ro" % f.replace("\\", "/"), uri=True)
        rows = c.execute("select id, rollout_path, name, cwd, model, reasoning_effort from threads where archived = 0"
                         " and coalesce(thread_source, 'user') = 'user' order by updated_at desc limit 80").fetchall()
    except Exception:
        continue
    for tid, path, name, cwd, model, effort in rows:
        try:
            mt = os.path.getmtime(path)
            if now - mt > MINUTES * 60 or not model:
                continue
            with open(path, "rb") as fh:
                fh.seek(max(0, os.path.getsize(path) - (1 << 25)))
                tail = [l.decode("utf-8", "replace") for l in fh if b'"token_count"' in l or b'"turn_context"' in l or b'"compacted"' in l]
        except (OSError, TypeError):
            continue
        name = name or os.path.basename((cwd or "").replace("\\", "/")) or tid[:8]
        used = cut = None
        for l in tail:
            try:
                d = json.loads(l)
                if d["type"] == "compacted":
                    cut = d["timestamp"], used
                elif d["payload"].get("type") == "token_count":
                    used = d["payload"]["info"]["last_token_usage"]["total_tokens"]
                    if cut and cut[1] and used < cut[1]:
                        if cut[0] >= since:
                            compacted("codex", name, tid[-8:], cut[0], cut[0], cut[1], used)
                        cut = None
            except Exception:
                continue
        ctx = lim = turn = None
        for l in reversed(tail):
            try:
                if ctx is None and '"token_count"' in l:
                    i = json.loads(l)["payload"].get("info") or {}
                    ctx, lim = (i.get("last_token_usage") or {}).get("total_tokens"), i.get("model_context_window")
                elif turn is None and '"turn_context"' in l:
                    turn = json.loads(l)["payload"]
            except Exception:
                continue
            if ctx is not None and turn is not None:
                break
        turn = turn or {}
        print("S " + json.dumps({"tool": "codex", "name": name,
                                 "model": turn.get("model") or model, "effort": turn.get("effort") or effort,
                                 "last_s": int(mt), "cwd": cwd, "id": tid[-8:], "context": ctx, "context_limit": lim}))
'''


def sessions_reader_command(minutes, python):
    """A shell command that runs SESSIONS_READER with `python`: base64, so no quoting survives to bite, and zlib, so
    the Windows probe ( sent whole as one encoded command line ) stays under cmd's 8,191 characters."""
    import zlib
    code = "MINUTES = %d\nFOLDERS = %r\n%s" % (int(minutes), CLAUDE_FOLDERS, SESSIONS_READER)
    enc = base64.b64encode(zlib.compress(code.encode("utf-8"), 9)).decode("ascii")
    return "%s -c \"import base64, zlib; exec(zlib.decompress(base64.b64decode('%s')))\"" % (python, enc)


def parse_usage(text, letter="U"):
    """The reader's "U" lines -> [ { session, name, use } ]; its "K" lines likewise, a compaction each."""
    out = []
    for line in (text or "").splitlines():
        if line.strip().startswith(letter + " {"):
            try:
                out.append(json.loads(line.strip()[2:]))
            except ValueError:
                continue
    return out


def record_compactions(path, found, sessions, now, write=True):
    """Every compaction of every seat, a line each ( David, 2026-12-29: to learn when one should have been avoided ). `peak`
    is how large the context grew again after it, `last_s` when the session was last at work, both kept up while the session
    is seen and has not compacted again: a peak little above `after` at the session's end is a compaction which a somewhat
    larger context would have saved. -> all of them, oldest first."""
    rows = {}
    try:
        with open(path, encoding="utf-8") as f:
            for line in f:
                r = json.loads(line)
                rows[r["tool"], r["machine"], r["id"], r["key"]] = r
    except (OSError, ValueError, KeyError):
        if os.path.exists(path):        # not readable now: rather nothing new than all of the old lost
            return list(rows.values())
    before = json.dumps(list(rows.values()))
    seats = {(s.get("tool"), s.get("machine"), s.get("id")): s for s in sessions}
    for k in found:
        at = parse_time(k.get("at")) or now
        s = seats.get((k["tool"], k["machine"], k["id"])) or {}
        rows.setdefault((k["tool"], k["machine"], k["id"], k["key"]), dict(
            k, at=at, model=s.get("model"), effort=s.get("effort"), limit=s.get("context_limit"), peak=k.get("after"), last_s=at))
    newest = {}
    for r in sorted(rows.values(), key=lambda r: (r["at"], str(r["key"]).zfill(30))):
        newest[r["tool"], r["machine"], r["id"]] = r
    for k, r in newest.items():
        s = seats.get(k)
        if s and (s.get("last_s") or 0) >= r["last_s"]:
            r["last_s"] = s["last_s"]
            r["peak"] = max(r["peak"] or 0, s.get("context") or 0) or None
    out = sorted(rows.values(), key=lambda r: r["at"])
    if write and json.dumps(list(rows.values())) != before:
        write_atomic(path, "".join(json.dumps(r) + "\n" for r in out))
    return out


def parse_sessions(text, machine):
    """The reader's lines -> [ { machine, name, model, effort, last_s, cwd, id } ], newest first; a session named
    twice ( a resumed one ) keeps its newest transcript."""
    out = {}
    for line in (text or "").splitlines():
        line = line.strip()
        if not line.startswith("S {"):
            continue
        try:
            s = json.loads(line[2:])
        except ValueError:
            continue
        s["machine"] = machine
        k = (s.get("tool") or "claude", s.get("name"))
        old = out.get(k)
        if old and old.get("id") and old.get("id") == s.get("id"):
            # One conversation listed twice: agy keeps a summary in ~/.gemini/antigravity and in antigravity-cli, but
            # its generations ( the model ) in one only; the copy that has the model wins ( 2026-12-19: "?" won ).
            known = lambda x: (x.get("model") or "?") != "?"
            if known(old) != known(s):
                keep = old if known(old) else s
                out[k] = dict(keep, last_s=max(s.get("last_s") or 0, old.get("last_s") or 0))
                continue
        if old is None or (s.get("last_s") or 0) > (old.get("last_s") or 0):
            out[k] = s
    return sorted(out.values(), key=lambda s: -(s.get("last_s") or 0))


# How large a Claude model's context may grow, in tokens, where its machine's settings name no size ( /autocompact ): Claude
#  Code's own for the models with 1M ( 2026-12-29 ). The first pattern the model matches counts; the config's
#  `context_limits` ( same form ) go before these. Antigravity's and Codex's records name their own.
CONTEXT_LIMITS = {"claude-haiku-*": 200000, "claude-*": 400000}


def context_limit(session, limits=None):
    """The session's context limit in tokens, or None when it is not known."""
    if session.get("context_limit"):
        return session["context_limit"]
    for table in (limits or {}, CONTEXT_LIMITS):
        for pat, n in table.items():
            if fnmatch.fnmatch(session.get("model") or "", pat) and isinstance(n, int) and n > 0:
                return n
    return None


def model_short(model):
    """claude-opus-5-5 -> opus 5.5; any other model ( gemini-4-neon ) as it is"""
    if model and not model.startswith("claude-"):
        return model
    m = (model or "?").replace("claude-", "")
    bits = m.split("-")
    return "%s %s" % (bits[0], ".".join(bits[1:])) if len(bits) > 1 else m


def model_flag(session, allowed, expected=None):
    """Why a Claude session's model is not the one expected, or None. expected: the model family every Claude
    session should run ( "opus" ); None flags nothing. allowed: { family: [ fnmatch patterns of "machine/name" ] }
    which may run another family. Antigravity's and Codex's sessions are never flagged."""
    if not expected:
        return None
    if (session.get("tool") or "claude") != "claude":
        return None
    fam = model_short(session.get("model")).split(" ")[0]
    if fam in (expected, "?"):
        return None
    key = "%s/%s" % (session.get("machine"), session.get("name"))
    if any(fnmatch.fnmatch(key, p) for p in (allowed or {}).get(fam, [])):
        return None
    return "%s, not %s" % (fam, expected)


# ---------------------------------------------------------------- seats
# A seat is a named session ( its Claude Code /rename title, its Antigravity chat title, its task-graph worker id ).
#  The poller needs to know which seats are coordinators ( a pool at its worker reserve stands down every seat but
#  them ), and may be told the effort and model each seat should run. Seats come from config.json's `seats`, and
#  from the output of a seats command ( --seats-command ), which wins seat by seat.

EFFORT_RANK = {"minimal": 0, "low": 1, "medium": 2, "high": 3, "xhigh": 4, "max": 5, "ultra": 6}
SEAT_ROLES = ("coordinator", "worker")


def clean_seats(raw):
    """A seats list ( or { "seats": [...] } ) -> [ { name, role, pool?, model?, effort?, machine? } ], checked:
    a seat without a name is dropped; role is coordinator or worker ( default ); pool one of POOLS or left out;
    effort one of EFFORT_RANK or left out."""
    if isinstance(raw, dict):
        raw = raw.get("seats")
    out = []
    for s in raw or []:
        if not isinstance(s, dict) or not s.get("name"):
            continue
        c = {"name": str(s["name"]), "role": s.get("role") if s.get("role") in SEAT_ROLES else "worker"}
        if s.get("pool") in POOLS:
            c["pool"] = s["pool"]
        if s.get("effort") in EFFORT_RANK:
            c["effort"] = s["effort"]
        for k in ("model", "machine"):
            if s.get(k):
                c[k] = str(s[k])
        out.append(c)
    return out


def merge_seats(*lists):
    """Seat lists merged by name, a later list's seat over an earlier one's."""
    by = {}
    for lst in lists:
        for s in lst or []:
            by[s["name"]] = s
    return list(by.values())


def effort_mismatch(running, wanted):
    """-1: running below what the seat wants; +1: above; 0: as wanted; None: nothing to compare."""
    if running not in EFFORT_RANK or wanted not in EFFORT_RANK:
        return None
    a, b = EFFORT_RANK[running], EFFORT_RANK[wanted]
    return (a > b) - (a < b)


def session_pool(session):
    """The pool a session draws on: Claude Code's by its account, Codex's codex; Antigravity's by its model."""
    if session.get("tool") == "claude":
        return session["pool"] if session.get("pool") in CLAUDE_FOLDERS else "claude"
    if session.get("tool") == "codex":
        return "codex"
    m = (session.get("model") or "").lower()
    if session.get("tool") == "agy":
        return "antigravity_gemini" if "gemini" in m else "antigravity_claude_gpt"
    return None


def is_coordinator(name, seats, patterns=()):
    """A seat is a coordinator by its role in the seats, or by its name matching one of `patterns` ( fnmatch )."""
    if any(s["name"] == name and s.get("role") == "coordinator" for s in seats or []):
        return True
    return any(fnmatch.fnmatch(name, p) for p in patterns or ())


def workers_by_pool(sessions, seats=(), patterns=()):
    """{ pool: [ names ] } of the seats which are not coordinators: each named session ( its pool by its tool and
    model ), and each worker seat of the seats list that names its pool."""
    out = {}

    def add(p, n):
        out.setdefault(p, [])
        if n not in out[p]:
            out[p].append(n)
    for s in sessions or []:
        n, p = s.get("name"), session_pool(s)
        if n and p and not is_coordinator(n, seats, patterns):
            add(p, n)
    for s in seats or []:
        if s.get("pool") and not is_coordinator(s["name"], seats, patterns):
            add(s["pool"], s["name"])
    return out


# ---------------------------------------------------------------- task-graph

def task_graph_env(path=None):
    """The task-graph server's address and token as tg-wait finds them: $TASK_GRAPH_URL or $TASK_GRAPH_HTTP_ADDR
    and $TASK_GRAPH_TOKEN, else the env file ( ~/.config/task-graph-mcp.env ). ( url, token )."""
    env = {}
    p = os.path.expanduser(path or os.path.join("~", ".config", "task-graph-mcp.env"))
    if os.path.exists(p):
        with open(p, encoding="utf-8") as f:
            for line in f:
                line = line.split("#", 1)[0].strip()
                if "=" in line:
                    k, v = line.split("=", 1)
                    env[k.strip()] = v.strip().strip('"').strip("'")
    get = lambda k: os.environ.get(k) or env.get(k)  # noqa: E731
    url = get("TASK_GRAPH_URL") or "http://" + (get("TASK_GRAPH_HTTP_ADDR") or "127.0.0.1:31995")
    if "://" not in url:
        url = "http://" + url
    return url.rstrip("/"), get("TASK_GRAPH_TOKEN") or ""


def task_graph_post(path, payload, timeout=10):
    """POST to this machine's task-graph server: the answer as a dict. Raises on a failure. For hook scripts."""
    import urllib.request
    url, token = task_graph_env()
    req = urllib.request.Request(url + path, data=json.dumps(payload).encode("utf-8"), method="POST",
                                 headers={"Content-Type": "application/json", "Authorization": "Bearer " + token})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read().decode("utf-8") or "{}")


def task_graph_notice(text, to, sender="quota-poller"):
    """A notice to seats on this machine's task-graph; the seats it reached ( [] when none is registered )."""
    return task_graph_post("/api/notices", {"to": list(to), "from": sender, "text": text}).get("sent_to") or []


# Run on the machine with the task-graph server ( python3 -c, the payload on stdin ), so its token never leaves that
#  machine and the server may stay bound to localhost. The server's address and token: $TASK_GRAPH_URL or
#  $TASK_GRAPH_HTTP_ADDR and $TASK_GRAPH_TOKEN, else ~/.config/task-graph-mcp.env there, else 127.0.0.1:31995 and
#  no token. The payload: { "profiles": [...] } to /api/workers/profiles, "directives" ( the poll's, whole: the
#  server clears what is gone ) to /api/directives/sync. One JSON answer: the profiles' answer's keys, "directives", "error"
#  where a step failed.
TASK_GRAPH_SENDER = r'''
import json, os, sys, time, urllib.request
env = {}
try:
    for line in open(os.path.expanduser("~/.config/task-graph-mcp.env")):
        line = line.split("#", 1)[0].strip()
        if "=" in line:
            k, v = line.split("=", 1)
            env[k.strip()] = v.strip().strip('"').strip("'")
except OSError:
    pass
get = lambda k: os.environ.get(k) or env.get(k)
addr = get("TASK_GRAPH_URL") or get("TASK_GRAPH_HTTP_ADDR") or "127.0.0.1:31995"
addr = (addr if "://" in addr else "http://" + addr).rstrip("/")
token = get("TASK_GRAPH_TOKEN") or ""
def call(path, body=None):
    req = urllib.request.Request(addr + path, data=None if body is None else json.dumps(body).encode(),
                                 method="GET" if body is None else "POST",
                                 headers={"Content-Type": "application/json", "Authorization": "Bearer " + token})
    return json.loads(urllib.request.urlopen(req, timeout=10).read().decode() or "{}")
payload = json.loads(sys.stdin.buffer.read() or b"{}")
out = {}
try:
    if "profiles" in payload:
        out.update(call("/api/workers/profiles",
                        {k: payload[k] for k in ("profiles", "context_warn_pct", "token_use") if k in payload}))
    if "directives" in payload:
        out["directives"] = call("/api/directives/sync", {"directives": payload["directives"]})
except Exception as e:
    out["error"] = "%s: %s" % (type(e).__name__, e)
print(json.dumps(out))
'''


def task_graph_sender_command(python="python3"):
    """The sender as one shell word-safe command: the script base64-encoded, the payload on stdin."""
    enc = base64.b64encode(TASK_GRAPH_SENDER.encode()).decode("ascii")
    return "%s -c \"import base64;exec(base64.b64decode('%s'))\"" % (python, enc)


def task_graph_directives(directives):
    """The poll's directives as the server takes them: target, pool, action, reason, until."""
    keep = ("target", "pool", "action", "reason", "until")
    return [{k: d[k] for k in keep if d.get(k) is not None} for d in directives or []]


def task_graph_profiles(sessions):
    """The profiles payload for a server: each session's name, model, effort and context, whatever machine it is on
    ( every machine's seats work with the one server; a level changed on the Mac never reached it, 2026-12-27 ). A
    session without a name is left out; of a name seen on two machines the newest counts."""
    out = {}
    for s in sorted(sessions or [], key=lambda s: s.get("last_s") or 0):
        if not s.get("name"):
            continue
        p = {k: s[k] for k in ("model", "effort") if s.get(k)}
        if s.get("context") is not None and s.get("context_limit"):
            p.update(context_used=s["context"], context_limit=s["context_limit"],
                     context_at=(s.get("last_s") or 0) * 1000)
        if p:
            out.setdefault(s["name"], {"name": s["name"]}).update(p)
    return {"profiles": list(out.values())}

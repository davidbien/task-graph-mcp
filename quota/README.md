# quota-poller

Reads the subscription quota of every Claude, Codex and Antigravity pool your sessions draw on, judges each pool by its
burn rate against its reset, and tells task-graph and its seats when to wind down, stand down, wait, switch pools
and stand up again. The dashboard's **Quota** page draws its readings; its **Settings** page sets its marks.

Python 3.9 or later, standard library only. Nothing to install: run it from this folder.

## The pools

It supports three vendors: Claude ( Claude Code ), OpenAI ( Codex CLI ) and Gemini ( Antigravity ).

| Pool | What uses it | Where its numbers come from |
|---|---|---|
| `claude` | Claude Code, on every machine of the account | the rate limits Claude Code gives its status line ( `quota-statusline` keeps them in `~/.claude/quota-now.json` ) |
| `codex` | Codex CLI, on every machine of the account | Codex's own server on the poller's machine ( `codex app-server`, `account/rateLimits/read` ); no tokens |
| `claude_company` | a second Claude account, whose Claude Code folder is `~/.claude-company` ( `tools/tg-claude-account` ) | its own `/usage`, and at each poll its status line's `~/.claude-company/quota-now.json` of every machine ( one drawn again by an idle session, with old limits, is dropped ) |
| `antigravity_claude_gpt` | Antigravity's "Claude and GPT models" | `agy usage --json` |
| `antigravity_gemini` | Antigravity's "Gemini Models" ( the same account, a pool of its own ) | `agy usage --json` |

Each pool has a 5-hour window and a weekly one. **A pool belongs to an account, not a machine**: one reading of it
from any machine is enough, and the newest wins. **Every percentage is what is left, never what is used.**

## The states

A pool is spent, not saved. What decides is whether a window lasts to its reset at the rate it is being used, not
how much of it is left: 3 % with three hours to the reset can be an hour of a dozen agents' work, and a window that
resets unused is wasted. The poller records every reading ( `history.jsonl`, eight days ) and reads the **burn
rate** from it: the faster of the slopes of the last 45 minutes' and the last 3 hours' readings of the window's
current period. Until it has enough of them it uses the window's average ( used over elapsed ). From the rate and
what is left it projects when the window empties, and compares that with the reset.

| State | When | What it asks |
|---|---|---|
| `OK` | the window lasts to its reset at its rate, or empties more than 30 minutes from now | nothing |
| `WIND_DOWN` | the time limit: projected empty within 30 minutes, before the reset ( with no rate yet, under 10 % ); at the Settings page's wind-down % | finish the step in hand, start no new large task, commit what is done |
| `STAND_DOWN` | the hard stop: at the Settings page's stand-down % ( empty: 1 % where credit use is allowed, else 2 %; 0: none, the pool runs into its credits ); the time limit: projected empty within 10 minutes ( with no rate yet, under 3 % ); an agent's quota error ( `quota-signal` ); a manual override | commit ( partial work too ), write a handoff note, report, stop work - with `tg-wait` still armed |

Per pool on the Settings page: **Allow credit usage** ( the hard stop's default, 1 % rather than 2 %: a hand-off
that runs past it goes on credits ) and the **Time limit** ( on by default; off, only the % marks count ).
| `STALE` / `UNKNOWN` | the newest reading is older than 30 minutes, or its window has reset since, or there is none | nothing is known: never treated as healthy, never a reason to stop |

A pool's state is that of its worse window; on a tie the weekly window's reason is given. A window the source does
not give ( Claude Code gives no 5-hour window on some plans ) is neutral. The numbers can be wrong ( Antigravity has
shown 20 % left while refusing with "Baseline model quota reached" ): an agent's quota error beats any percentage.

Directives, per pool, for every seat ( `*` ), a machine, or a seat by name. **task-graph delivers them to the
coordinators only** ( V023 ): a seat tagged `coordinator`, or a registered project's coordinator, hears them on its
tool calls and its wait. No worker hears a directive: `set_directive` naming a worker seat is refused. A coordinator
decides what each of its seats does - let it finish, hand its tree over ( `swap_worktree` ), or send it a notice to
stop.

- `WIND_DOWN` / `STAND_DOWN`, with `until`: the reset of the window that caused it.
- **Stricter at once, milder after three polls** ( David, 2026-12-19; policy `ease_polls` ): a `STAND_DOWN` or
  `WIND_DOWN` eases only when three polls in a row ( about six minutes ) judge the pool milder - Antigravity's
  figure bounces ( 1.54, 0.55, 1.31 % in four minutes ). Meanwhile the reason says `held at STAND_DOWN: 1 of 3
  polls milder`. A manual override, or the reset of the window that caused it, eases at once.
- `STAND_UP`: the pool is OK again; listed for an hour after it recovers.
- **The worker reserve** ( Settings page, `worker_reserve_pct`; Claude's default 25 % ): at or under it, each seat
  of the pool that is not a coordinator is named in a `STAND_DOWN` ( delivered to the coordinators ), so the
  coordinators keep the rest.

Work does not move by itself: when a pool stands down, its coordinators stand its seats down and start seats on
another pool in the same trees, as gradually as they choose.

## Install

1. A clone of task-graph-mcp; the poller is `quota/quota-poller` in it.
2. **Claude Code's status line**, on every machine whose Claude sessions should be read ( `~/.claude/settings.json` ).
   Claude Code gives the rate limits only to its status line, after a session's first answer:

   ```json
   "statusLine": { "type": "command", "command": "/path/to/task-graph-mcp/quota/quota-statusline" }
   ```

   On Windows: `"command": "powershell -NoProfile -ExecutionPolicy Bypass -File C:\\path\\to\\task-graph-mcp\\quota\\quota-statusline.ps1"`.
   It draws one line ( model, folder, % left of each window, context used, the pool's state when not OK ) and
   writes `~/.claude/quota-now.json`. Only the terminal app runs a status line, not the VS Code extension: where
   every session is in VS Code, set `claude_refresh_minutes` ( below ). That also reads Claude Code's `/usage`, the one
   place that gives **the week's limit of one model** ( Fable ): the window `weekly_fable`, shown on the Quota page and
   in `status.md`, never judged - an empty Fable limit stops Fable, not the pool.
3. **The hook** ( optional; leave it out where workers run Claude sessions ): tells a Claude session when its pool
   is not OK, once, then again only on a change or after 20 minutes. It reads the poller's status directly, so it
   bypasses the coordinators: it suits a machine where the only Claude session is the one the owner works in.
   Beside any hooks already there:

   ```json
   "hooks": {
     "UserPromptSubmit": [ { "hooks": [ { "type": "command", "command": "python3 /path/to/task-graph-mcp/quota/quota-hook", "timeout": 10 } ] } ],
     "PostToolUse":      [ { "hooks": [ { "type": "command", "command": "python3 /path/to/task-graph-mcp/quota/quota-hook", "timeout": 10 } ] } ]
   }
   ```

4. **Antigravity**: `agy` on the PATH or in `~/.gemini/bin`, signed in. Optionally put
   [antigravity-rule.md](antigravity-rule.md) in agy's global rules folder, `~/.gemini/config/rules/`.
5. **Run it every 2 minutes**: [quota-poller.service](quota-poller.service) and
   [quota-poller.timer](quota-poller.timer) are systemd user units ( edit the path in `ExecStart` ):

   ```sh
   cp quota-poller.service quota-poller.timer ~/.config/systemd/user/
   systemctl --user daemon-reload && systemctl --user enable --now quota-poller.timer
   journalctl --user -u quota-poller        # its log
   ```

   By hand: `quota/quota-poller poll --print`; to look without writing anything: `--dry-run`.

## Flags and environment

```
quota-poller [--dir D] [--config F] poll [--print] [--dry-run] [--git-repo R [--git-subdir S]]
                                         [--seats-command CMD] [--after-poll CMD]... [--no-task-graph]
quota-poller [--dir D] [--config F] check                    reach each machine, say what answered
quota-poller [--dir D] [--config F] sessions [--minutes N] [--json]   each session's model and effort, now
```

| Flag / variable | What |
|---|---|
| `--dir`, else `TASK_GRAPH_QUOTA_DIR`, else `~/.local/share/quota-poller` | the state directory. The dashboard reads the same variable and default: give both the same |
| `--config`, else `QUOTA_CONFIG`, else `config.json` in the state directory | the config; none is needed |
| `--print` | print `status.md` and the reason a commit would have |
| `--dry-run` | probe and judge only: write nothing, post nothing, run no hook, commit nothing |
| `--git-repo R`, `--git-subdir S` | also commit and push `status.json` and `status.md` to `R/S` on a meaningful change ( below ) |
| `--seats-command CMD` | a shell command printing the seats as JSON ( below ) |
| `--after-poll CMD` | a shell command run after each poll ( below ); may be repeated |
| `--no-task-graph` | post nothing to any task-graph server |
| `TASK_GRAPH_URL` or `TASK_GRAPH_HTTP_ADDR`, `TASK_GRAPH_TOKEN` | the server, as `tg-wait` finds it; else `~/.config/task-graph-mcp.env`; else `127.0.0.1:31995` |
| `QUOTA_STATUS_FILE` | for the hook and the status line: the status to read, else `status.json` in the state directory |
| `QUOTA_NOW_FILE` | where the status line writes its reading, else `~/.claude/quota-now.json` |

## Config

Every key is optional; [config.example.json](config.example.json) shows them. A change takes effect at the next poll.

| Key | Default | What |
|---|---|---|
| `machines` | this machine alone, `"targets": ["local"]`, `"task_graph": true` | `[ { name, targets, task_graph?, enabled? } ]`. `targets` are `local` or `user@host` for SSH, tried in order ( a dual-boot machine may list one a system ). `task_graph`: post this machine's sessions and the directives to the task-graph server on it. |
| `ssh` | | `identity`, `config_file`, `connect_timeout_s` ( 8 ), `probe_timeout_s` ( 60 ) |
| `context_warn_pct` | `80` | A seat's context this full: its coordinator gets one notice; 0: never |
| `context_limits` | `{}` | `{ model pattern: tokens }`, before the built-in ones ( `claude-haiku-*` 200000, other Claude models 1000000 ) |
| `seats` | `[]` | `[ { name, role, pool?, model?, effort?, machine? } ]`: `role` is `coordinator` or `worker`. A worker seat with a `pool` gets the reserve's directives even when not running. `effort` and `model` are what the seat should run: the Sessions table marks a session `BELOW` or `above` its effort, and flags another model |
| `seats_command` | | as `--seats-command` |
| `coordinator_patterns` | `[]` | fnmatch patterns of seat names that are coordinators ( `"coord-*"` ) |
| `expected_model` | none | the model family every Claude session should run ( `"opus"` ); others are flagged. None flags nothing |
| `models_allowed` | | `{ family: [ "machine/seat" fnmatch patterns ] }` allowed another family |
| `policy` | see `quota_common.DEFAULT_POLICY` | the minutes and floors of the states table |
| `codex_refresh_minutes` | `1` ( every poll ) | how often Codex is asked for its limits, where it is installed; `0`: never |
| `claude_refresh_minutes` | `0` ( never ) | how often Claude Code's `/usage` is read ( no model asked, no tokens ). If that fails and the newest Claude reading is older than this while a `claude` process runs, take a fresh one with `quota-claude-reading`: one Haiku turn of the terminal app in a folder of its own, without your settings or hooks |
| `sessions_active_minutes` | `30` | a session with a reply this recent is listed |
| `commit_on_move_pts`, `heartbeat_hours` | `10`, `12` | with `--git-repo`: a reading moving this much commits; a commit at least this often |
| `ntfy_topic`, `ntfy_server` | none, `https://ntfy.sh` | a phone notification when a pool winds down, stands down or comes back from a stand-down |
| `after_poll` | `[]` | after-poll commands, as `--after-poll` |
| `git_repo`, `git_subdir` | | as the flags |
| `hook_timeout_s` | `60` | for the seats command and each after-poll command |

## The state directory

| File | Written by | Read by |
|---|---|---|
| `history.jsonl` | each poll: one reading a line ( `pool`, `window`, `remaining_pct`, `resets_at`, `observed_at`, `host`, `source` ), eight days | the dashboard's Quota page ( `/api/quota/series` ), the burn rate |
| `compactions.jsonl` | each poll: a line for every compaction of a Claude, Codex or Gemini session: its size `before` and `after`, `how` ( auto, manual ), `limit`, and the `peak` it grew to again before it ended, was cleared or compacted again. Kept for good; of Gemini `at` is when a poll first saw it | `quota-poller compactions --days 7` |
| `last.json` | each poll: the whole status | the dashboard's Quota page ( `pools`, `updated_at` ) |
| `status.json`, `status.md` | each poll: the same status, and as a page | the hook, the status line, people |
| `settings.json` | the dashboard's Settings page ( `/api/settings` ) | each poll: per pool the wind-down and stand-down % and minutes, credit use allowed, the time limit on or off, the worker reserve, a manual override with its end |
| `override.json` | you, by hand: `{ "<pool>" or "*": { "state", "until"?, "reason"? } }` | each poll; the Settings page's override wins |
| `config.json` | you | each poll, the hook |
| `quota-alerts.json` | with `ntfy_topic`: the last known state of each pool | the alerts |
| `codex-usage.json` | Codex's last limits | the poller, when a read fails |
| `claude-usage.json` | with `claude_refresh_minutes`: the last readings from `/usage` | the poller, between readings |
| `quota-poller-claude-probe/` | with `claude_refresh_minutes`: the Claude probe's folder | |

`status.json` ( schema 1 ): `pools` ( each its `state`, `reason`, `until`, `forced`, and its `five_hour` and
`weekly` windows with `remaining_pct`, `resets_at`, `rate_pct_per_hour`, `rate_basis`, `empties_at`,
`lasts_to_reset` ), `directives`, `machines`, `sessions`, `seats`, `signals`, `settings`, and `policy` as this
poll used it ( what the Settings page's empty boxes mean ). A field may be added; none will
change its meaning without a new `schema`.

## Into task-graph

Each poll, every reachable machine with `"task_graph": true` gets, by a small script run there ( locally, or over
the SSH the probe used, so the token never leaves that machine and the server may stay on localhost ):

- `POST /api/workers/profiles`: each named session's model and effort. The server updates the seats it knows by
  name and never creates one, so the dashboard's Model and Effort columns show what each session really runs.
  With them goes how full each session's context is, for the sessions of every machine: a Claude transcript has the
  tokens of its last reply ( the limit is by model: `context_limits` ), Antigravity's record has both ( field 1.9.10,
  found by reading the files; it is what `agy`'s own status line shows, checked with 1.6.3 ). The Workers page shows
  what is left. A seat that is `context_warn_pct` full is told of to its project's coordinator, once, until it has
  gone well down again; the seat itself is not disturbed.
- `POST /api/directives/sync`: the poll's directives, whole; the server clears what is gone ( its own, never a
  coordinator's ). Every coordinator's next tool call and `tg-wait` carry them; workers get none.

A failure is logged and never stops a poll.

## Sessions

Each probe also reads, on each machine, the transcripts changed in the last `sessions_active_minutes`: Claude
Code's `~/.claude/projects/*/*.jsonl` ( the newest `model` and `effort` of a reply, and the session's `/rename`
title ), Codex's `~/.codex/state_*.sqlite` ( each chat's name, model and effort; its context from its transcript ) and
Antigravity's `~/.gemini/antigravity*/` databases ( each conversation's title, and its model with its
level ). No AI is asked. Antigravity's format is undocumented, so a new agy may move it; its model then shows `?`.

## Optional parts

- **Other machines over SSH**: list them in `machines`. The poller runs `sh -s` ( or PowerShell on Windows )
  with a timeout; nothing is installed there. Give the poller a key without a passphrase and authorize it with
  `restrict` ( no pty, no forwarding ). agy refuses over SSH while it sees `SSH_CONNECTION`, so the probe unsets
  the SSH variables, and on Linux points agy at the desktop session's D-Bus for the keyring.
- **A git repository** ( `--git-repo` ): a clone of the poller's own, never a working tree a session uses. It is
  pulled at the start of each poll; `status.json` and `status.md` are written into it and committed alone ( exact
  paths ) and pushed when a state, a directive, the settings, a session's model, a machine's reach change, a
  reading moves `commit_on_move_pts`, or `heartbeat_hours` pass. A refused push is pulled with a rebase and tried
  again, never forced. An `override.json` there is read too. Sessions on other machines that pull it read the
  status there ( `QUOTA_STATUS_FILE` ).
- **The seats command** ( `--seats-command` ): for seats kept somewhere else - a project's notes, a team file. It
  runs in a shell each poll with `QUOTA_STATE_DIR` set, and prints a JSON list of seats, or `{ "seats": [...] }`,
  in the config's `seats` shape; its seats replace the config's of the same name.
- **After-poll commands** ( `--after-poll` ): for anything your process adds - reminders to coordinators, a
  monitor of your own. Each runs in a shell after each poll with the status JSON on its stdin and `QUOTA_STATE_DIR`,
  `QUOTA_CONFIG` and `QUOTA_CHANGE` ( why the poll would commit, or empty ) set. Its output goes to the log; a
  failure never stops a poll. `quota_common.task_graph_notice()` sends a task-graph notice from Python.
- **A quota error**: `quota-signal exhausted <pool> [--until ISO] [--note "..."]` on the machine where it happened
  ( `~/.quota/signals/` ), `quota-signal clear <pool>` to take it back. It counts for 5 hours unless `--until` says.

## The files

| File | What |
|---|---|
| `quota-poller` | the poller |
| `quota_common.py` | the parsers, the policy, the directives, settings, seats, the task-graph sender |
| `quota-statusline`, `quota-statusline.ps1` | Claude Code's status line, which keeps the reading |
| `quota-hook` | Claude Code hook: silent while the pool is OK |
| `quota-claude-reading` | a fresh Claude reading by one Haiku turn ( `claude_refresh_minutes` ) |
| `quota-signal` | an agent reports a quota error |
| `antigravity-rule.md` | a global rule for Antigravity agents |
| `config.example.json` | every config key |
| `quota-poller.service`, `quota-poller.timer` | systemd user units: a poll every 120 s |
| `test_quota.py` | `python3 quota/test_quota.py` ( or `python3 -m pytest quota/` ): no network, temporary folders only |
| `samples/` | `agy usage --json` ( agy 1.5.30 ) and a `quota-now.json` ( Claude Code 2.1.346 ) |

# Client tools

Small command-line helpers for sessions that work through a task-graph-mcp server over HTTP. They support the two
clients this project is built for: **Claude Code** and **Gemini in Antigravity** ( `agy` ).

| Tool | What it does |
|---|---|
| `tg-wait` | Waits in the background for task-graph events for a seat ( or a whole project ), prints them as JSON and exits, so the session wakes. Tells a Claude Code session how full its own context is ( `your_context` ). To a coordinator, what comes from a seat whose pool has a 5-hour window ends with what is left of it and how fast it falls ( the server adds it ). |
| `tg-wait.cmd` | Windows launcher for `tg-wait` ( runs it with `py -3`, else `python` ). |
| `tg-cpus` | Runs one heavy command on processors reserved through the server, and gives them back when it ends, however it ends: `tg-cpus run --min 8 --max 16 -- ninja -j {n}`; `tg-cpus list`. `tg-cpus --help` has the rest. |
| `tg-clear` | A Claude Code seat in tmux gives itself a fresh context: after `handoff_self` it types `/clear` ( or `/compact`, or starts the seat again with another context size, model or effort ). Messages which come in meanwhile are kept for the new context. **`tg-clear --compact "HINT"`: the hint is at most 512 characters**, `/compact ` not counted; Claude Code takes a longer one as a message and compacts nothing, so `tg-clear` refuses it. |
| `tg-session-start` | Claude Code `SessionStart` hook: after `/clear`, a restart or a resume it gives the seat its hand-off note ( `handoff_self` ) and starts its first turn. |
| `tg-agy-compact` | Antigravity ( `agy` ) `Stop` hook: a Gemini session left idle by a typed `/compact` carries on by itself. |
| `tg-overlay` | Registers a project's overlays ( `<root>/task-graph-mcp/overlay-<name>.yaml`, committed in its repo ) with the server, as a coordinator seat. |
| `tg-codex-seat` | Beside a Codex CLI seat, in its tmux session: types task-graph's events into it, and wakes it after `/clear` and `/compact`. Started by `tg-start-seat`. |
| `tg-start-seat` | Starts a seat in a tmux session, turns Remote Control on, and tells task-graph the seat's tree ( `bind_worktree` ) and link ( `set_remote_url` ). |

All are Python 3.8+ with the standard library only, on Linux, macOS and Windows ( `tg-start-seat` needs tmux, or
psmux on a Windows `--host` ).

## Install

Copy the tools to one directory on your `PATH`; they find each other there ( `tg-session-start` and `tg-start-seat`
load `tg-wait` from beside themselves, or from `PATH` ).

```sh
mkdir -p ~/.local/bin
cp tools/tg-wait tools/tg-cpus tools/tg-session-start tools/tg-clear tools/tg-agy-compact tools/tg-overlay tools/tg-codex-seat tools/tg-start-seat ~/.local/bin/
chmod +x ~/.local/bin/tg-wait ~/.local/bin/tg-cpus ~/.local/bin/tg-session-start ~/.local/bin/tg-clear ~/.local/bin/tg-agy-compact ~/.local/bin/tg-overlay ~/.local/bin/tg-codex-seat ~/.local/bin/tg-start-seat
```

Windows: copy `tg-wait` and `tg-wait.cmd` to a folder on `PATH` ( e.g. `%USERPROFILE%\.local\bin` ) and run
`tg-wait.cmd`, or run any tool as `py -3 <folder>\<tool>`.

## Server URL and token

Every tool finds the server the same way; the first match wins, and the token is never printed:

1. `--url` / `--token` ( `tg-wait` only )
2. Environment: `TASK_GRAPH_URL` ( or `TASK_GRAPH_HTTP_ADDR` ) and `TASK_GRAPH_TOKEN`
3. `~/.config/task-graph-mcp.env` ( Windows: `%USERPROFILE%\.config\task-graph-mcp.env` ), lines of `KEY=value`
4. `~/.claude.json`: the `task-graph` ( or `task-graph-mcp` ) MCP server of the project around the current folder,
   then the user-level one; the token from its `Authorization: Bearer ...` header
5. `~/.gemini/config/mcp_config.json`, `~/.gemini/antigravity/mcp_config.json`

A URL may be given with or without `http://`, and with a trailing `/mcp` or `/api/wait`.

```sh
# ~/.config/task-graph-mcp.env
TASK_GRAPH_URL=http://127.0.0.1:31995
TASK_GRAPH_TOKEN=...
```

## tg-wait

```sh
tg-wait <worker_id> [options]          # a worker seat's events
tg-wait --all --name <seat> [options]  # a coordinator: every seat of its project
```

Run it in the background ( Claude Code: the Bash tool with `run_in_background: true`; Antigravity: a background
`run_command` ), never with `&`, and not with the foreground `wait_for_events` MCP tool, which holds the turn. It
long-polls `GET /api/wait`, prints nothing while idle, and on the first batch of events prints it, saves its cursors
and exits 0. Re-arm it on waking.

An `--all` wait hears one project: the last word of `--name` ( `orc-alpha` -> `alpha` ), or `--project`. The server
then sends only seats named `<project>` or ending `-<project>`. `--all-projects` hears every project.

| Flag | Meaning |
|---|---|
| `worker_id` | the seat to watch ( also names the cursor file and the heartbeat ) |
| `--all` | watch every seat ( the default with no seat given ); refused beside a seat filter |
| `--name` | identity for the cursor file, heartbeat and project ( with `--all` ) |
| `--project` / `--all-projects` | with `--all`: this project / every project |
| `--worker-ids a,b` | several seats |
| `--heartbeat-worker`, `--no-heartbeat` | whose heartbeat the wait refreshes ( default `--name` or the seat ) / none |
| `--states`, `--task-ids` | task states ( server default `completed,failed,consult` ) / task ids to watch |
| `--no-stale`, `--no-directives`, `--no-handoffs`, `--no-joins` | leave out stale-worker, quota directive, hand-off, seat-joined events |
| `--include-phases` | also phase changes |
| `--timeout-s N` | seconds per long poll ( default 120, max 600 ) |
| `--stale-timeout-s N`, `--limit N` | passed to the server |
| `--cursor-file P`, `--no-cursor-file`, `--reset` | where cursors are kept ( default `~/.cache/task-graph-mcp/cursors/<name>.json`; `%LOCALAPPDATA%` on Windows ) / none / clear them first |
| `--since-id`, `--since-directive-id`, `--since-worker-event-id` | start cursors |
| `--once` | exit after one request even with no events |
| `--url`, `--token` | the server ( prefer the env file for the token ) |

Exit codes: 0 events printed ( or `--once` ended ), 1 an error with `--once`, 2 configuration or authentication
error ( HTTP 401 / 403 ). Connection errors otherwise retry with back-off.

## tg-session-start ( Claude Code hook )

Before a `/clear`, the outgoing context calls `handoff_self(worker_id=<seat>, note=...)`. After it, this hook reads
the session's title ( the seat name: `/rename <seat>` ) and asks the server `GET /api/self-handoff?worker_id=<seat>`:

- not a task-graph seat, no title, or no server: prints nothing;
- a note waits, after `startup` or `clear`: gives the note as context and a first user message, so the new context
  starts by itself ( the seat's `connect(force=true)` returns the note whole and marks it taken; a note over
  9,000 characters is not put in the hook's context, only word to read it from `connect` );
- no note: context only ( who you are, connect first, keep or arm `tg-wait` );
- `resume` ( e.g. after a reboot ): tells the seat its old background wait is gone: connect, re-arm, carry on.

`--rewake` is a second, `asyncRewake` hook: the VS Code extension starts no turn from the first-message field, so
after a few seconds this run checks whether the note was taken ( or, on resume, whether the seat reconnected ) and,
if not, exits 2 with a start line, which wakes the idle session. After a compaction, typed or automatic, it wakes the
session unless a turn has gone on since.

Every run also registers the session tree's overlays as the seat ( as `tg-overlay` does, silently ).

Each run appends one line ( no note text ) to `~/.cache/task-graph-mcp/session-start.log`.

Add to `~/.claude/settings.json`:

```json
{
  "hooks": {
    "SessionStart": [
      { "matcher": "startup|clear|compact|resume",
        "hooks": [ { "type": "command", "command": "tg-session-start" } ] },
      { "matcher": "startup|clear|compact|resume",
        "hooks": [ { "type": "command", "asyncRewake": true, "timeout": 60,
                     "command": "tg-session-start --rewake" } ] }
    ]
  }
}
```

If the hook's shell does not have the install folder on `PATH`, give the full path ( `~/.local/bin/tg-session-start`
). Windows: `"command": "py -3 %USERPROFILE%\\.local\\bin\\tg-session-start"` ( and `... --rewake` ).

## tg-agy-compact ( Antigravity hook )

`agy` starts no turn after a typed `/compact`: the session sits at its prompt. This `Stop` hook sees the compaction's
own end and answers "continue" with word to carry on and check `tg-wait`; at every other end it answers `{}`. It
needs no server and no seat name. Add to `~/.gemini/config/hooks.json`, for every session of the machine:

```json
{ "tg-compact": { "Stop": [ { "type": "command", "command": "python3 ~/.local/bin/tg-agy-compact", "timeout": 10 } ] } }
```

Windows: `"command": "py -3 C:\\path\\to\\tg-agy-compact"`.

## tg-overlay

A project keeps its overlay ( gates and prompts ) in its own repo: `<root>/task-graph-mcp/overlay-<name>.yaml`,
committed, with `name: <name>` inside. `tg-session-start` registers it at every session start; after editing it, run:

```sh
tg-overlay <seat>                 # the tree of the current folder
tg-overlay <seat> --dir <path>    # the tree that holds <path>
```

It POSTs each file to `/api/overlays` as the seat. The server takes it only from a seat tagged `coordinator` ( others
are answered "ignored" ), checks the YAML and that `name:` matches the file, and keeps the last one registered under
each name, ahead of any overlay file of its own. Every seat of the project carries it from its next `connect`
without naming it: the project is the seat name's last word ( `linux1-alpha` -> overlay `alpha` ). Exit codes: 0
every file registered or ignored; 1 one was refused ( its error is printed ); 2 no server.

## tg-codex-seat

Codex does not start a turn when a background command ends, and runs its `SessionStart` hooks only with the next message:
a Codex seat can neither wait with `tg-wait` nor start itself after `/clear`. `tg-start-seat <seat> <tree> codex <model>
--effort E` therefore opens a second tmux window, `helper`, which runs `tg-codex-seat watch`. It runs `tg-wait <seat>`
itself and types into the seat's window: each event, the start sentence in a new chat, a line to carry on after a
compaction. It types only into an empty prompt, and ends with the seat.
It also sends task-graph the link of the seat's chat ( `codex://threads/<chat>?hostId=remote-control%3A<environment>`, both
read from `~/.codex/state_*.sqlite` ), and again after a `/clear`: the `ChatGPT app` button beside the seat's name on the dashboard
then opens the chat there, on a device paired with the seat's machine; the name opens the page `/seat/<seat>`, as every seat's does.
**End a seat with `tg-codex-seat stop <seat>`**: its turn runs in Codex's background server and outlives a killed session. It reads Codex's screen ( 0.180.0 ), so a new
Codex that draws it otherwise can stop it: its log is `~/.cache/task-graph-mcp/codex-seat-<seat>.log`. The seat
runs under Codex's background server with Remote Control on ( no `-c` or `--profile`: either takes it out ), so
`tg-codex-seat launch` writes task-graph into `~/.codex/config.toml` once a machine, its token fetched by
`tg-codex-seat headers`. `tg-start-seat ... --chat <id>` goes on in a copy of an existing chat ( the ChatGPT app
does not list a chat which began in a terminal without the server, even when it is resumed there ). On a
`--host` Windows machine `tg-start-seat` copies it there, with `tg-wait`. Tests: `python3 tools/test_tg_codex_seat.py`.

## tg-start-seat

```sh
tg-start-seat <seat> <tree> <client> <model> [--effort E] [--project P] [--machine M]
              [--start-sentence S] [--host H] [--resume] [--dry-run] [--no-bind] [--no-start]
```

`<client>` is `claude` or `agy`. In order it: binds the seat in task-graph ( `bind_worktree`: `<machine>:<tree>`,
pool `claude` or `antigravity_gemini`, model, effort, project ); starts `tmux new-session -d -s <seat> -c <tree>`
with the client; answers a first run's screens ( Claude Code's security notes; `agy`'s colour scheme and terms - the
data-use opt-in is left unticked; the trust-this-folder prompt ); types `/remote-control` and reads the link; sends it with
`set_remote_url`; types the start sentence. Watch it with `tmux attach -t <seat>`.

**`<model>`.** For `claude`, its model name ( `opus`, `sonnet` ). For `agy`, one whole id as `agy models` prints
it, whose last word is its level: `gemini-4-carbon-high`, not `carbon`. `agy` does not refuse an id it does not
know: it starts its default model and says nothing. So the tool runs `agy models` where the seat starts and refuses
an id that is not listed, and an `--effort` that disagrees with the id's level ( in `--dry-run` too, except with
`--host`, where a dry run makes no ssh call ). After the start it reads the seat's status bar: it prints
`<seat> runs <label>` when the bar names the model asked for, and stops, typing no start sentence, when it names
another.

| Flag / setting | Meaning | Default |
|---|---|---|
| `--effort` | Claude Code's effort level. Give `agy` none: its level is the model id's last word | `medium` |
| `--resume` | the session already runs, stopped at a first-run screen now answered ( Claude Code's Bypass Permissions question, which the tool leaves to the machine's owner ): only turn Remote Control on, send the link, type the start sentence | |
| `--project` | task-graph project | the seat's last word ( `worker1-alpha` -> `alpha` ) |
| `--machine` / `TG_MACHINE` | task-graph's name for this machine | the short host name, lower case |
| `--start-sentence` / `TG_START_SENTENCE` | the first message typed to the seat; placeholders `{seat}`, `{home}` ( home folder where the seat runs ), `{sep}` ( its path separator ) | `You are {seat}; connect to task-graph and start.` |
| `--host` | ssh name of a Windows machine to start the seat on ( below ) | this machine |
| `TG_HOST_MACHINES` | task-graph names for `--host` machines: `winbox=win-01,other=win-02` | the ssh name |
| `--dry-run` | print the bind, the tmux command and the sentence; start nothing | |
| `--no-bind`, `--no-start` | tell task-graph nothing / type no start sentence ( tests ) | |

A flag wins over the environment, the environment over `~/.config/task-graph-mcp.env`, and that over a `tg-site.env`
beside the script ( `NAME=value` lines ): for settings shared by every machine that uses one copy of the tools. For example, to have every
seat read a shared instructions file first:

```sh
# ~/.config/task-graph-mcp.env
TG_MACHINE=buildbox
TG_START_SENTENCE=You are {seat}; read {home}{sep}team-notes{sep}worker.md and start.
```

Exit codes: 0 the seat is up and its link sent; 3 it is up but no link was found ( type it by hand ); 2 a usage or
start failure ( e.g. the tree is not a directory, a tmux session of that name already runs ).

### Windows hosts ( `--host` )

`--host <ssh name>` starts the seat on a Windows machine over ssh ( key login, `BatchMode` ). There tmux is psmux
( `winget install marlocarlo.psmux` ), `<tree>` is a Windows path, `agy` is `%USERPROFILE%\.gemini\bin\agy.exe`,
and `claude` is the newest Claude Code VS Code extension's own `claude.exe`. The session is started by a one-off
scheduled task run in the user's desktop logon ( `schtasks /it` ), because a process started straight from an ssh key
login sees none of the user's sign-ins and the client comes up logged out. So the desktop logon must stay signed in.
The task's command is written to `%USERPROFILE%\.local\bin\tg-seat-<seat>.cmd`, and the task is deleted once the
session runs. Arguments containing `"` or `%` are refused.

## Tests

```sh
python3 tools/test_tg_wait.py
python3 tools/test_tg_seat_tools.py
python3 tools/test_tg_overlay.py
# or: python3 -m pytest tools/ -q
```

They run the tools against a local fake server and `tg-start-seat --dry-run`; nothing is started.

# Task Graph MCP Server

**One coordinator, many AI coding seats, one shared task graph.**

This is a fork of [Oortonaut/task-graph-mcp](https://github.com/Oortonaut/task-graph-mcp), with thanks to its author
for the original server: the task graph, phases, prompts, gates, claiming and file coordination below are theirs.
This fork turns it into the hub of a team of AI coding sessions run side by side for days: one coordinator session
deals work to worker seats, every seat waits on the server instead of polling, findings are kept and graded like a
bug database, quota is watched and spent rather than hoarded, and a web dashboard shows it all, on a desktop or a
phone. See [Changes from upstream](#changes-from-upstream).

**Supported clients: Claude Code, Antigravity ( Gemini ) and, for worker seats, Codex CLI ( OpenAI ).** That is the
design: the subscriptions side by side, each used for what it is best at. The server itself speaks plain MCP; supporting
another client would mostly mean a seat-starting script and its quota reading.

## How a team runs on it

- **A coordinator** ( a Claude Code session ) writes the work as tasks, deals each to a seat, reads what comes back,
  and files what it finds as graded findings.
- **Worker seats** ( Claude Code, Antigravity or Codex sessions, often in tmux ) each hold one task at a time, in their own
  clone, and report the commit and what they ran on the task.
- **Every seat waits on the server** with `tools/tg-wait` in the background: a long poll that wakes it when a task is
  dealt to it, a notice arrives, or ( for a coordinator ) a seat of its project changes. No polling, no idle tokens.
- **The quota poller** ( `quota/` ) reads each subscription pool every 2 minutes, judges whether it lasts to its
  reset at the rate it is being spent, and tells the coordinators when to wind down or stand down; each
  coordinator decides what its own seats do. No worker hears a directive.
- **The dashboard** ( `--ui web` ) shows the team: who works on what, in which project and tree, the tasks, the
  findings, the notices, the quota and its settings.

## What this fork adds

| Area | What |
|---|---|
| **Transport** | Streamable HTTP ( `--http` ) with an optional bearer token: one server shared by every seat on a machine or a tailnet; `/mcp` ( full tools ), `/mcp/worker` ( a slim 4-tool profile: `my_task`, `report`, `files`, `ask` ), and plain HTTP endpoints for scripts |
| **Waiting** | `wait_for_events` and `/api/wait`: a seat sleeps until something concerns it; `tools/tg-wait` keeps one armed in the background |
| **Notices** | `/api/notices`: a one-line message to a seat or to a project's coordinators; held until a seat is idle when asked; scheduled notices ( once or daily, local time ) |
| **Seats** | `GET /api/seats`: every seat as one list - its project, machine and tree, the model and effort it runs, its task and that task's graded effort, down or not - with each project's coordinator: what a monitor or a coordinator reads seats from |
| **Hand-offs** | `handoff_self`: a session leaves a note for its own next context; `tools/tg-session-start` gives it back after `/clear` ( a Claude Code SessionStart hook ) |
| **Findings** | Any task can be graded as a finding: project, class ( release, soon, nit, later ), who it suits, effort, estimate, what it waits on; regraded, never deleted; `findings` is the chart; test gates for findings in testing |
| **Seats and trees** | Canonical machine and project registries (`register_machine`, `list_machines`, `register_project`, `list_projects`); trees registered without a seat (`register_tree`, `retire_tree`) and queried with `list_worktrees(project=..., free=true)`; seats bound to worktrees (`bind_worktree`, `machine:/path`), one active lease per tree; model and effort per seat; a seat that is down is marked and not dealt to |
| **Quota** | `quota/`: Claude, Codex and Antigravity pools, burn rate, wind-down / stand-down directives that reach the coordinators on their next call; each coordinator decides what its seats do, and no worker hears one |
| **Questions** | `ask`: a seat's question reaches its coordinator and the owner; a seat stuck on a question in its client's screen ( tmux ) is seen and reported |
| **Remote Control** | Each seat's Remote Control link on the dashboard, so a session can be reached from a phone |
| **Dashboard** | Team view by coordinator, a sortable Workers table ( task, project, coordinator, model, effort, workspace ), Tasks, Findings, Notices, Machines ( load, memory, free disk space, who holds the CPUs ), Quota, Settings; works on a phone |
| **Gates** | Per-project overlays, kept in each project's repo ( `task-graph-mcp/overlay-<name>.yaml` ) and registered by its coordinator ( `tools/tg-overlay`, and the SessionStart hook at every start ); e.g. a task leaves `working` only with its commit and report attached |

## Quick start

```bash
git clone https://github.com/davidbien/task-graph-mcp.git
cd task-graph-mcp
cargo build --release
# the server, with the dashboard, for every seat on this machine:
./target/release/task-graph-mcp --http 127.0.0.1:31995 --ui web --ui-port 31994
```

Add it to each client as an HTTP MCP server, e.g. Claude Code:

```bash
claude mcp add --transport http task-graph http://127.0.0.1:31995/mcp
# a worker seat that should see only the slim tools:
claude mcp add --transport http task-graph http://127.0.0.1:31995/mcp/worker
```

Then install the client tools ( [tools/README.md](tools/README.md) ) and, if you want the Quota page, the quota
poller ( [quota/README.md](quota/README.md) ). The dashboard is at http://127.0.0.1:31994/.

A seat's first moves:

```
connect(worker_id="worker1-alpha", tags=["worker"], model="opus", effort="high")
# in the background, all the time:  tg-wait worker1-alpha
list_tasks(ready=true) / claim(...) / update(status="working") ... update(status="completed", attachments=[commit, report])
```

The original stdio mode still works ( `task-graph-mcp --stdio` ), one server process per client.

## Security

The HTTP API refuses a non-loopback address without a token ( `--http-token` / `TASK_GRAPH_TOKEN` ). **The
dashboard has no login, its SQL page and bulk routes can change the database, and a Codex seat's page types to
that seat**: keep it on loopback, or reach it
over a private network you trust ( a tailnet ), never the open internet.

## Optional parts

| Part | Needs | Without it |
|---|---|---|
| Quota page and directives | `quota/` running, with Claude Code's status line hook, `codex` and/or `agy` | the Quota page is empty; no wind-down orders |
| Remote Control links | Claude Code or agy with Remote Control on | names are plain text |
| Questions seen on screen | seats in tmux on the server's machine | `ask` still works |
| A Codex seat's screen, and typing to it, from the dashboard | the seat in tmux, started by `tools/tg-start-seat`; on another machine too with `TG_SEAT_HOSTS` ( `machine=ssh name,...` ), ssh by key and Python 3 there | its name is plain text |
| Coordinators told when a machine with their seats on it is too hot, or in use and sends no temperature | `TG_HEAT_ALERT`, `machine=85,other=99`: each machine's maximum in degrees C; `TG_STATS_COMMANDS`, `local=tg-cpus stats;sshname=tg-cpus stats`: asked once a minute | nobody watches the heat |
| The microphone on a Codex seat's page | `TG_DASHBOARD_URL`, the dashboard's https address ( `tailscale serve --bg --https=443 http://127.0.0.1:31994` ) | it works on the server's machine only |
| Phone alerts | `TASK_GRAPH_NTFY_URL` ( an ntfy topic ) | questions show on the dashboard only, and nobody is told of a coordinator whose wait has stopped ( its phone alert comes after 5 silent minutes ). `TG_PHONE_COORDINATORS_ONLY=1`: only coordinators reach the phone, and that alert; what a worker asks goes to its coordinators |
| Link to your own monitor | `TG_MONITOR_URL` ( an http or https address ) | no "Phone monitor" link in the dashboard's menu |
| Starting seats | `tools/tg-start-seat`, tmux ( psmux on Windows ) | start sessions by hand |

## Changes from upstream

Forked from Oortonaut/task-graph-mcp at `75f71d6` ( March 2026 ). Besides the additions above:

- Fixes: worker details on the dashboard that never loaded; reconnects that lost a seat's claim or tags; hardened
  HTTP, SQL and path handling; sessions revived across a server restart.
- New migrations V009 to V022 ( directives, shared worktrees, held and scheduled notices, grades and pins, remote
  links, registered overlays, seat memory, machine/project/tree registry ). An upstream database upgrades in place.
- Upstream's published crate and release binaries are the original server, not this fork: build from source.

The full list is in `git log 75f71d6..`.

## Reference

The sections below document the server's core, much of it from upstream.

### CLI options ( see `task-graph-mcp --help` for all )

```
task-graph-mcp [OPTIONS]

Options:
  -c, --config <FILE>     Path to configuration file
  -d, --database <FILE>   Path to database file (overrides config)
  -v, --verbose           Enable verbose logging
  -h, --help              Print help
  -V, --version           Print version
```

## Configuration

> **Full reference**: See [docs/CONFIGURATION.md](docs/CONFIGURATION.md) for complete configuration documentation including workflows, prompts, gates, roles, and tags.

Create `.task-graph/config.yaml`:

```yaml
server:
  db_path: .task-graph/tasks.db
  media_dir: .task-graph/media  # Directory for file attachments
  skills_dir: .task-graph/skills  # Custom skill overrides
  stale_timeout_seconds: 900
  default_format: json  # or markdown

paths:
  style: relative  # or project_prefixed

auto_advance:
  enabled: false        # Auto-transition unblocked tasks
  target_state: ready   # Target state (requires custom state in states config)
```

### States Configuration

Task states are configurable. Default states: `pending`, `working`, `completed`, `failed`, `cancelled`.

To add a `ready` state for auto-advance:

```yaml
states:
  initial: pending
  disconnect_state: pending  # State for tasks when owner disconnects (must be untimed)
  blocking_states: [pending, working]
  definitions:
    pending:
      exits: [ready, working, cancelled]
    ready:
      exits: [working, cancelled]
    working:
      exits: [completed, failed, pending]
      timed: true    # Time in this state counts toward time_actual_ms
    completed:
      exits: []
    failed:
      exits: [pending]
    cancelled:
      exits: []

auto_advance:
  enabled: true
  target_state: ready
```

See [SCHEMA.md](SCHEMA.md#states-configuration) for full documentation on state definitions.

### Dependencies Configuration

Dependency types define how tasks relate to each other. Default types: `blocks`, `follows`, `contains`, `duplicate`, `see-also`, `relates-to`.

```yaml
dependencies:
  definitions:
    blocks:
      display: horizontal  # Same-level relationship
      blocks: start        # Blocks claiming the dependent task
    follows:
      display: horizontal
      blocks: start
    contains:
      display: vertical    # Parent-child relationship
      blocks: completion   # Blocks completing the parent
    duplicate:
      display: horizontal
      blocks: none         # Informational only
    see-also:
      display: horizontal
      blocks: none
    relates-to:
      display: horizontal
      blocks: none
```

| Property | Values | Description |
|----------|--------|-------------|
| `display` | `horizontal`, `vertical` | Visual relationship (same-level vs parent-child) |
| `blocks` | `none`, `start`, `completion` | What the dependency blocks |

### Attachments Configuration

Preconfigured attachment keys provide default MIME types and modes, reducing boilerplate when attaching common content types.

```yaml
attachments:
  unknown_key: warn  # allow | warn (default) | reject
  definitions:
    commit:
      mime: text/git.hash
      mode: append
    checkin:
      mime: text/p4.changelist
      mode: append
    meta:
      mime: application/json
      mode: replace
    note:
      mime: text/plain
      mode: append
```

| Property | Values | Description |
|----------|--------|-------------|
| `unknown_key` | `allow`, `warn`, `reject` | Behavior for undefined attachment keys |
| `definitions.<key>.mime` | MIME type string | Default MIME type for this key |
| `definitions.<key>.mode` | `append`, `replace` | Default mode (append keeps existing, replace overwrites) |

**Built-in defaults**:

| Key | MIME Type | Mode | Use Case |
|-----|-----------|------|----------|
| `commit` | text/git.hash | append | Git commit hashes |
| `checkin` | text/p4.changelist | append | Perforce changelists |
| `changelist` | text/plain | append | Files changed |
| `meta` | application/json | replace | Structured metadata |
| `note` | text/plain | append | General notes |
| `log` | text/plain | append | Log output |
| `error` | text/plain | append | Error messages |
| `output` | text/plain | append | Command/tool output |
| `diff` | text/x-diff | append | Patches and diffs |
| `plan` | text/markdown | replace | Plans and specs |
| `result` | application/json | replace | Structured results |
| `context` | text/plain | replace | Current context/state |

**Usage**:
```
# MIME and mode auto-filled from config:
attach(task="123", name="commit", content="abc1234")
# → mime=text/git.hash, mode=append

attach(task="123", name="meta", content='{"v":1}')
# → mime=application/json, mode=replace (overwrites existing meta)

# Explicit values override defaults:
attach(task="123", name="commit", mime="text/plain", content="override")
```

Environment variables:
- `TASK_GRAPH_CONFIG_PATH`: Path to configuration file (takes precedence over `.task-graph/config.yaml`)
- `TASK_GRAPH_DB_PATH`: Database file path (fallback if no config file)
- `TASK_GRAPH_MEDIA_DIR`: Media directory for file attachments (fallback if no config file)
- `TASK_GRAPH_LOG_DIR`: Log directory path (fallback if no config file)

## MCP Tools

### Worker Management

| Tool | Description |
|------|-------------|
| `connect(worker_id?, tags?, workflow?, force?, db_path?, media_dir?, log_dir?, config_path?, overlays?: str[])` | Register a worker. Optional `workflow` selects named workflow (solo, swarm, relay, hierarchical). Returns `worker_id` and active `paths`. |
| `disconnect(worker_id: worker_str, final_status?: status_str = "pending")` | Unregister worker and release all claims/locks. |
| `list_agents(tags?: str[], file?: filename, task?: task_str, depth?: int, stale_timeout?: int)` | List connected workers with filters. |
| `cleanup_stale(timeout?: int, final_status?: status_str)` | Evict stale workers and release their claims. |
| `add_overlay(worker_id: str, overlay: str)` | Add a dynamic workflow overlay to a connected worker. |
| `remove_overlay(worker_id: str, overlay: str)` | Remove a workflow overlay from a connected worker. |

### Task CRUD

| Tool | Description |
|------|-------------|
| `create(description: str, id?: task_str, parent?: task_str, priority?: int = 5, points?: int, time_estimate_ms?: int, tags?: str[])` | Create a task. Priority 0-10 (higher = more important). |
| `create_tree(tree, parent?, child_type?, sibling_type?)` | Create nested task tree. `child_type` (default: "contains") for parent→child deps, `sibling_type` for sibling deps. |
| `get(task: task_str)` | Get task by ID with attachment metadata and counts. |
| `list_tasks(status?: status_str[], ready?: bool, blocked?: bool, claimed?: bool, owner?: worker_str, parent?: task_str, recursive?: bool, agent?: worker_str, tags_any?: str[], tags_all?: str[], sort_by?: str, sort_order?: str, limit?: int, offset?: int)` | Query tasks with filters. Use `ready=true` for claimable tasks. |
| `update(worker_id: worker_str, task: task_str, status?: status_str, phase?: str, assignee?: worker_str, title?: str, description?: str, priority?: int, points?: int, tags?: str[], needed_tags?: str[], wanted_tags?: str[], time_estimate_ms?: int, reason?: str, force?: bool, attachments?: object[])` | Update task. Status/phase changes auto-manage ownership and trigger prompts. Include `attachments` to record commits/changelists. |
| `delete(worker_id: worker_str, task: task_str, cascade?: bool, reason?: str, obliterate?: bool, force?: bool)` | Delete task. Soft delete by default; `obliterate=true` for permanent. |
| `scan(task: task_str, before?: int, after?: int, above?: int, below?: int)` | Scan task graph in multiple directions. Depth: 0=none, N=levels, -1=all. |
| `search(query: str, limit?: int = 20, include_attachments?: bool, status_filter?: status_str)` | FTS5 search. Supports phrases, prefix*, AND/OR/NOT, title:word. |
| `rename(worker_id: worker_str, task: task_str, new_id: task_str)` | Atomically rename a task ID across all referencing tables. |

### Task Claiming

| Tool | Description |
|------|-------------|
| `claim(worker_id: worker_str, task: task_str, force?: bool)` | Claim a task. Fails if deps unsatisfied, at limit, or lacks tags. Use `force` to steal. |

**Note**: Release via `update(status="pending")`. Complete via `update(status="completed")`. Status changes auto-manage ownership.

### Dependencies

| Tool | Description |
|------|-------------|
| `link(from: task_str\|task_str[], to: task_str\|task_str[], type?: dep_str = "blocks")` | Create dependencies. Types: blocks, follows, contains, duplicate, see-also, relates-to. |
| `unlink(from: task_str\|"*", to: task_str\|"*", type?: dep_str)` | Remove dependencies. Use `*` as wildcard. |
| `relink(prev_from: task_str[], prev_to: task_str[], from: task_str[], to: task_str[], type?: dep_str = "contains")` | Atomically move dependencies (unlink then link). |

### Tracking

| Tool | Description |
|------|-------------|
| `thinking(worker_id: worker_str, thought: str, tasks?: task_str[])` | Broadcast live status. Visible to other workers. Refreshes heartbeat. |
| `task_history(task: task_str, states?: status_str[])` | Get status transition history with time tracking. |
| `project_history(from?: datetime_str, to?: datetime_str, states?: status_str[], limit?: int = 100)` | Project-wide history with date range filters. |
| `log_metrics(worker_id: worker_str, task: task_str, cost_usd?: float, values?: int[8])` | Log metrics (aggregated). |
| `get_metrics(task: task_str\|task_str[])` | Get metrics for task(s). |
| `quota(worker_id: worker_str)` | For coordinators: what is left of every quota pool's 5-hour window and week, when it resets, how old the reading is, how fast it falls over the last 30 minutes, 1 hour and 3 hours, and when it would be empty if that is before the reset. Needs the quota poller. |
| `reading_costs(worker_id: worker_str, find: str?, limit: int?)` | For coordinators: whether one more reading fits in what is left of each service's week: what one usually takes, by model, effort and kind ( task tag `reading:whole` or `reading:part` ), what is left and what would be. With `find`, what finished tasks took. Needs the quota poller. |
| `give_feedback(message: str, category?: str, sentiment?: str, agent_id?: str, tool_name?: str, task_id?: str)` | Record feedback about tools, workflows, or UX. Enabled by default; rejects writes past size limit (default: 1MB). |
| `list_feedback()` | Read the feedback markdown file. |

### Groups: seats which work together

| Tool | Description |
|------|-------------|
| `collaborate(worker_id: worker_str, group?: str, brief?: str, members?: [{seat, part?}], kind?: str, tasks?: task_str[], report_every?: int, remove?: str[], end?: bool, reason?: str)` | For coordinators: put two or more seats in a group which talks directly, e.g. on one reading or design, or one who repairs and one it can ask. The coordinator decides who does what; the server lays down no roles. Each member is told who the others are, one not started yet when it connects. With an existing group: changes only what is given. |
| `group_post(worker_id: worker_str, text: str, to?: worker_str[], group?: str)` | Send a message to all the others of the group, or to some. It wakes them, not the sender and not the coordinator, and is kept. |
| `group_read(group?: str, worker_id?: worker_str, since?: int, limit?: int)` | The brief, the members and what was said; without a group, the live groups. |

The dashboard's Groups page shows what was said, and a task's page links to its groups. With the quota poller, the
coordinator is told of a member which is gone, or has done nothing for 15 minutes since a message to it.

### File Coordination

| Tool | Description |
|------|-------------|
| `mark_file(worker_id: worker_str, file: filename\|filename[], task?: task_str, reason?: str)` | Mark file(s) to signal intent. Advisory, non-blocking. |
| `unmark_file(worker_id: worker_str, file?: filename\|filename[]\|"*", task?: task_str, reason?: str)` | Remove marks. Use `*` for all. |
| `list_marks(files?: filename[], worker_id?: worker_str, task?: task_str)` | Get current file marks. |
| `mark_updates(worker_id: worker_str)` | Poll for mark changes since last call. |

### Attachments

| Tool | Description |
|------|-------------|
| `attach(task: task_str\|task_str[], name: str, content?: str, mime?: mime_str, file?: filename, store_as_file?: bool, mode?: str)` | Add attachment. Use `file` for reference, `store_as_file` for media storage. |
| `attachments(task: task_str, name?: str, mime?: mime_str)` | Get attachment metadata. Glob patterns supported for name. |
| `detach(worker_id: worker_str, task: task_str, name: str, delete_file?: bool)` | Delete attachment by name. |

### Advanced

| Tool | Description |
|------|-------------|
| `check_gates(task: task_str)` | Check gate requirements before status/phase transition. Returns unsatisfied gates with pass/warn/fail status. |
| `get_advisory(topic?: str, task?: task_str, worker_id?: worker_str)` | Get governance advisory guidance. Without topic: lists all topics. With topic: returns full advisory content with template expansion. |
| `query(sql: str, params?: str[], limit?: int = 100, format?: str)` | Execute read-only SQL. SELECT only. Requires permission. |
| `get_schema(table?: str, include_sql?: bool)` | Get database schema. Returns table names, columns, types, and foreign keys. |
| `get_prompts(status?: str, phase?: str, task?: task_str, worker_id?: worker_str)` | Get workflow prompts. Without params: lists triggers. With status/phase: returns expanded prompts for that transition. |
| `list_workflows()` | List available workflow configurations (solo, swarm, relay, hierarchical, etc.). |
| `list_skills()` | List available bundled skills with descriptions. |
| `get_skill(name: str)` | Get full content of a bundled skill. |

## MCP Resources

| URI | Description |
|-----|-------------|
| `query://tasks/all` | Full task graph with dependencies |
| `query://tasks/ready` | Tasks ready to claim |
| `query://tasks/blocked` | Tasks blocked by dependencies |
| `query://tasks/claimed` | All claimed tasks |
| `query://tasks/agent/{id}` | Tasks owned by an agent |
| `query://tasks/tree/{id}` | Task with all descendants |
| `query://files/marks` | All file marks |
| `query://agents/all` | Registered agents |
| `query://stats/summary` | Aggregate statistics |
| `config://current` | All configuration in one response |
| `config://states` | Task state definitions |
| `config://phases` | Phase definitions |
| `config://dependencies` | Dependency type definitions |
| `config://tags` | Tag definitions |
| `docs://index` | List all available documentation files |
| `docs://search/{query}` | Full-text search across documentation |
| `docs://skills/list` | List available skills |
| `docs://skills/{name}` | Get specific skill content |
| `docs://workflows/list` | List available workflows |
| `docs://workflows/{name}` | Get workflow details |
| `docs://overlays/list` | List available overlays |
| `docs://overlays/{name}` | Get overlay details |
| `docs://{path}` | Specific documentation file content |

## Task Tree Structure

Create hierarchical tasks with `create_tree`:

```json
{
  "tree": {
    "title": "Implement auth",
    "children": [
      { "title": "Design schema" },
      { "title": "Write migrations" },
      { "title": "Implement endpoints", "children": [
        { "title": "Login endpoint" },
        { "title": "Logout endpoint" },
        { "title": "Refresh endpoint" }
      ]},
      { "title": "Write tests" }
    ]
  },
  "sibling_type": "follows"
}
```

### Tree Node Fields

| Field | Description |
|-------|-------------|
| `title` | Task title (required for new tasks) |
| `description` | Task description |
| `id` | Custom task ID (UUID7 generated if omitted) |
| `ref` | Reference existing task by ID (other fields ignored when set) |
| `priority` | Priority 0-10 (default 5) |
| `points` | Story points / complexity estimate |
| `time_estimate_ms` | Estimated duration in milliseconds |
| `tags` | Categorization tags for the task |
| `needed_tags` | Agent must have ALL of these tags to claim (AND) |
| `wanted_tags` | Agent must have AT LEAST ONE of these tags to claim (OR) |
| `children` | Nested child nodes |

### Top-Level Parameters

| Parameter | Default | Description |
|-----------|---------|-------------|
| `tree` | required | Root node of the task tree |
| `parent` | null | Attach tree root to existing parent task |
| `child_type` | "contains" | Dependency type from parent to children |
| `sibling_type` | null | Dependency type between siblings ("follows" for sequential, null for parallel) |

### Referencing Existing Tasks

Use `ref` to integrate existing tasks into a tree structure:

```json
{
  "tree": {
    "title": "Sprint 5",
    "children": [
      { "title": "New feature" },
      { "ref": "existing-task-id" },
      { "title": "Another task" }
    ]
  },
  "sibling_type": "follows"
}
```

## Tag-Based Affinity

Workers declare capabilities via tags when connecting. Tasks can require specific tags to control which workers can claim them.

**Example tag categories:**
- **Model capabilities**: `image-in`, `audio-out`, `video-in`, `code`, `bulk`
- **Access levels**: `prod-access`, `admin`, `external`
- **Specializations**: `rust`, `python`, `frontend`, `database`

*Note: Roles like coordinator/reviewer/deployer are better represented using phases.*

**Task requirements:**
- `needed_tags` (AND): Agent must have ALL of these
- `wanted_tags` (OR): Agent must have AT LEAST ONE

```json
{
  "title": "Analyze screenshot and generate code",
  "needed_tags": ["image-in", "code"],
  "wanted_tags": ["bulk"]
}
```

```json
{
  "title": "Deploy to production",
  "phase": "deploy",
  "needed_tags": ["prod-access"],
  "wanted_tags": ["aws", "gcp"]
}
```

## Workflows and Phases

### Phases

Tasks can have a `phase` to categorize the type of work being performed:

```json
{
  "title": "Add authentication",
  "phase": "implement"
}
```

Built-in phases: `explore`, `implement`, `review`, `test`, `security`, `deploy`, `triage`, `diagnose`, `design`, `plan`, `doc`, `integrate`, `monitor`, `optimize`

Phases enable:
- **Transition prompts** — Automatic guidance when entering/exiting phases
- **Gates** — Requirements that must be satisfied before phase transitions
- **Role-based routing** — In relay workflows, specialists own specific phases

### Named Workflows

Pre-built workflow topologies optimize for different coordination patterns:

| Workflow | Description | Best For |
|----------|-------------|----------|
| `solo` | Single agent, full autonomy | Simple tasks, prototyping |
| `swarm` | Parallel generalists, pull-based | High throughput, independent tasks |
| `relay` | Sequential specialists, handoffs | Complex tasks, domain expertise |
| `hierarchical` | Lead/worker delegation | Large projects, team coordination |
| `push` | Push-based task distribution topology | Centralized assignment, load balancing |
| `kanban` | Board-style task management with WIP limits | Continuous flow, visual tracking |
| `sprint` | Time-boxed iteration planning | Scrum teams, fixed cadence |

Select a workflow on connect:

```
connect(worker_id="agent-1", workflow="swarm")
```

Each workflow provides tailored prompts and coordination guidance. See [WORKFLOW_TOPOLOGIES.md](docs/WORKFLOW_TOPOLOGIES.md) for detailed patterns.

### Transition Prompts

Agents receive automatic guidance when status or phase changes:

```yaml
# workflows.yaml
states:
  working:
    prompts:
      enter: |
        You are now working on this task.
        From {{current_status}} you can transition to: {{valid_exits}}
      exit: |
        Before leaving:
        - [ ] Attach results
        - [ ] Log costs
```

Prompts support template variables: `{{current_status}}`, `{{valid_exits}}`, `{{current_phase}}`, `{{valid_phases}}`

### Gates

Gates are requirements that must be satisfied before status or phase transitions:

```yaml
gates:
  status:working:
    - type: gate/tests
      enforcement: warn
      description: "Tests must pass"
```

Satisfy a gate by attaching evidence:

```
attach(task="123", type="gate/tests", content="All tests passing")
```

Enforcement levels: `allow` (advisory), `warn` (blocks unless `force=true`), `reject` (hard block)

## File Coordination

Agents can coordinate file edits using advisory marks with change tracking:

```
Worker A: connect() -> "worker-a"
Worker A: mark_file("worker-a", "src/main.rs", "refactoring")
Worker B: connect() -> "worker-b"
Worker B: mark_updates("worker-b") -> sees worker-a's mark
Worker A: unmark_file("worker-a", "src/main.rs", "ready for review")
Worker B: mark_updates("worker-b") -> sees removal with reason
Worker B: mark_file("worker-b", "src/main.rs", "adding tests")
```

## Architecture

```
 coordinator ( Claude Code )     worker seats ( Claude Code, Antigravity, Codex )   quota poller   dashboard ( browser, phone )
          |  /mcp                        |  /mcp/worker or /mcp                      | /api           | :31994
          +------------------------------+-------------------------------------------+----------------+
                                         |
                              task-graph-mcp --http  ( one process )
                                         |
                                  SQLite ( WAL )  tasks.db
```

- **Transport**: Streamable HTTP shared by every seat ( or stdio, one process per client, as upstream )
- **Waking**: long polls on `/api/wait`; each seat keeps `tg-wait` armed
- **Database**: SQLite with WAL mode
- **Deployment**: one binary plus Python 3 scripts ( standard library only ) for the tools and the poller

## Compared to Alternatives

| | Task Graph | Linear task lists | Custom databases |
|---|---|---|---|
| Workflow phases | ✓ Built-in with prompts | ✗ Manual tracking | DIY |
| Quality gates | ✓ Configurable enforcement | ✗ | DIY |
| Multi-agent safe | ✓ Atomic claims, file locks | ✗ Race conditions | Maybe, DIY |
| Dependency tracking | ✓ DAG with cycle detection | ✗ Manual ordering | DIY |
| MCP native | ✓ First-class | ✗ Wrapper needed | ✗ Wrapper needed |
| Token accounting | ✓ Built-in | ✗ | DIY |
| Setup required | None | None | Database server |

## Documentation

| Document | Description |
|----------|-------------|
| [CONFIGURATION.md](docs/CONFIGURATION.md) | Complete configuration reference (config.yaml, workflows, prompts, gates, tags) |
| [SCHEMA.md](docs/SCHEMA.md) | Database schema and state machine documentation |
| [DESIGN.md](docs/DESIGN.md) | Architecture and design decisions |
| [WORKFLOW_TOPOLOGIES.md](docs/WORKFLOW_TOPOLOGIES.md) | Multi-agent workflow patterns (solo, swarm, relay, hierarchical) |
| [EXPORT_IMPORT.md](docs/EXPORT_IMPORT.md) | Data export and import functionality |
| [PROCESSES.md](docs/PROCESSES.md) | Release process, changelog maintenance |
| [GATES.md](docs/GATES.md) | Workflow gate conditions and enforcement |
| [METRICS.md](docs/METRICS.md) | Experiment metrics definitions and SQL examples |
| [IDEAS.md](docs/IDEAS.md) | Ideas raised but not yet decided |
| [tools/README.md](tools/README.md) | The client tools: tg-wait, tg-session-start, tg-start-seat |
| [quota/README.md](quota/README.md) | The quota poller: pools, states, directives, config |

## License

Apache 2.0, as upstream. The original work is Oortonaut's ( [Oortonaut/task-graph-mcp](https://github.com/Oortonaut/task-graph-mcp) ); the changes listed above are this fork's.

---

Built for AI agents that need structured workflows and reliable coordination.

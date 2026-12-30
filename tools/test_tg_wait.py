#!/usr/bin/env python3
"""Tests tools/tg-wait against a local fake HTTP server. Standard library only.

Run: python3 tools/test_tg_wait.py   ( Windows: py tools\\test_tg_wait.py ), or python3 -m pytest tools/ -q
"""
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import urllib.parse

TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "tg-wait")
SECRET = "super-secret-test-token-do-not-print"


class FakeState:
    def __init__(self, responses):
        self.responses = list(responses)
        self.requests = []
        self.lock = threading.Lock()


def make_handler(state):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass

        def do_GET(self):
            parsed = urllib.parse.urlparse(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            auth = self.headers.get("Authorization", "")
            with state.lock:
                state.requests.append((parsed.path, qs, auth))
                if auth != f"Bearer {SECRET}":
                    code, body = 401, {"error": "unauthorized"}
                elif state.responses:
                    code, body = state.responses.pop(0)
                else:
                    code, body = 200, {"events": [], "timed_out": True, "cursor": 0}
            raw = json.dumps(body).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    return Handler


def run_server(responses):
    state = FakeState(responses)
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, state, f"http://127.0.0.1:{srv.server_address[1]}"


def run_tool(args, home, env_extra=None):
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": home,
        "USERPROFILE": home,
        "LOCALAPPDATA": os.path.join(home, "AppData"),
        "XDG_CACHE_HOME": os.path.join(home, ".cache"),
    }
    if env_extra:
        env.update(env_extra)
    return subprocess.run(
        [sys.executable, TOOL, *args],
        capture_output=True,
        text=True,
        env=env,
        timeout=15,
    )


def run_checks():
    failures = 0

    def check(name, cond, detail=""):
        nonlocal failures
        print(("ok    " if cond else "FAIL  ") + name)
        if not cond:
            failures += 1
            if detail:
                print("     ", detail)

    with tempfile.TemporaryDirectory() as home:
        # 1. Missing config exits 2
        p = run_tool(["worker1-alpha"], home)
        check("missing config exits 2", p.returncode == 2 and "could not find" in p.stderr, p.stderr)

        # 2. Loops silently on timeout, then wakes on event and saves cursor
        srv, state, base = run_server([
            (200, {"events": [], "timed_out": True, "cursor": 4, "directive_cursor": 1, "worker_event_cursor": 2}),
            (200, {"events": ["[H#3] handoff"], "timed_out": False, "cursor": 4, "directive_cursor": 1, "worker_event_cursor": 3}),
        ])
        try:
            env_dir = os.path.join(home, ".config")
            os.makedirs(env_dir, exist_ok=True)
            with open(os.path.join(env_dir, "task-graph-mcp.env"), "w", encoding="utf-8") as f:
                f.write(f"TASK_GRAPH_HTTP_ADDR={base.replace('http://', '')}\nTASK_GRAPH_TOKEN={SECRET}\n")
            p = run_tool(["worker1-alpha", "--timeout-s", "1"], home)
            data = json.loads(p.stdout) if p.stdout.strip() else {}
            check(
                "loops across timeout and exits 0 on event",
                p.returncode == 0 and data.get("events") == ["[H#3] handoff"] and len(state.requests) == 2,
                f"rc={p.returncode} reqs={len(state.requests)} out={p.stdout!r} err={p.stderr!r}",
            )
            check(
                "never prints bearer token",
                SECRET not in p.stdout and SECRET not in p.stderr,
            )
            second_qs = state.requests[1][1]
            check(
                "passes worker_ids, heartbeat_worker, and advances cursors between polls",
                second_qs.get("worker_ids") == ["worker1-alpha"]
                and second_qs.get("heartbeat_worker") == ["worker1-alpha"]
                and second_qs.get("since_id") == ["4"]
                and second_qs.get("since_worker_event_id") == ["2"],
                str(second_qs),
            )
        finally:
            srv.shutdown()
            srv.server_close()

        # 3. Persisted cursor is reused on next invocation (--once)
        srv, state, base = run_server([
            (200, {"events": [], "timed_out": True, "cursor": 4, "directive_cursor": 1, "worker_event_cursor": 3}),
        ])
        try:
            p = run_tool(["worker1-alpha", "--url", base, "--once", "--timeout-s", "1"], home)
            first_qs = state.requests[0][1]
            check(
                "persisted cursor reused on re-arm",
                p.returncode == 0 and first_qs.get("since_worker_event_id") == ["3"],
                str(first_qs),
            )
        finally:
            srv.shutdown()
            srv.server_close()

        # 4. --all omits worker_ids
        srv, state, base = run_server([
            (200, {"events": [], "timed_out": True, "cursor": 0, "directive_cursor": 0, "worker_event_cursor": 0}),
        ])
        try:
            p = run_tool(["--all", "--name", "orc-alpha", "--url", base, "--once", "--timeout-s", "1"], home)
            check(
                "--all watches without worker_ids filter, sends seat and heartbeat_worker for --name",
                p.returncode == 0
                and "worker_ids" not in state.requests[0][1]
                and state.requests[0][1].get("seat") == ["orc-alpha"]
                and state.requests[0][1].get("heartbeat_worker") == ["orc-alpha"],
                str(state.requests[0][1]),
            )
        finally:
            srv.shutdown()
            srv.server_close()

        # 5. --no-heartbeat omits heartbeat_worker
        srv, state, base = run_server([
            (200, {"events": [], "timed_out": True, "cursor": 0, "directive_cursor": 0, "worker_event_cursor": 0}),
        ])
        try:
            p = run_tool(["worker1-alpha", "--no-heartbeat", "--no-cursor-file", "--url", base, "--once", "--timeout-s", "1"], home)
            check(
                "--no-heartbeat omits heartbeat_worker",
                p.returncode == 0 and "heartbeat_worker" not in state.requests[0][1],
                str(state.requests[0][1]),
            )
        finally:
            srv.shutdown()
            srv.server_close()

        # 5a. --all takes its project from --name; --project overrides; --all-projects and a seat's wait send none
        srv, state, base = run_server([
            (200, {"events": [], "timed_out": True, "cursor": 0, "directive_cursor": 0, "worker_event_cursor": 0}),
        ] * 4)
        try:
            common = ["--no-cursor-file", "--url", base, "--once", "--timeout-s", "1"]
            run_tool(["--all", "--name", "orc-alpha"] + common, home)
            run_tool(["--all", "--name", "buildbox-beta", "--project", "beta-docs"] + common, home)
            run_tool(["--all", "--name", "orc-alpha", "--all-projects"] + common, home)
            run_tool(["worker1-alpha"] + common, home)
            qs = [r[1] for r in state.requests]
            check(
                "--all sends project from --name ( alpha ), --project overrides, --all-projects and a seat send none",
                len(qs) == 4
                and qs[0].get("project") == ["alpha"]
                and qs[1].get("project") == ["beta-docs"]
                and "project" not in qs[2]
                and "project" not in qs[3],
                str(qs),
            )
        finally:
            srv.shutdown()
            srv.server_close()

        # 5b. --all prints a seat-joined line as one readable line; --no-joins sends include_joins=false
        join_line = "[J#40] worker neon1-beta joined model=gemini-model effort=high worktree=buildbox:/srv/work/neon1-beta"
        srv, state, base = run_server([
            (200, {"events": [join_line], "timed_out": False, "cursor": 0, "directive_cursor": 0, "worker_event_cursor": 40}),
            (200, {"events": [], "timed_out": True, "cursor": 0, "directive_cursor": 0, "worker_event_cursor": 40}),
        ])
        try:
            p = run_tool(["--all", "--name", "orc-alpha", "--no-cursor-file", "--url", base, "--timeout-s", "1"], home)
            check(
                "--all prints a joined line whole on one line, and asks for joins by default",
                p.returncode == 0
                and json.dumps(join_line) in p.stdout
                and "include_joins" not in state.requests[0][1],
                f"out={p.stdout!r} qs={state.requests[0][1]}",
            )
            p = run_tool(["--all", "--name", "orc-alpha", "--no-joins", "--no-cursor-file", "--url", base, "--once", "--timeout-s", "1"], home)
            check(
                "--no-joins sends include_joins=false",
                p.returncode == 0 and state.requests[-1][1].get("include_joins") == ["false"],
                str(state.requests[-1][1]),
            )
        finally:
            srv.shutdown()
            srv.server_close()

        # 5c. a Claude Code session is told how full its own context is; any other client, or a broken record, is not
        def claude(name, used, **conf):
            root = os.path.join(home, ".claude")
            os.makedirs(os.path.join(root, "sessions"), exist_ok=True)
            os.makedirs(os.path.join(root, "projects", "-x"), exist_ok=True)
            with open(os.path.join(root, "sessions", "77.json"), "w") as f:
                json.dump({"name": name, "sessionId": "new"}, f)
            with open(os.path.join(root, "settings.json"), "w") as f:
                json.dump(conf, f)
            u = lambda n: {"input_tokens": 1000, "cache_read_input_tokens": n - 3000, "cache_creation_input_tokens": 1500, "output_tokens": 500}
            with open(os.path.join(root, "projects", "-x", "new.jsonl"), "w") as f:
                for d in ({"type": "assistant", "message": {"model": "claude-opus-5-6", "usage": u(used)}},
                          {"type": "assistant", "isSidechain": True, "message": {"model": "claude-opus-5-6", "usage": u(9000)}},
                          {"type": "assistant", "message": {"model": "<synthetic>", "usage": u(4000)}}, {"type": "user"}):
                    f.write(json.dumps(d) + "\n")

        def told(env):
            srv, state, base = run_server([(200, {"events": ["x"], "timed_out": False, "cursor": 1})])
            try:
                p = run_tool(["s-alpha", "--no-cursor-file", "--url", base], home, env)
                d = json.loads(p.stdout)
                return d["events"] == ["x"] and (d.get("your_context") or "")
            finally:
                srv.shutdown()
                srv.server_close()

        tok = {"TASK_GRAPH_TOKEN": SECRET}
        me = dict(tok, CLAUDE_PID="77")
        claude("s-alpha", 294000)
        got = told(me)
        check("its context, against the default size, as bare numbers", got == "294K of 400K", repr(got))
        claude("s-alpha", 200000, modelSettings={"claude-opus-5-6": {"autoCompactWindow": 550000}})
        got = told(me)
        check("the machine's setting counts", got == "200K of 550K", repr(got))
        os.makedirs(os.path.join(home, ".cache", "task-graph-mcp"), exist_ok=True)
        with open(os.path.join(home, ".cache", "task-graph-mcp", "context-s-alpha"), "w") as f:
            f.write("700000\n")
        got = told(me)
        check("what the seat was started with goes before it", got == "200K of 700K", repr(got))
        check("no Claude Code session: no line", told(tok) == "")
        with open(os.path.join(home, ".claude", "sessions", "77.json"), "w") as f:
            f.write("{")
        check("a broken record costs no event", told(me) == "")

        # 5d. a coordinator's line of a worker's report says how full that worker's context is
        lines = ["[#1] alpha-A testing by w1-alpha, commit abc", "[#2] alpha-B report attached by w1-alpha",
                 "[#3] alpha-C completed by orc-alpha", "[#4] alpha-D report attached by w2-alpha",
                 "[#5] alpha-E consult by w1-alpha", "[N#6] notice to=x from=w1-alpha"]
        seat = lambda n, role, c: {"worker": n, "role": role, "context": c}
        seats = {"seats": [seat("w1-alpha", "worker", {"used": 434231, "limit": 512000}), seat("w2-alpha", "worker", None),
                           seat("orc-alpha", "coordinator", {"used": 5, "limit": 100})]}
        want = [lines[0] + "; context 434K of 512K", lines[1] + "; context 434K of 512K"] + lines[2:]
        for name, argv, answer, expect in (
                ("a report's line has its worker's context", ["--all", "--name", "orc-alpha"], (200, seats), want),
                ("without the seats' list the events come as they are", ["--all", "--name", "orc-alpha"], (500, {}), lines),
                ("a worker's own wait asks for no list", ["w1-alpha"], None, lines)):
            srv, state, base = run_server([(200, {"events": lines, "timed_out": False, "cursor": 6})] + ([answer] if answer else []))
            try:
                p = run_tool([*argv, "--no-cursor-file", "--url", base], home, tok)
                paths = [x[0] for x in state.requests]
                check(name, json.loads(p.stdout)["events"] == expect and paths == ["/api/wait"] + (["/api/seats"] if answer else []),
                      p.stdout + p.stderr + str(paths))
            finally:
                srv.shutdown()
                srv.server_close()

        # 6. HTTP 401 exits 2 without leaking token
        srv, state, base = run_server([])
        try:
            p = run_tool(["worker1-alpha", "--url", base, "--token", "wrong-token"], home)
            check(
                "HTTP 401 exits 2 and hides token",
                p.returncode == 2 and "401" in p.stderr and "wrong-token" not in p.stderr,
                f"rc={p.returncode} err={p.stderr!r}",
            )
        finally:
            srv.shutdown()
            srv.server_close()

    return failures


def test_tg_wait():
    """pytest entry: every check above must pass."""
    assert run_checks() == 0


if __name__ == "__main__":
    sys.exit(run_checks())

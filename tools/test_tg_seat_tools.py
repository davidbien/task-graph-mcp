#!/usr/bin/env python3
"""Tests tools/tg-start-seat ( --dry-run: its settings ) and tools/tg-session-start ( against a local fake server ).
Standard library only.

Run: python3 tools/test_tg_seat_tools.py   ( Windows: py tools\\test_tg_seat_tools.py ), or python3 -m pytest tools/ -q
"""
import http.server
import concurrent.futures
import importlib.machinery
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
START_SEAT = os.path.join(HERE, "tg-start-seat")
SESSION_START = os.path.join(HERE, "tg-session-start")
SECRET = "seat-tools-test-token"


def base_env(home, extra=None):
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": home,
        "USERPROFILE": home,
        "LOCALAPPDATA": os.path.join(home, "AppData"),
        "XDG_CACHE_HOME": os.path.join(home, ".cache"),
    }
    if extra:
        env.update(extra)
    return env


def run(tool, args, home, extra=None, stdin=""):
    return subprocess.run([sys.executable, tool, *args], input=stdin, capture_output=True, text=True,
                          env=base_env(home, extra), timeout=60)


def dry_run_lines(p):
    out = {}
    for line in p.stdout.splitlines():
        if line.startswith("bind_worktree "):
            out["bind"] = json.loads(line[len("bind_worktree "):])
        elif line.startswith("type: "):
            out["sentence"] = line.split("; then: ", 1)[1]
    return out


class FakeServer:
    """GET /api/self-handoff answers from a dict seat -> body."""

    def __init__(self, seats):
        self.seats = seats
        self.requests = []
        state = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_GET(self):
                parsed = urllib.parse.urlparse(self.path)
                qs = urllib.parse.parse_qs(parsed.query)
                state.requests.append((parsed.path, qs))
                seat = (qs.get("worker_id") or [""])[0]
                body = state.seats.get(seat, {"known_seat": False})
                raw = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.url = "http://127.0.0.1:%d" % self.srv.server_address[1]

    def close(self):
        self.srv.shutdown()
        self.srv.server_close()


class FakeTime:
    """time for a function that waits: sleeping only moves its clock."""
    now = 0.0

    def time(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def load_start_seat():
    loader = importlib.machinery.SourceFileLoader("tg_start_seat", START_SEAT)
    module = importlib.util.module_from_spec(importlib.util.spec_from_loader("tg_start_seat", loader))
    loader.exec_module(module)
    return module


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
        tree = os.path.join(home, "worker1-alpha")
        os.makedirs(tree)
        no_cfg = {"TG_MACHINE": "", "TG_START_SENTENCE": "", "TG_HOST_MACHINES": ""}

        # tg-start-seat: defaults
        p = run(START_SEAT, ["worker1-alpha", tree, "claude", "opus", "--dry-run"], home, no_cfg)
        d = dry_run_lines(p)
        import socket
        short = socket.gethostname().lower().split(".", 1)[0]
        check("start-seat default sentence is generic",
              p.returncode == 0 and d.get("sentence") == "You are worker1-alpha; connect to task-graph and start.",
              p.stdout + p.stderr)
        check("start-seat default machine is the short host name, project the seat's last word",
              d.get("bind", {}).get("machine") == short and d["bind"].get("project") == "alpha"
              and d["bind"].get("worktree") == "%s:%s" % (short, tree) and d["bind"].get("pool") == "claude",
              str(d))

        p = run(START_SEAT, ["worker1-alpha", tree, "claude", "opus", "--account", "company", "--dry-run"], home, no_cfg)
        check("start-seat --account company: its own folder and its own pool",
              dry_run_lines(p).get("bind", {}).get("pool") == "claude_company"
              and "CLAUDE_CONFIG_DIR=" + os.path.join(home, ".claude-company") in p.stdout, p.stdout + p.stderr)

        # tg-claude-account: the second folder is as the first, and the sign-in in it is left alone
        os.makedirs(os.path.join(home, ".claude"))
        os.makedirs(os.path.join(home, ".claude-company"))
        for path, text in ((".claude/CLAUDE.md", "read this"), (".claude/settings.json", '{"theme": "dark"}'),
                           (".claude.json", '{"mcpServers": {"task-graph": {"url": "u"}}, "oauthAccount": "first"}'),
                           (".claude-company/.claude.json", '{"oauthAccount": "second"}')):
            with open(os.path.join(home, path), "w") as f:
                f.write(text)
        p = run(os.path.join(HERE, "tg-claude-account"), ["company"], home)
        with open(os.path.join(home, ".claude-company", ".claude.json")) as f:
            got = json.load(f)
        check("tg-claude-account sets the folder up and keeps its sign-in",
              p.returncode == 0 and got == {"oauthAccount": "second", "mcpServers": {"task-graph": {"url": "u"}},
                                         "hasCompletedOnboarding": True, "theme": "dark"}
              and os.path.isfile(os.path.join(home, ".claude-company", "CLAUDE.md")), str(got) + p.stderr)
        shutil.rmtree(os.path.join(home, ".claude"))
        shutil.rmtree(os.path.join(home, ".claude-company"))
        os.unlink(os.path.join(home, ".claude.json"))

        # tg-start-seat: agy's /mcp panel, on a made-up screen: opened, read and always closed again
        for shown, want in (("MCP Servers\n>  \u2713 task-graph  Tools: ask, files, +61 more", True),
                            ("MCP Servers\n>  task-graph  initializing...", False)):
            m = load_start_seat()
            m.time = FakeTime()
            screen = {"text": ">", "typed": []}

            def tmux(*args, **_):
                if args[0] == "capture-pane":
                    return screen["text"]
                screen["typed"].append(args[-1])
                if args[-1] == "Enter":
                    screen["text"] = shown
                else:
                    screen["text"] = ">" if args[-1] == "Escape" else "> " + args[-1]
                return ""

            m.tmux = tmux
            got = m.load_mcp_tools("worker1-alpha")
            check("start-seat %s agy's task-graph tools in its /mcp panel, and closes it"
                  % ("sees" if want else "gives up on"),
                  got is want and screen["text"] == ">" and screen["typed"].count("/mcp") == (1 if want else 2),
                  str((got, screen)))

        # tg-start-seat: environment
        p = run(START_SEAT, ["worker1-alpha", tree, "claude", "opus", "--dry-run"], home,
                {"TG_MACHINE": "buildbox", "TG_START_SENTENCE": "You are {seat}; read {home}{sep}notes.md and start."})
        d = dry_run_lines(p)
        check("start-seat takes TG_MACHINE and TG_START_SENTENCE ( {home} {sep} filled in )",
              p.returncode == 0 and d.get("bind", {}).get("machine") == "buildbox"
              and d.get("sentence") == "You are worker1-alpha; read %s%snotes.md and start." % (home, os.sep),
              p.stdout + p.stderr)

        # tg-start-seat: the env file, and a flag over it
        cfg = os.path.join(home, ".config")
        os.makedirs(cfg, exist_ok=True)
        with open(os.path.join(cfg, "task-graph-mcp.env"), "w", encoding="utf-8") as f:
            f.write("TG_MACHINE=filebox\nTG_START_SENTENCE='From file: {seat}'\n")
        p = run(START_SEAT, ["worker1-alpha", tree, "claude", "opus", "--dry-run"], home, no_cfg)
        d = dry_run_lines(p)
        check("start-seat reads ~/.config/task-graph-mcp.env",
              d.get("bind", {}).get("machine") == "filebox" and d.get("sentence") == "From file: worker1-alpha",
              p.stdout + p.stderr)
        p = run(START_SEAT, ["worker1-alpha", tree, "claude", "opus", "--dry-run", "--machine", "flagbox",
                             "--start-sentence", "Flag: {seat}"], home, no_cfg)
        d = dry_run_lines(p)
        check("start-seat flags win over the env file",
              d.get("bind", {}).get("machine") == "flagbox" and d.get("sentence") == "Flag: worker1-alpha",
              p.stdout + p.stderr)
        os.unlink(os.path.join(cfg, "task-graph-mcp.env"))

        # tg-start-seat: a Windows --host ( dry run: no ssh ), its machine name from TG_HOST_MACHINES
        p = run(START_SEAT, ["neon1-beta", "C:/work/neon1-beta", "agy", "gemini-model", "--host", "winbox",
                             "--dry-run"], home,
                {"TG_HOST_MACHINES": "winbox=win-01,other=win-02",
                 "TG_START_SENTENCE": "You are {seat}; read {home}{sep}x.md"})
        d = dry_run_lines(p)
        check("start-seat --host maps the ssh name by TG_HOST_MACHINES and uses Windows paths",
              p.returncode == 0 and d.get("bind", {}).get("machine") == "win-01"
              and d["bind"].get("path") == "C:\\work\\neon1-beta" and d["bind"].get("project") == "beta"
              and d["bind"].get("pool") == "antigravity_gemini"
              and d.get("sentence") == "You are neon1-beta; read %USERPROFILE%\\x.md",
              p.stdout + p.stderr)
        p = run(START_SEAT, ["neon1-beta", "C:/w", "agy", "gm", "--host", "winbox", "--dry-run"], home, no_cfg)
        check("start-seat --host with no mapping names the machine by its ssh name",
              dry_run_lines(p).get("bind", {}).get("machine") == "winbox", p.stdout + p.stderr)

        # tg-start-seat: Claude on a Windows --host is started with the seat's name, as here ( a fake ssh lists the
        # extension ): without it the session titled itself "Fable1-pc-invalid CLAUDE.md setup" ( 2026-12-24 )
        ssh_bin = os.path.join(home, "sshbin")
        os.makedirs(ssh_bin, exist_ok=True)
        with open(os.path.join(ssh_bin, "ssh"), "w") as f:
            f.write("#!/bin/sh\necho anthropic.claude-code-9.9.9-win32-x64\n")
        os.chmod(os.path.join(ssh_bin, "ssh"), 0o755)
        p = run(START_SEAT, ["opus1-pc-beta", "C:/w", "claude", "opus", "--host", "winbox", "--dry-run"], home,
                dict(no_cfg, PATH=ssh_bin + os.pathsep + os.environ.get("PATH", "")))
        check("start-seat --host names a Claude session for its seat",
              p.returncode == 0 and "claude.exe --name opus1-pc-beta --model opus" in p.stdout, p.stdout + p.stderr)

        # tg-start-seat: a client which is nowhere is said before anything starts, one off the PATH is found where it
        # installs itself, and one which ends at once is not waited for ( the MacBook Air, 2026-12-24 )
        if shutil.which("tmux"):
            only = os.path.join(home, "onlybin")
            os.makedirs(only, exist_ok=True)
            for name in ("tmux", "sh", "zsh", "bash"):
                if shutil.which(name):
                    os.symlink(shutil.which(name), os.path.join(only, name))
            own = tempfile.mkdtemp()         # a tmux server of its own
            bare = dict(no_cfg, PATH=only, TMUX_TMPDIR=own)
            seat_args = ["opus1-box-alpha", tree, "claude", "opus", "--no-bind", "--no-start"]
            real = [d for d in ("/opt/homebrew/bin", "/usr/local/bin") if os.path.exists(os.path.join(d, "claude"))]
            if not real:
                p = run(START_SEAT, seat_args, home, bare)
                check("start-seat: no claude anywhere: said, exit 2, nothing started",
                      p.returncode == 2 and "claude is not on the PATH" in p.stderr, p.stdout + p.stderr)
            local = os.path.join(home, ".local", "bin")
            os.makedirs(local, exist_ok=True)
            with open(os.path.join(local, "claude"), "w") as f:
                f.write("#!/bin/sh\nexit 3\n")
            os.chmod(os.path.join(local, "claude"), 0o755)
            t0 = time.time()
            p = run(START_SEAT, seat_args, home, bare)
            check("start-seat: a client found off the PATH which ends at once is said at once",
                  p.returncode == 1 and "session closed at once" in p.stderr and os.path.join(local, "claude") in p.stderr
                  and time.time() - t0 < 20, p.stdout + p.stderr)
            os.unlink(os.path.join(local, "claude"))
            subprocess.run(["tmux", "kill-server"], env=dict(os.environ, TMUX_TMPDIR=own), capture_output=True)

        # tg-start-seat: an agy model must be a whole id of `agy models` ( a fake agy on PATH lists two and a
        # level-less one ); its level is the id's last word, and an --effort that disagrees is refused
        fake_bin = os.path.join(home, "fakebin")
        os.makedirs(fake_bin, exist_ok=True)
        fake_agy = os.path.join(fake_bin, "agy")
        with open(fake_agy, "w") as f:
            f.write("#!/bin/sh\necho 'Fetching available models...'\n"
                    "printf 'gm-4-carbon-high\\tGm Carbon (High)\\n'\n"
                    "printf 'gm-4-neon-medium\\tGm Neon (Medium)\\n'\n"
                    "printf 'gm-orchestrator\\tOrchestrator\\n'\n")
        os.chmod(fake_agy, 0o755)
        with_agy = dict(no_cfg, PATH=fake_bin + os.pathsep + os.environ.get("PATH", ""))
        p = run(START_SEAT, ["carbon1-alpha", tree, "agy", "gm-4-carbon-high", "--dry-run"], home, with_agy)
        b = dry_run_lines(p).get("bind", {})
        check("start-seat agy: a listed id is taken, its effort read from the id",
              p.returncode == 0 and b.get("model_kind") == "gm-4-carbon-high" and b.get("effort") == "high",
              p.stdout + p.stderr)
        p = run(START_SEAT, ["carbon1-alpha", tree, "agy", "carbon", "--effort", "high", "--dry-run"], home, with_agy)
        check("start-seat agy: a short name is refused, the whole id offered",
              p.returncode != 0 and "agy has no model 'carbon'" in p.stderr
              and "did you mean gm-4-carbon-high?" in p.stderr and "bind_worktree" not in p.stdout,
              p.stdout + p.stderr)
        p = run(START_SEAT, ["carbon1-alpha", tree, "agy", "gm-4-carbon-high", "--effort", "medium", "--dry-run"],
                home, with_agy)
        check("start-seat agy: an --effort that disagrees with the id is refused",
              p.returncode != 0 and "--effort medium disagrees" in p.stderr, p.stdout + p.stderr)
        p = run(START_SEAT, ["carbon1-alpha", tree, "agy", "gm-4-carbon-high", "--effort", "high", "--dry-run"],
                home, with_agy)
        check("start-seat agy: an --effort that agrees is accepted", p.returncode == 0, p.stdout + p.stderr)
        p = run(START_SEAT, ["orc1-alpha", tree, "agy", "gm-orchestrator", "--dry-run"], home, with_agy)
        check("start-seat agy: an id with no level keeps the default effort",
              p.returncode == 0 and dry_run_lines(p).get("bind", {}).get("effort") == "medium", p.stdout + p.stderr)
        p = run(START_SEAT, ["w1-alpha", tree, "claude", "opus", "--dry-run"], home, with_agy)
        check("start-seat claude: effort defaults to medium",
              dry_run_lines(p).get("bind", {}).get("effort") == "medium", p.stdout + p.stderr)

        # tg-start-seat: tg-site.env beside the script gives what the machine's own settings do not
        site_dir = os.path.join(home, "site")
        os.makedirs(site_dir, exist_ok=True)
        for name in ("tg-start-seat", "tg-wait"):
            shutil.copy(os.path.join(os.path.dirname(START_SEAT), name), os.path.join(site_dir, name))
        with open(os.path.join(site_dir, "tg-site.env"), "w") as f:
            f.write("TG_START_SENTENCE=Site says hello {seat}\nTG_MACHINE=sitebox\n")
        site_tool = os.path.join(site_dir, "tg-start-seat")
        p = run(site_tool, ["w1-alpha", tree, "claude", "opus", "--dry-run"], home, no_cfg)
        d = dry_run_lines(p)
        check("start-seat reads tg-site.env beside it",
              d.get("sentence") == "Site says hello w1-alpha" and d.get("bind", {}).get("machine") == "sitebox",
              p.stdout + p.stderr)
        p = run(site_tool, ["w1-alpha", tree, "claude", "opus", "--dry-run"], home, dict(no_cfg, TG_MACHINE="envbox"))
        check("start-seat: the environment wins over tg-site.env",
              dry_run_lines(p).get("bind", {}).get("machine") == "envbox", p.stdout + p.stderr)

        # tg-start-seat: errors
        p = run(START_SEAT, ["w1-alpha", tree, "claude", "opus", "--dry-run", "--start-sentence", "Hi {nope}"],
                home, no_cfg)
        check("start-seat refuses an unknown placeholder with exit 2",
              p.returncode == 2 and "placeholders" in p.stderr, p.stdout + p.stderr)
        p = run(START_SEAT, ["w1-alpha", os.path.join(home, "missing"), "claude", "opus", "--dry-run"], home, no_cfg)
        check("start-seat refuses a missing tree with exit 2", p.returncode == 2, p.stdout + p.stderr)

        # tg-session-start: no seat name -> silent, exit 0
        p = run(SESSION_START, [], home, stdin=json.dumps({"source": "startup"}))
        check("session-start with no seat prints nothing", p.returncode == 0 and p.stdout == "", p.stdout + p.stderr)

        srv = FakeServer({
            "worker1-alpha": {"known_seat": True, "pending": {"note": "carry on with T-7", "written_at": "now"}},
            "orc-alpha": {"known_seat": True},
        })
        try:
            extra = {"TASK_GRAPH_URL": srv.url, "TASK_GRAPH_TOKEN": SECRET}

            p = run(SESSION_START, [], home, extra, json.dumps({"source": "clear", "session_title": "stranger"}))
            check("session-start: not a task-graph seat prints nothing", p.returncode == 0 and p.stdout == "",
                  p.stdout + p.stderr)

            p = run(SESSION_START, [], home, extra, json.dumps({"source": "clear", "session_title": "worker1-alpha"}))
            out = json.loads(p.stdout or "{}").get("hookSpecificOutput", {})
            check("session-start: a pending note after clear gives context and a first message",
                  "carry on with T-7" in out.get("additionalContext", "")
                  and "worker1-alpha" in out.get("initialUserMessage", ""),
                  p.stdout + p.stderr)

            transcript = os.path.join(home, "t.jsonl")
            with open(transcript, "w", encoding="utf-8") as f:
                f.write('{"type":"x","customTitle":"orc-alpha"}\n')
            p = run(SESSION_START, [], home, extra, json.dumps({"source": "startup", "transcript_path": transcript}))
            out = json.loads(p.stdout or "{}").get("hookSpecificOutput", {})
            check("session-start: seat from the transcript's customTitle; no note gives context only",
                  "orc-alpha" in out.get("additionalContext", "") and "initialUserMessage" not in out,
                  p.stdout + p.stderr)

            p = run(SESSION_START, [], home, extra, json.dumps({"source": "compact", "session_title": "orc-alpha"}))
            check("session-start: compaction with no note prints nothing", p.returncode == 0 and p.stdout == "",
                  p.stdout + p.stderr)

            p = run(SESSION_START, [], home, extra, json.dumps({"source": "resume", "session_title": "orc-alpha"}))
            out = json.loads(p.stdout or "{}").get("hookSpecificOutput", {})
            check("session-start: resume says the old wait is gone",
                  "REOPENED" in out.get("additionalContext", ""), p.stdout + p.stderr)
            check("session-start never prints the token", SECRET not in p.stdout + p.stderr)

            # --rewake after a compaction, typed or automatic: only while no turn has gone on since. The entries are as
            # Claude Code 2.1.357 writes them; the runs wait some seconds each, so they go at once.
            def boundary(trigger):
                return {"type": "system", "subtype": "compact_boundary", "compactMetadata": {"trigger": trigger}}

            def said(text, **more):
                return dict({"type": "user", "message": {"content": text}}, **more)

            summary = [said("This session is being continued", isCompactSummary=True)]
            typed = summary + [said("<local-command-caveat>", isMeta=True), said("<command-name>/compact</command-name>"),
                               said("<local-command-stdout>Compacted </local-command-stdout>")]
            answer = {"type": "assistant", "message": {"content": []}}
            cases = [
                ("a typed /compact wakes the idle session", "orc-alpha", [answer, boundary("manual")] + typed, 2),
                ("an automatic compaction wakes an idle session", "orc-alpha", [answer, boundary("auto")] + summary, 2),
                ("one which went on by itself is left alone", "orc-alpha", [boundary("auto")] + summary + [answer], 0),
                ("one the user typed to is left alone", "orc-alpha", [boundary("manual")] + typed + [said("go on")], 0),
                ("a session which is no seat is left alone", "stranger", [boundary("manual")] + typed, 0),
            ]

            def rewake_case(n):
                path = os.path.join(home, "compact%d.jsonl" % n)
                with open(path, "w", encoding="utf-8") as f:
                    f.writelines(json.dumps(e) + "\n" for e in cases[n][2])
                return run(SESSION_START, ["--rewake"], home, extra, json.dumps(
                    {"source": "compact", "session_title": cases[n][1], "transcript_path": path}))

            with concurrent.futures.ThreadPoolExecutor(len(cases)) as pool:
                for (name, seat, _, code), p in zip(cases, pool.map(rewake_case, range(len(cases)))):
                    check("session-start --rewake: " + name,
                          p.returncode == code and p.stdout == "" and (seat in p.stderr) == (code == 2),
                          p.stdout + p.stderr)
        finally:
            srv.close()

    return failures


def test_tg_seat_tools():
    """pytest entry: every check above must pass."""
    assert run_checks() == 0


if __name__ == "__main__":
    sys.exit(run_checks())

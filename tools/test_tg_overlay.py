#!/usr/bin/env python3
"""Tests tools/tg-overlay and tg-session-start's registration against a local fake server. Standard library only.

Run: python3 tools/test_tg_overlay.py   ( Windows: py tools\\test_tg_overlay.py ), or python3 -m pytest tools/ -q
"""
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
OVERLAY = os.path.join(HERE, "tg-overlay")
SESSION_START = os.path.join(HERE, "tg-session-start")
SECRET = "overlay-test-token"


class FakeServer:
    """POST /api/overlays: a coordinator's overlay is registered, others ignored; name 'bad' is refused (400).
    GET /api/self-handoff answers a known coordinator seat with nothing waiting."""

    def __init__(self):
        self.posts = []
        state = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def reply(self, code, body):
                raw = json.dumps(body).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                self.reply(200, {"known_seat": True})

            def do_POST(self):
                n = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(n).decode())
                state.posts.append((self.path, self.headers.get("Authorization"), body))
                if body.get("name") == "bad":
                    self.reply(400, {"error": "invalid overlay YAML"})
                elif not body.get("worker_id", "").startswith("orc-"):
                    self.reply(200, {"ignored": "not a coordinator"})
                else:
                    self.reply(200, {"registered": body["name"], "gates": 2, "changed": True})

        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()
        self.url = "http://127.0.0.1:%d" % self.srv.server_address[1]

    def close(self):
        self.srv.shutdown()


def env_for(home, srv):
    return {"PATH": os.environ.get("PATH", ""), "HOME": home, "USERPROFILE": home,
            "XDG_CACHE_HOME": os.path.join(home, ".cache"),
            "TASK_GRAPH_URL": srv.url, "TASK_GRAPH_TOKEN": SECRET}


def make_tree(base, files):
    tree = os.path.join(base, "proj")
    os.makedirs(os.path.join(tree, "task-graph-mcp"))
    os.makedirs(os.path.join(tree, "sub"))
    subprocess.run(["git", "init", "-q", tree], check=True)
    for name, text in files.items():
        with open(os.path.join(tree, "task-graph-mcp", "overlay-%s.yaml" % name), "w") as f:
            f.write(text)
    return tree


def run_checks():
    failures = 0

    def check(what, ok, detail=""):
        nonlocal failures
        print("%s  %s" % ("ok  " if ok else "FAIL", what))
        if not ok:
            failures += 1
            if detail:
                print("      " + detail.replace("\n", "\n      "))

    srv = FakeServer()
    try:
        with tempfile.TemporaryDirectory() as base:
            home = os.path.join(base, "home")
            os.makedirs(home)
            env = env_for(home, srv)
            tree = make_tree(base, {"alpha": "name: alpha\n"})

            p = subprocess.run([sys.executable, OVERLAY, "orc-alpha", "--dir", os.path.join(tree, "sub")],
                               capture_output=True, text=True, env=env, timeout=30)
            path, auth, body = srv.posts[-1] if srv.posts else (None, None, {})
            check("tg-overlay finds the tree's task-graph-mcp/overlay-*.yaml from a subfolder and registers it",
                  p.returncode == 0 and "alpha registered" in p.stdout and path == "/api/overlays"
                  and body == {"worker_id": "orc-alpha", "name": "alpha", "yaml": "name: alpha\n"},
                  p.stdout + p.stderr)
            check("tg-overlay sends the token as a bearer and never prints it",
                  auth == "Bearer " + SECRET and SECRET not in p.stdout + p.stderr)

            p = subprocess.run([sys.executable, OVERLAY, "linux1-alpha", "--dir", tree],
                               capture_output=True, text=True, env=env, timeout=30)
            check("tg-overlay: a worker's registration is ignored, exit 0",
                  p.returncode == 0 and "alpha ignored" in p.stdout, p.stdout + p.stderr)

            bad = make_tree(os.path.join(base, "b"), {"bad": "name: [\n"})
            p = subprocess.run([sys.executable, OVERLAY, "orc-alpha", "--dir", bad],
                               capture_output=True, text=True, env=env, timeout=30)
            check("tg-overlay: a refused overlay prints the error, exit 1",
                  p.returncode == 1 and "bad refused: invalid overlay YAML" in p.stderr, p.stdout + p.stderr)

            empty = os.path.join(base, "empty")
            os.makedirs(empty)
            subprocess.run(["git", "init", "-q", empty], check=True)
            n = len(srv.posts)
            p = subprocess.run([sys.executable, OVERLAY, "orc-alpha", "--dir", empty],
                               capture_output=True, text=True, env=env, timeout=30)
            check("tg-overlay: no overlay files, nothing sent, exit 0",
                  p.returncode == 0 and len(srv.posts) == n and "no task-graph-mcp/overlay-" in p.stdout,
                  p.stdout + p.stderr)

            n = len(srv.posts)
            p = subprocess.run([sys.executable, SESSION_START], capture_output=True, text=True, env=env, timeout=30,
                               input=json.dumps({"source": "startup", "session_title": "orc-alpha",
                                                 "cwd": os.path.join(tree, "sub")}))
            sent = [b for (_, _, b) in srv.posts[n:]]
            check("tg-session-start registers the session tree's overlays as its seat, printing nothing of it",
                  p.returncode == 0 and sent == [{"worker_id": "orc-alpha", "name": "alpha", "yaml": "name: alpha\n"}]
                  and "registered" not in p.stdout and SECRET not in p.stdout + p.stderr, p.stdout + p.stderr)
    finally:
        srv.close()
    return failures


def test_tg_overlay():
    """pytest entry: every check above must pass."""
    assert run_checks() == 0


if __name__ == "__main__":
    sys.exit(run_checks())

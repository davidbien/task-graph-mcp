#!/usr/bin/env python3
"""Tests tools/tg-clear and the hold of tools/tg-wait: what calls a clear off, what counts as typed, and that a message
which comes in while a clear is under way is kept, then given out. No tmux, no Claude Code. Standard library only.

Run: python3 tools/test_tg_clear.py, or python3 -m pytest tools/ -q
"""
import importlib.machinery
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import http.server
from test_tg_wait import SECRET, FakeState, make_handler

loader = importlib.machinery.SourceFileLoader("tg_clear", os.path.join(HERE, "tg-clear"))
spec = importlib.util.spec_from_loader("tg_clear", loader)
tc = importlib.util.module_from_spec(spec)
loader.exec_module(tc)

ASKED = "2026-12-30T04:43:23.300Z"
LATER = "2026-12-30T04:43:24.000Z"


def said(kind, content, at=LATER, **more):
    return {"type": kind, "timestamp": at, "message": {"content": content}, **more}


def test_what_calls_a_clear_off():
    tool = lambda command: [{"type": "tool_use", "name": "Bash", "input": {"command": command}}]
    quiet = [
        said("assistant", tool("git push"), at="2026-12-30T04:43:22.900Z"),      # written down late
        said("assistant", tool("/home/x/.local/bin/tg-clear")),
        said("user", [{"type": "tool_result", "content": "The clear is set"}]),
        said("assistant", [{"type": "text", "text": "Ready."}]),
        said("user", "<local-command-caveat>", isMeta=True),
        {"type": "system", "subtype": "turn_duration", "timestamp": LATER},
        {"type": "queue-operation", "operation": "dequeue", "timestamp": LATER},
        {"type": "api-request-blob"},
    ]
    assert tc.outdated_by(quiet, ASKED) is None
    for d in (
        said("user", "What is 2+2?"),
        said("user", [{"type": "text", "text": "What is 2+2?"}]),
        said("assistant", tool("sleep 3")),
        {"type": "queue-operation", "operation": "enqueue", "timestamp": LATER},
        {"type": "attachment", "attachment": {"type": "queued_command"}, "timestamp": LATER},
    ):
        assert tc.outdated_by([*quiet, d], ASKED), d


def test_what_stands_in_the_prompt():
    rule = "\u2500" * 30
    screen = lambda line: "\n".join(["\u25cf READY", rule + " seat \u2500", line, rule, "  Opus | ctx 9%"])
    assert tc.typed_in_prompt(screen("\x1b[39m\u276f\u00a0")) == ""
    assert tc.typed_in_prompt(screen("\x1b[39m\u276f\u00a0\x1b[2mpush the tests\x1b[0m")) == ""     # a suggestion
    assert tc.typed_in_prompt(screen("\x1b[39m\u276f\u00a0half a thought")) == "half a thought"
    assert tc.typed_in_prompt("\u276f an old message\n\u25cf Four\n  1. Yes") is None                 # no prompt: a menu


def test_a_seat_cleared_since_is_not_told_of_an_old_call_off():
    typed, now = [], {"sessionId": "new", "status": "idle"}
    saved = {n: getattr(tc, n) for n in ("session", "type_line", "log", "tmux", "tell")}
    try:
        tc.session = lambda pid: now
        tc.type_line = lambda pane, line, good: typed.append(line) or True
        tc.log = tc.tell = lambda *a: None
        tc.tmux = lambda *a: "\u2500" * 9 + "\n\u276f "
        r = {"seat": "none-x", "pid": 1, "pane": "%0", "what": "clear", "transcript": "/x/old.jsonl", "tell": None}
        tc.called_off(r, "a message came in")
        assert not typed
        now["sessionId"] = "old"
        tc.called_off(r, "a message came in")
        assert len(typed) == 1
    finally:
        for n, v in saved.items():
            setattr(tc, n, v)


def test_a_message_is_kept_while_the_seat_is_held():
    with tempfile.TemporaryDirectory() as home:
        state = FakeState([(200, {"events": ["hello"], "cursor": 7})])
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        env = {**os.environ, "HOME": home, "XDG_CACHE_HOME": home, "LOCALAPPDATA": home, "TASK_GRAPH_TOKEN": SECRET,
               "TASK_GRAPH_URL": "http://127.0.0.1:%d" % srv.server_address[1]}
        os.makedirs(os.path.join(home, "task-graph-mcp"))
        hold = os.path.join(home, "task-graph-mcp", "hold-seat1-x")
        cursor = os.path.join(home, "task-graph-mcp", "cursors", "seat1-x.json")
        with open(hold, "w") as f:
            f.write(str(os.getpid()))
        p = subprocess.Popen([sys.executable, os.path.join(HERE, "tg-wait"), "seat1-x"], env=env, stdout=subprocess.PIPE, text=True)
        end = time.time() + 10
        while not state.requests and time.time() < end:
            time.sleep(0.05)
        time.sleep(1)
        assert p.poll() is None, "given out while held"
        assert not os.path.exists(cursor), "the place was moved while held: ended now, the message would be lost"
        os.unlink(hold)
        out, _ = p.communicate(timeout=10)
        assert json.loads(out)["events"] == ["hello"] and p.returncode == 0
        with open(cursor) as f:
            assert json.load(f)["cursor"] == 7
        # A hold whose tg-clear is gone holds nothing.
        gone = subprocess.Popen([sys.executable, "-c", ""])
        gone.wait()
        with open(hold, "w") as f:
            f.write(str(gone.pid))
        state.responses.append((200, {"events": ["again"], "cursor": 8}))
        q = subprocess.run([sys.executable, os.path.join(HERE, "tg-wait"), "seat1-x"], env=env, capture_output=True, text=True, timeout=10)
        assert json.loads(q.stdout)["events"] == ["again"]
        srv.shutdown()


if __name__ == "__main__":
    if os.name == "nt":
        print("skipped: tg-clear is for tmux")
        sys.exit(0)
    for name, test in list(globals().items()):
        if name.startswith("test_"):
            test()
            print("ok   ", name)

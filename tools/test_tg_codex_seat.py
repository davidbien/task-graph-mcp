"""tg-codex-seat: what it reads off Codex's screen, and what it types when ( python3 tools/test_tg_codex_seat.py )."""
import importlib.machinery
import importlib.util
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.dont_write_bytecode = True
ld = importlib.machinery.SourceFileLoader("tg_codex_seat", os.path.join(HERE, "tg-codex-seat"))
cs = importlib.util.module_from_spec(importlib.util.spec_from_loader("tg_codex_seat", ld))
ld.exec_module(cs)

RULE = "─" * 200


def screen(*above, draft="Ask Codex to do anything", name=" · sol1-linux-alpha"):
    """Codex 0.180.0's own screen, its last lines."""
    return "\n".join([*above, "", RULE, "› " + draft, RULE, "  GPT-6.2 Sol low · /srv/dv/alpha" + name,
                      "  ← for agents · ? for shortcuts            ⚠ 1 warning · f2 to view"])


FRESH = screen("  >_ OpenAI Codex (v0.180.0)", "     /srv/dv/alpha", "  Local  ^x b cycle", name="")
IDLE = screen("› do it", "• done", "  Worked for 10s • 1:58 PM")
BUSY = screen("› do it", "    ▸ Running sleep 9", "• Working (8s • esc to interrupt) · 1 background terminal running")
COMPACTED = screen("• done", "  Worked for 10s • 1:58 PM", "• Context compacted · 2s", "  Worked for 2s • 1:58 PM")
TRUST = "  Folder access\n  Trust this folder?\n› 1. Trust and continue\n  2. Back\n  enter continue · esc back"


def seat():
    return cs.Seat("sol1-linux-alpha", "%1", "You are sol1-linux-alpha.")


class Screen(unittest.TestCase):
    def test_reads_each_screen(self):
        keys = lambda t: {k for k, v in cs.read_screen(t).items() if v and k != "footer"}
        self.assertEqual(keys(FRESH), {"prompt", "fresh"})
        self.assertEqual(keys(FRESH.replace("^x", "⌃x")), {"prompt", "fresh"})       # macOS
        self.assertEqual(keys(FRESH.replace("^x", "ctrl+x")), {"prompt", "fresh"})
        self.assertEqual(keys(IDLE), {"prompt"})
        self.assertEqual(keys(BUSY), {"prompt", "busy"})
        self.assertEqual(keys(IDLE.replace("? for shortcuts", "esc to interrupt")), {"prompt", "busy"})   # Windows
        self.assertEqual(keys(COMPACTED), {"prompt", "compacted"})
        self.assertEqual(keys(TRUST), set())
        self.assertEqual(keys(""), set())
        self.assertEqual(cs.read_screen(screen("x", draft="half a line"))["draft"], "half a line")


class Typing(unittest.TestCase):
    def at(self, s, text, now):
        line = s.next_line(cs.read_screen(text), now)
        if line:
            s.typed[line[0]] = now
        return line

    def test_new_chat_is_named_then_started_after_the_grace(self):
        s = seat()
        self.assertIsNone(self.at(s, FRESH, 0))
        self.assertIsNone(self.at(s, FRESH, 5))
        self.assertEqual(self.at(s, FRESH, 9), ("name", "/rename sol1-linux-alpha"))
        kind, text = self.at(s, FRESH.replace("/srv/dv/alpha\n", "/srv/dv/alpha · sol1-linux-alpha\n"), 11)
        self.assertEqual(kind, "start")
        self.assertTrue(text.startswith("You are sol1-linux-alpha. ") and "do not run tg-wait" in text)
        self.assertLess(len(text), cs.MAX_LINE)

    def test_the_effort_is_set_before_the_start_unless_it_stands(self):
        s = cs.Seat("sol1-linux-alpha", "%1", "Go.", "gpt-a", "high")
        kinds = lambda name: [self.at(s, screen("  Local  ^x b cycle", name=name), t) for t in (0, 9, 11)]
        self.assertEqual(kinds(" · sol1-linux-alpha")[1:][0], ("model", "/model gpt-a --reasoning=high"))
        s = cs.Seat("sol1-linux-alpha", "%1", "Go.", "gpt-a", "low")       # the screen says "GPT-6.2 Sol low ·"
        kind, text = kinds(" · sol1-linux-alpha")[1]
        self.assertEqual(kind, "start")
        self.assertIn('model="gpt-a", effort="low"', text)              # left to itself a seat says "gpt-6"
        self.assertLess(len(text), cs.MAX_LINE)

    def test_a_reopened_chat_gets_its_effort_back_once(self):
        s = cs.Seat("sol1-linux-alpha", "%1", "Go.", "gpt-a", "high")
        s.reopened = s.started = True
        self.assertEqual(self.at(s, IDLE.replace("sol1-linux-alpha", "old"), -9), ("name", "/rename sol1-linux-alpha"))
        self.assertIsNone(self.at(s, BUSY, 0))
        self.assertEqual(self.at(s, IDLE, 2), ("model", "/model gpt-a --reasoning=high"))
        self.assertIsNone(self.at(s, IDLE, 100))        # someone who changes it later is let be

    def test_a_name_that_never_shows_does_not_hold_up_the_start(self):
        s = seat()
        self.assertEqual([(self.at(s, FRESH, t) or [None])[0] for t in (0, 9, 11, 13)], [None, "name", "start", None])

    def test_events_wait_for_a_started_chat_and_an_empty_prompt(self):
        s = seat()
        s.pending, s.started = ["one\n  two"], True
        self.assertIsNone(self.at(s, FRESH, 0))
        self.assertIsNone(self.at(s, TRUST, 1))
        self.assertIsNone(self.at(s, screen("x", draft="David is typing"), 2))
        self.assertEqual(self.at(s, BUSY, 3), ("event", "task-graph: one two"))
        self.assertIsNone(self.at(s, BUSY, 5))

    def test_a_task_that_waits_already_does_not_go_before_the_start_sentence(self):
        home = screen("   the logo", name="")
        s = cs.Seat("sol1-linux-alpha", "%1", "Go.", "gpt-a", "high")
        s.pending = ["a task"]
        self.assertEqual([self.at(s, t, n) for n, t in enumerate((home, BUSY, TRUST, home))], [None] * 4)
        self.assertEqual(self.at(s, FRESH, 5), None)
        self.assertEqual(self.at(s, FRESH, 14)[0], "name")
        s = cs.Seat("sol1-linux-alpha", "%1", "Go.", "gpt-a", "high")       # the home screen stays
        s.pending = ["a task"]
        self.assertIsNone(self.at(s, home, 0))
        self.assertEqual(self.at(s, home, 21)[0], "start")
        self.assertEqual(self.at(s, BUSY, 24), ("event", "task-graph: a task"))
        self.assertEqual(self.at(s, IDLE, 60), ("model", "/model gpt-a --reasoning=high"))

    def test_its_own_doings_cost_no_turn(self):
        mine = lambda e: cs.worth_a_turn(e, "sol1-linux-alpha")
        self.assertFalse(mine("[#1] alpha-1 question: Shall I finish? by sol1-linux-alpha"))
        self.assertFalse(mine("[#2] alpha-1 completed by sol1-linux-alpha, commit 86ad - done"))
        self.assertTrue(mine("[#3] alpha-1 assigned by sol1-linux-alpha"))
        self.assertTrue(mine("[#4] alpha-1 completed by sol1-linux-alpha-2"))
        self.assertTrue(mine("[N#5] notice to=sol1-linux-alpha from=orc-alpha - as asked by sol1-linux-alpha"))

    def test_a_long_event_goes_in_a_file(self):
        with tempfile.TemporaryDirectory() as d:
            cs.CACHE, old = d, cs.CACHE
            try:
                line = cs.event_line(["x" * 2000], "s", now=1)
            finally:
                cs.CACHE = old
            path = line.rsplit(" ", 1)[1]
            self.assertLess(len(line), cs.MAX_LINE)
            with open(path) as f:
                self.assertEqual(f.read(), "x" * 2000 + "\n")

    def test_compacted_seat_is_woken_once_unless_it_carries_on(self):
        s = seat()
        s.started = True
        self.assertIsNone(self.at(s, COMPACTED, 0))
        self.assertIsNone(self.at(s, BUSY, 4))              # an automatic one, carrying on by itself
        self.assertIsNone(self.at(s, COMPACTED, 6))
        self.assertEqual(self.at(s, COMPACTED, 15)[0], "compacted")
        self.assertIsNone(self.at(s, COMPACTED, 17))
        self.assertIsNone(self.at(s, IDLE, 100))


class Config(unittest.TestCase):
    def test_the_server_is_added_once(self):
        old = "[tui]\nx = true\n"
        new = cs.with_server(old, "http://h:1/mcp", "python3 /t/tg-codex-seat headers")
        self.assertEqual(new, old + "\n[mcp_servers.task-graph]\nurl = 'http://h:1/mcp'\n"
                                    "http_headers_helper = 'python3 /t/tg-codex-seat headers'\n")
        self.assertEqual(cs.with_server(new, "http://other", "x"), new)


class Context(unittest.TestCase):
    def test_the_folders_own_setting_comes_and_goes(self):
        with tempfile.TemporaryDirectory() as d:
            subprocess.run(["git", "init", "-q", d], check=True)
            path = d + "/.codex/config.toml"
            status = lambda: subprocess.run(["git", "-C", d, "status", "--short"], capture_output=True, text=True).stdout
            for n in (500000, 600000):
                cs.set_context(d, n)
                with open(path) as f:
                    self.assertIn("\nmodel_context_window = %d\n" % n, f.read())
            self.assertEqual(status(), "")
            with open(d + "/.git/info/exclude") as f:
                self.assertEqual(f.read().count("/.codex/config.toml"), 1)
            cs.set_context(d, None)
            self.assertFalse(os.path.exists(path))
            with open(path, "w") as f:
                f.write("x = 1\n")
            cs.set_context(d, None)                      # somebody's own: left alone
            self.assertRaises(SystemExit, cs.set_context, d, 500000)
            with open(path) as f:
                self.assertEqual(f.read(), "x = 1\n")


class StartSeat(unittest.TestCase):
    def test_dry_run_and_refusals(self):
        with tempfile.TemporaryDirectory() as home:
            os.makedirs(home + "/.codex")
            with open(home + "/.codex/models_cache.json", "w") as f:
                json.dump({"models": [{"slug": "gpt-a", "visibility": "list", "max_context_window": 872000,
                                       "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}]}]}, f)
            env = dict(os.environ, HOME=home, USERPROFILE=home, TG_MACHINE="box", TG_START_SENTENCE="")
            run = lambda *a: subprocess.run([sys.executable, HERE + "/tg-start-seat", "sol1-linux-alpha", home, "codex",
                                             *a, "--dry-run"], capture_output=True, text=True, env=env)
            p = run("gpt-a")
            self.assertEqual(p.returncode, 0, p.stderr)
            self.assertIn('"pool": "codex", "model_kind": "gpt-a", "effort": "medium"', p.stdout)
            self.assertIn("tg-codex-seat launch -m gpt-a", p.stdout)
            self.assertNotIn(" -c ", p.stdout.split("tg-codex-seat")[1])      # it would end Remote Control
            self.assertIn("launch fork 01-ab -m gpt-a", run("gpt-a", "--chat", "01-ab").stdout)
            self.assertIn("launch --context 500000 -m gpt-a", run("gpt-a", "--context", "500K").stdout)
            claude = subprocess.run([sys.executable, HERE + "/tg-start-seat", "opus1-linux-alpha", home, "claude", "opus",
                                     "--context", "700K", "--dry-run"], capture_output=True, text=True, env=env)
            self.assertIn(" --autocompact 700000 ", claude.stdout, claude.stderr)
            self.assertIn("872000 tokens at the most", run("gpt-a", "--context", "1M").stderr)
            self.assertIn("give it as 500K", run("gpt-a", "--context", "big").stderr)
            self.assertIn("codex has no model 'nope'", run("nope").stderr)
            self.assertIn("no effort 'max'", run("gpt-a", "--effort", "max").stderr)
            self.assertIn("py -3 %USERPROFILE%\\.local\\bin\\tg-codex-seat launch -m gpt-a", run("gpt-a", "--host", "winbox").stdout)
            self.assertEqual(run("gpt-a", "--resume").returncode, 2)


class ChatLink(unittest.TestCase):
    def test_the_newest_chat_of_the_seats_name(self):
        with tempfile.TemporaryDirectory() as home:
            none = os.path.join(home, "no-app")
            self.assertIsNone(cs.chat_link("a1-x", home, none))
            open(os.path.join(home, "state_4.sqlite"), "w").close()       # an older Codex's
            db = sqlite3.connect(os.path.join(home, "state_10.sqlite"))
            db.execute("create table threads ( id, name, archived, created_at )")
            db.execute("create table remote_control_enrollments ( environment_id, updated_at )")
            db.executemany("insert into threads values ( ?, ?, ?, ? )", [
                ("old", "a1-x", 0, 1), ("new", "a1-x", 0, 3), ("put-away", "a1-x", 1, 4), ("other", "b1-x", 0, 5)])
            db.commit()
            self.assertIsNone(cs.chat_link("a1-x", home, none))           # no Remote Control
            db.execute("insert into remote_control_enrollments values ( 'env_1', 1 )")
            db.commit()
            db.close()
            self.assertEqual(cs.chat_link("a1-x", home, none), "codex://threads/new?hostId=remote-control%3Aenv_1")
            self.assertEqual(cs.chat_link("a1-x", home, home), "codex://threads/new")      # the app's own machine
            self.assertIsNone(cs.chat_link("c1-x", home, none))

    def test_a_refused_link_does_not_end_the_helper(self):
        old, cs.load = cs.load, lambda tool: (_ for _ in ()).throw(RuntimeError("refused"))
        old_log, cs.log = cs.log, lambda *a: None
        try:
            self.assertFalse(cs.send_link("a1-x", "codex://threads/x"))
        finally:
            cs.load, cs.log = old, old_log


class PaneTarget(unittest.TestCase):
    def test_on_windows_a_pane_is_named_by_its_seat(self):
        # psmux gives the first pane of every session the id %1.
        self.assertEqual(cs.pane_target("sol1-pc-alpha", "%1", windows=True), "=sol1-pc-alpha:0.0")
        self.assertEqual(cs.pane_target("sol1-box-alpha", "%7", windows=False), "%7")


if __name__ == "__main__":
    unittest.main()

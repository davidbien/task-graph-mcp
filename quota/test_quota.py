#!/usr/bin/env python3
"""Tests of the quota tools: python3 quota/test_quota.py, or python3 -m pytest quota/ ( Python 3.9 or later; no
network; nothing outside temporary folders is written ).

The policy, the parsers against the samples, the directives, when a status is worth a commit, the state directory,
the seats, a whole poll ( probes faked ) with its files, hooks and git, the hook's note and its silence, the status
line's file, the task-graph sender against a fake server, and the local probe ( POSIX ).
"""
import importlib.machinery
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import quota_common as qc  # noqa: E402


def load_script(name):
    loader = importlib.machinery.SourceFileLoader(name.replace("-", "_"), os.path.join(HERE, name))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


poller = load_script("quota-poller")
hook = load_script("quota-hook")
P = dict(qc.DEFAULT_POLICY)
NOW = 1797100000
H = 3600


def r(pool, window, rem, resets_in=None, age=0):
    return qc.reading(pool, window, rem, NOW + resets_in if resets_in is not None else None, NOW - age, "h", "t")


class Parsers(unittest.TestCase):
    def test_agy_sample(self):
        text = open(os.path.join(HERE, "samples", "agy-usage.json"), encoding="utf-8").read()
        rs, err = qc.agy_readings(text, "m1", NOW)
        self.assertIsNone(err)
        got = {(x["pool"], x["window"]): x for x in rs}
        self.assertEqual(set(got), {(p, w) for p in ("antigravity_gemini", "antigravity_claude_gpt") for w in qc.WINDOWS})
        self.assertAlmostEqual(got[("antigravity_gemini", "weekly")]["remaining_pct"], 4.0, places=0)
        self.assertEqual(got[("antigravity_gemini", "weekly")]["resets_at"], qc.parse_time("2026-12-12T23:47:47Z"))
        self.assertIsNone(got[("antigravity_claude_gpt", "five_hour")]["resets_at"])   # 100%: no reset time

    def test_agy_signed_out_and_noise(self):
        rs, err = qc.agy_readings("Error: Please sign in to view account usage.\n", "m", NOW)
        self.assertEqual(rs, [])
        self.assertIn("sign in", err)
        text = "some warning\n" + open(os.path.join(HERE, "samples", "agy-usage.json"), encoding="utf-8").read()
        self.assertEqual(len(qc.agy_readings(text, "m", NOW)[0]), 4)

    def test_agy_counts(self):
        obj = {"status": "SUCCESS", "command": {"data": {"groups": [{"name": "Gemini Models", "buckets": [
            {"id": "gemini-5h", "window": "5h", "remaining": 30, "limit": 120}]}]}}}
        rs, _ = qc.agy_readings(json.dumps(obj), "m", NOW)
        self.assertEqual(rs[0]["remaining_pct"], 25.0)

    def test_claude_sample(self):
        qn = json.load(open(os.path.join(HERE, "samples", "quota-now.json"), encoding="utf-8"))
        rs = qc.claude_readings(qn, "x")
        self.assertEqual([(x["window"], x["remaining_pct"]) for x in rs], [("weekly", 68.0)])

    def test_sections(self):
        s = poller.sections("junk\n@@os\nLinux\n@@claude\n{\"a\":1}\n@@agy\nNO_AGY\n@@end\n")
        self.assertEqual(s["os"], "Linux")
        self.assertEqual(s["agy"], "NO_AGY")
        self.assertIn("end", s)


class Policy(unittest.TestCase):
    def test_shown_rates(self):
        # 32% left, 6%/h over the last hour, 3%/h over the three before it, the reset in 10h: the hour's rate empties
        # the window 4h40 before the reset; the 3 hours' about an hour and a half before it.
        hist = [r("claude", "weekly", 32 + 6 * m / 60.0, 10 * H, age=m * 60) for m in (50, 40, 30, 20, 10)]
        hist += [r("claude", "weekly", 38 + 3 * (m - 60) / 60.0, 10 * H, age=m * 60) for m in range(60, 181, 10)]
        rates = qc.judge_window(r("claude", "weekly", 32, 10 * H), NOW, P, hist)[2]["rates"]
        self.assertEqual([e["minutes"] for e in rates], [30, 60, 180])
        self.assertAlmostEqual(rates[0]["rate_pct_per_hour"], 6.0, places=1)
        self.assertAlmostEqual(rates[1]["rate_pct_per_hour"], 6.0, places=1)
        self.assertAlmostEqual(rates[1]["after_reset_s"], -(10 * H - 32 / 6.0 * H), delta=120)
        self.assertLess(rates[2]["rate_pct_per_hour"], 6.0)
        self.assertLess(rates[2]["after_reset_s"], 0)
        self.assertIsNone(qc.judge_window(r("claude", "weekly", 32, 10 * H), NOW, P, [])[2]["rates"][0]
                          ["rate_pct_per_hour"])

    def test_rate_spends_the_pool(self):
        # 3% left, used at 2%/h over the last 45 min, the reset in 1h: lasts to the reset, so OK.
        now_r = r("antigravity_gemini", "weekly", 3, 1 * H)
        hist = [r("antigravity_gemini", "weekly", 3 + 2 * m / 60.0, 1 * H, age=m * 60) for m in (45, 30, 15)]
        st, why, facts = qc.judge_window(now_r, NOW, P, hist)
        self.assertEqual(st, "OK", why)
        self.assertTrue(facts["lasts_to_reset"])
        self.assertAlmostEqual(facts["rate_pct_per_hour"], 2.0, places=1)
        # The same 3% at 12%/h with the reset 3h away: empty in 15 min, so WIND_DOWN; at 30%/h, 6 min: STAND_DOWN.
        hist = [r("antigravity_gemini", "weekly", 3 + 12 * m / 60.0, 3 * H, age=m * 60) for m in (45, 30, 15)]
        self.assertEqual(qc.judge_window(r("antigravity_gemini", "weekly", 3, 3 * H), NOW, P, hist)[0], "WIND_DOWN")
        hist = [r("antigravity_gemini", "weekly", 3 + 30 * m / 60.0, 3 * H, age=m * 60) for m in (45, 30, 15)]
        self.assertEqual(qc.judge_window(r("antigravity_gemini", "weekly", 3, 3 * H), NOW, P, hist)[0], "STAND_DOWN")
        # Empty before the reset but hours away: OK, with when it empties.
        hist = [r("claude", "weekly", 40 + 5 * m / 60.0, 86400, age=m * 60) for m in (45, 30, 15)]
        st, why, facts = qc.judge_window(r("claude", "weekly", 40, 86400), NOW, P, hist)
        self.assertEqual(st, "OK")
        self.assertAlmostEqual(facts["empties_at"], NOW + 8 * H, delta=900)   # readings are rounded
        # Readings of the previous period are not mixed in.
        hist = [r("claude", "weekly", 90, -86400 + 600, age=30 * 60)]
        self.assertEqual(qc.burn_rate(r("claude", "weekly", 40, 86400), hist, NOW, P)[1], "the window's average")
        self.assertEqual(qc.judge_window(r("claude", "weekly", 1, 86400), NOW, P, [])[0], "STAND_DOWN")
        # A pool barely moving: no empty date thousands of years out ( it overflowed time_t on the Mac ).
        hist = [r("claude", "weekly", 67.0001, 86400, age=30 * 60)]
        st, why, facts = qc.judge_window(r("claude", "weekly", 67, 86400), NOW, P, hist)
        self.assertEqual(st, "OK")
        self.assertNotIn("empties_at", facts)

    def test_rate_from_sparse_readings(self):
        # Claude's readings come every 30 min: 44% three hours ago down to 35% now is 3%/h, not the week's average
        # ( which reads about 0.4%/h ). The 45-minute slope has too few readings, so the 3-hour one is used.
        pts = [(180, 44), (150, 42), (120, 41), (90, 39), (60, 38), (30, 36)]
        hist = [r("claude", "weekly", v, 17 * H, age=m * 60 + 600) for m, v in pts]
        st, why, facts = qc.judge_window(r("claude", "weekly", 35, 17 * H, age=600), NOW, P, hist)
        self.assertAlmostEqual(facts["rate_pct_per_hour"], 3.0, delta=0.3)
        self.assertTrue(facts["rate_basis"].startswith("last 1"), facts["rate_basis"])
        self.assertFalse(facts["lasts_to_reset"])
        self.assertEqual(st, "OK", why)

    def test_window_average_without_history(self):
        # 60% used with 40% of the 5-hour window gone, 3h left: 40% at 30%/h empties in 1h20 - OK until 30 min out.
        st, why, facts = qc.judge_window(r("claude", "five_hour", 40, 3 * H), NOW, P)
        self.assertEqual((st, facts["rate_basis"], facts["lasts_to_reset"]), ("OK", "the window's average", False))
        self.assertEqual(qc.judge_window(r("claude", "five_hour", 10, 3 * H), NOW, P)[0], "WIND_DOWN")
        # Weekly: 50% used in 3.5 of 7 days is on pace.
        self.assertEqual(qc.judge_window(r("claude", "weekly", 51, int(3.5 * 86400)), NOW, P)[0], "OK")
        # The first minutes of a window: no rate, the floors.
        self.assertEqual(qc.judge_window(r("claude", "five_hour", 8, int(4.9 * H)), NOW, P)[0], "WIND_DOWN")
        self.assertEqual(qc.judge_window(r("claude", "five_hour", 50, int(4.9 * H)), NOW, P)[0], "OK")

    def test_history_record(self):
        import tempfile
        d = tempfile.mkdtemp()
        path = os.path.join(d, "h.jsonl")
        a = r("claude", "weekly", 50, H, age=60)
        qc.record_history(path, [a], NOW, 8)
        h = qc.record_history(path, [a, r("claude", "weekly", 49, H), r("claude", "weekly", 70, H, age=9 * 86400)], NOW, 8)
        self.assertEqual([x["remaining_pct"] for x in h], [50, 49])

    def test_stale_and_reset(self):
        self.assertEqual(qc.judge_window(r("claude", "weekly", 80, 86400, age=3 * H), NOW, P)[0], "STALE")
        self.assertEqual(qc.judge_window(r("claude", "five_hour", 5, -60), NOW, P)[0], "STALE")
        self.assertEqual(qc.judge_window(None, NOW, P)[0], "UNKNOWN")

    def test_weekly_outranks_and_missing_window(self):
        # Both windows at 5% with no rate to judge by ( their first minutes ): the weekly one's reason.
        p = qc.judge_pool("claude", {"five_hour": r("claude", "five_hour", 5, int(4.9 * H)),
                                     "weekly": r("claude", "weekly", 5, 7 * 86400 - 600)}, [], None, NOW, P)
        self.assertEqual(p["state"], "WIND_DOWN")
        self.assertTrue(p["reason"].startswith("weekly"), p["reason"])
        self.assertEqual(p["until"], NOW + 7 * 86400 - 600)
        p = qc.judge_pool("claude", {"five_hour": None, "weekly": r("claude", "weekly", 68, 2 * 86400)}, [], None, NOW, P)
        self.assertEqual(p["state"], "OK")
        p = qc.judge_pool("claude", {"five_hour": None, "weekly": None}, [], None, NOW, P)
        self.assertEqual(p["state"], "UNKNOWN")

    def test_signal_and_override(self):
        good = {"five_hour": r("antigravity_gemini", "five_hour", 90, H), "weekly": r("antigravity_gemini", "weekly", 80, 86400)}
        sig = [{"pool": "antigravity_gemini", "at": NOW - 60, "until": NOW + H, "host": "mac", "note": "Baseline model quota reached"}]
        p = qc.judge_pool("antigravity_gemini", good, sig, None, NOW, P)
        self.assertEqual((p["state"], p["until"]), ("STAND_DOWN", NOW + H))
        old = [dict(sig[0], until=NOW - 1)]
        self.assertEqual(qc.judge_pool("antigravity_gemini", good, old, None, NOW, P)["state"], "OK")
        p = qc.judge_pool("antigravity_gemini", good, sig, {"state": "OK", "until": NOW + 60, "reason": "finish the release"}, NOW, P)
        self.assertEqual((p["state"], p["forced"]), ("OK", True))
        p = qc.judge_pool("antigravity_gemini", good, [], {"state": "OK", "until": NOW - 60}, NOW, P)
        self.assertFalse(p["forced"])

    def test_directives(self):
        pools = {"claude": {"state": "STAND_DOWN", "reason": "x", "until": NOW + 5 * H, "until_iso": "t"},
                 "antigravity_claude_gpt": {"state": "OK", "reason": "y"},
                 "antigravity_gemini": {"state": "OK", "reason": "z"}}
        prev = {"antigravity_gemini": {"state": "STAND_DOWN"}}
        ds = qc.directives(pools, prev, NOW, P, {"claude": ["antigravity_claude_gpt"]})
        self.assertEqual([(d["action"], d["pool"], d.get("to")) for d in ds],
                         [("STAND_DOWN", "claude", None), ("SWITCH_POOL", "claude", "antigravity_claude_gpt"),
                          ("STAND_UP", "antigravity_gemini", None)])
        # The STAND_UP is carried for the hold, then dropped.
        prev2 = {"antigravity_gemini": {"state": "OK", "stand_up_since": NOW - 10 * 60}}
        pools2 = json.loads(json.dumps(pools))
        self.assertTrue(any(d["action"] == "STAND_UP" for d in qc.directives(pools2, prev2, NOW, P, {})))
        # Back within two hours: WAIT, and no hand-over.
        soon = json.loads(json.dumps(pools))
        soon["claude"]["until"] = NOW + 90 * 60
        ds = qc.directives(soon, {}, NOW, P, {"claude": ["antigravity_claude_gpt"]})
        self.assertEqual([d["action"] for d in ds], ["STAND_DOWN", "WAIT"])
        prev3 = {"antigravity_gemini": {"state": "OK", "stand_up_since": NOW - 61 * 60}}
        self.assertFalse(any(d["action"] == "STAND_UP" for d in qc.directives(json.loads(json.dumps(pools)), prev3, NOW, P, {})))


class Change(unittest.TestCase):
    def status(self, gem=80.0, state="OK", reach=True, at=NOW):
        cfg = {"policy": {}}
        rs = [r("antigravity_gemini", "weekly", gem, 86400 + at - NOW, age=NOW - at),
              r("claude", "weekly", 70, 86400 + at - NOW, age=NOW - at)]
        st = poller.build_status(cfg, [{"name": "m", "reachable": reach, "os": "Linux"}], rs, [], {}, None, at)
        st["pools"]["antigravity_gemini"]["state"] = state if state != "OK" else st["pools"]["antigravity_gemini"]["state"]
        return st

    def test_change(self):
        cfg = {"commit_on_move_pts": 10, "heartbeat_hours": 12}
        a = self.status()
        self.assertEqual(poller.meaningful_change(a, None, cfg), "first status")
        self.assertIsNone(poller.meaningful_change(self.status(gem=75), a, cfg))
        self.assertIn("moved", poller.meaningful_change(self.status(gem=69), a, cfg))
        self.assertIn("->", poller.meaningful_change(self.status(gem=25), a, cfg))
        self.assertIn("unreachable", poller.meaningful_change(self.status(reach=False), a, cfg))
        self.assertEqual(poller.meaningful_change(self.status(at=NOW + 13 * H), a, cfg), "heartbeat")

    def test_markdown(self):
        md = poller.status_md(self.status())
        self.assertIn("| antigravity_gemini | **OK** |", md)


class Sessions(unittest.TestCase):
    ALLOWED = {"fable": ["m1/*review*"]}

    def test_parse_and_flag(self):
        text = "\n".join([
            'noise',
            'S {"name": "w1", "model": "claude-opus-5-5", "effort": "high", "last_s": 100, "id": "a"}',
            'S {"name": "w1", "model": "claude-fable-5-2", "effort": "low", "last_s": 50, "id": "b"}',
            'S {"name": "rev-review", "model": "claude-fable-5-2", "effort": "high", "last_s": 90}',
            'S {broken'])
        ss = qc.parse_sessions(text, "m1")
        self.assertEqual([s["name"] for s in ss], ["w1", "rev-review"])
        self.assertEqual(ss[0]["model"], "claude-opus-5-5", "a resumed session keeps its newest transcript")
        self.assertIsNone(qc.model_flag(ss[0], self.ALLOWED, "opus"))
        self.assertIsNone(qc.model_flag(ss[1], self.ALLOWED, "opus"), "the allowed reviewer")
        self.assertEqual(qc.model_flag(dict(ss[1], machine="m2"), self.ALLOWED, "opus"), "fable, not opus")
        self.assertEqual(qc.model_flag({"machine": "m", "name": "x", "model": "claude-sonnet-5-5"}, {}, "opus"),
                         "sonnet, not opus")
        # No expected model: nothing is flagged.
        self.assertIsNone(qc.model_flag(dict(ss[1], machine="m2"), self.ALLOWED))
        self.assertEqual(qc.model_short("claude-opus-5-5"), "opus 5.5")

    def test_the_reader_reads_a_transcript(self):
        with tempfile.TemporaryDirectory() as home:
            d = os.path.join(home, ".claude", "projects", "-x-proj")
            os.makedirs(d)
            with open(os.path.join(d, "1234abcd-0000.jsonl"), "w") as f:
                f.write('{"type":"custom-title","customTitle":"proj-worker"}\n')
                f.write('{"type":"assistant","message":{"model":"claude-fable-5-2"},"effort":"high","cwd":"/x/proj"}\n')
                f.write('{"type":"assistant","message":{"model":"claude-opus-5-5"},"effort":"medium","cwd":"/x/proj"}\n')
            env = dict(os.environ, HOME=home, USERPROFILE=home)
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, env=env,
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
            ss = qc.parse_sessions(out, "m")
            self.assertEqual(len(ss), 1)
            self.assertEqual((ss[0]["name"], ss[0]["model"], ss[0]["effort"]), ("proj-worker", "claude-opus-5-5", "medium"))

    def test_the_reader_reads_an_antigravity_conversation(self):
        import sqlite3

        def vi(n):
            out = bytearray()
            while n >= 0x80:
                out.append((n & 0x7f) | 0x80); n >>= 7
            return bytes(out + bytearray([n]))

        def ld(field, payload):          # a protobuf length-delimited field
            return vi((field << 3) | 2) + vi(len(payload)) + payload
        with tempfile.TemporaryDirectory() as home:
            base = os.path.join(home, ".gemini", "antigravity")
            os.makedirs(os.path.join(base, "conversations"))
            c = sqlite3.connect(os.path.join(base, "conversation_summaries.db"))
            c.execute("create table conversation_summaries ( conversation_id text, title text, last_modified_time text,"
                      " workspace_uris text, killed numeric )")
            lmt = time.strftime("%Y-%m-%d %H:%M:%S.123+00:00", time.gmtime())
            c.execute("insert into conversation_summaries values ( 'abcd1234-0', 'gem-w1', ?, ?, 0 )",
                      (lmt, '["file:///x/proj"]'))
            c.commit(); c.close()
            d = sqlite3.connect(os.path.join(base, "conversations", "abcd1234-0.db"))
            d.execute("create table gen_metadata ( idx integer, data blob )")
            d.execute("insert into gen_metadata values ( 1, ? )", (ld(3, ld(28, b"gemini-4-neon-high")) + ld(1, ld(19, b"gemini-4-neon")),))
            d.execute("insert into gen_metadata values ( 2, ? )", (ld(1, ld(19, b"gemini-4-neon")),))
            d.commit(); d.close()
            env = dict(os.environ, HOME=home, USERPROFILE=home)
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, env=env,
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
            ss = qc.parse_sessions(out, "m")
            self.assertEqual([(s["tool"], s["name"], s["model"], s["effort"], s["cwd"]) for s in ss],
                             [("agy", "gem-w1", "gemini-4-neon", "high", "/x/proj")])
            self.assertIsNone(qc.model_flag(ss[0], self.ALLOWED))
            self.assertEqual(qc.model_short("gemini-4-neon"), "gemini-4-neon")

    def test_a_model_change_commits_and_effort_does_not(self):
        cfg = {"commit_on_move_pts": 10, "heartbeat_hours": 12, "models_allowed": self.ALLOWED, "expected_model": "opus"}

        def st(model, effort="high", name="w1"):
            rep = {"name": "m1", "reachable": True, "os": "Linux",
                   "sessions": [{"machine": "m1", "name": name, "model": model, "effort": effort, "last_s": NOW}]}
            return poller.build_status(cfg, [rep], [], [], {}, None, NOW)
        a = st("claude-opus-5-5")
        self.assertNotIn("sessions", a["machines"]["m1"])
        self.assertIsNone(poller.meaningful_change(st("claude-opus-5-5", "low"), a, cfg))
        self.assertIn("now fable 5.2", poller.meaningful_change(st("claude-fable-5-2"), a, cfg))
        self.assertIn("fable, not opus", poller.meaningful_change(
            dict(st("claude-fable-5-2", name="w2"), sessions=a["sessions"] + st("claude-fable-5-2", name="w2")["sessions"]), a, cfg))
        md = poller.status_md(st("claude-fable-5-2"))
        self.assertIn("| m1 | w1 | fable 5.2 | high | 0 min ago | **fable, not opus** |", md)


class Hook(unittest.TestCase):
    def test_silent_when_ok_and_speaks_when_not(self):
        st = {"updated_at_s": NOW, "pools": {"claude": {"state": "OK", "reason": "70% left"}}, "directives": []}
        self.assertEqual(hook.note(st, None, NOW, P), (None, None))
        st["pools"]["claude"] = {"state": "STAND_DOWN", "reason": "weekly: 12% left",
                                 "weekly": {"remaining_pct": 12, "resets_at": NOW + H}}
        st["directives"] = [{"target": "*", "pool": "claude", "action": "SWITCH_POOL", "to": "antigravity_claude_gpt"}]
        key, text = hook.note(st, None, NOW, P)
        self.assertTrue(key.startswith("STAND_DOWN"))
        self.assertIn("12% left", text)
        self.assertIn("antigravity_claude_gpt", text)

    def test_local_reading_fresher_than_the_coordinator(self):
        st = {"updated_at_s": NOW - 600, "pools": {"claude": {"state": "OK", "reason": "40% left"}}, "directives": []}
        local = {"written_at": NOW - 5, "host": "x", "rate_limits": {"seven_day": {"used_percentage": 99.5, "resets_at": NOW + 86400}}}
        key, text = hook.note(st, local, NOW, P)
        self.assertTrue(key.startswith("STAND_DOWN"))
        self.assertIn("this machine's reading", text)

    def test_once_then_quiet(self):
        with tempfile.TemporaryDirectory() as home:
            qn = os.path.join(home, "qn.json")
            json.dump({"written_at": qc.now_s(), "rate_limits": {"seven_day": {"used_percentage": 99.5,
                                                                             "resets_at": qc.now_s() + 86400}}}, open(qn, "w"))
            env = dict(os.environ, HOME=home, QUOTA_NOW_FILE=qn, QUOTA_STATUS_FILE=os.path.join(home, "none.json"),
                       QUOTA_CONFIG=os.path.join(home, "none.json"))
            ev = json.dumps({"hook_event_name": "PostToolUse", "session_id": "s1"})
            run = lambda: subprocess.run([sys.executable, os.path.join(HERE, "quota-hook")], input=ev, env=env,
                                         stdout=subprocess.PIPE, universal_newlines=True).stdout
            first = run()
            out = json.loads(first)["hookSpecificOutput"]
            self.assertEqual(out["hookEventName"], "PostToolUse")
            self.assertIn("STAND_DOWN", out["additionalContext"])
            self.assertEqual(run(), "")


class Scripts(unittest.TestCase):
    def test_statusline_writes_the_reading(self):
        with tempfile.TemporaryDirectory() as d:
            qn = os.path.join(d, "quota-now.json")
            inp = {"model": {"display_name": "Opus"}, "cwd": "/a/b",
                   "rate_limits": {"seven_day": {"used_percentage": 32, "resets_at": NOW}}}
            out = subprocess.run([sys.executable, os.path.join(HERE, "quota-statusline")], input=json.dumps(inp),
                                 env=dict(os.environ, QUOTA_NOW_FILE=qn, QUOTA_STATUS_FILE=os.path.join(d, "none.json")), stdout=subprocess.PIPE,
                                 universal_newlines=True).stdout
            self.assertIn("wk 68% left", out)
            self.assertEqual(json.load(open(qn))["rate_limits"]["seven_day"]["used_percentage"], 32)
            # No rate limits ( an API-key session, or before the first answer ): no file written.
            os.remove(qn)
            subprocess.run([sys.executable, os.path.join(HERE, "quota-statusline")], input="{}",
                           env=dict(os.environ, QUOTA_NOW_FILE=qn, QUOTA_STATUS_FILE=os.path.join(d, "none.json")), stdout=subprocess.PIPE, universal_newlines=True)
            self.assertFalse(os.path.exists(qn))

    @unittest.skipIf(os.name == "nt", "the POSIX probe")
    def test_local_probe(self):
        p = poller.probe_target({"ssh": {"probe_timeout_s": 90}}, "local")
        s = poller.sections(p["raw"])
        self.assertIn(s["os"], ("Linux", "Darwin"))
        self.assertIn("end", s)
        self.assertIn("sessions", s)


class TaskGraphSync(unittest.TestCase):
    """The sessions' model and effort sent to a task-graph server."""

    SESSIONS = [
        {"machine": "server1", "name": "gem1-proj", "model": "gemini-4-neon", "effort": "medium"},
        {"machine": "server1", "name": "", "model": "claude-opus-5-5", "effort": "high"},
        {"machine": "laptop1", "name": "worker2-proj", "model": "claude-opus-5-5", "effort": "high"},
    ]
    CFG = {"ssh": {"connect_timeout_s": 8}, "machines": [
        {"name": "server1", "targets": ["me@server1.example"], "task_graph": True},
        {"name": "laptop1", "targets": ["me@laptop1.example"]},
    ]}

    def test_profiles_of_one_machine_with_a_name(self):
        self.assertEqual(qc.task_graph_profiles(self.SESSIONS, "server1"),
                         {"profiles": [{"name": "gem1-proj", "model": "gemini-4-neon", "effort": "medium"}]})

    def test_sync_only_task_graph_machines_over_their_probe_address(self):
        calls = []

        def runner(cmd, timeout, stdin=None):
            calls.append((cmd, json.loads(stdin)))
            return 0, '{"ok": true, "updated": ["gem1-proj"], "unchanged": [], "unknown": []}'
        reports = [{"name": "server1", "reachable": True, "os": "Linux", "via": "me@server1.example"},
                   {"name": "laptop1", "reachable": True, "os": "Darwin", "via": "local"}]
        got = poller.task_graph_sync(self.CFG, reports, self.SESSIONS, runner)
        self.assertEqual(list(got), ["server1"])
        self.assertEqual(len(calls), 1)
        cmd, payload = calls[0]
        self.assertIn("me@server1.example", cmd)
        self.assertEqual(payload["profiles"][0]["name"], "gem1-proj")

    def test_sync_skips_windows_unreachable_and_reports_errors(self):
        def runner(cmd, timeout, stdin=None):
            return 1, "ssh: broken"
        win = [{"name": "server1", "reachable": True, "os": "Windows", "via": "me@server1-win"}]
        self.assertEqual(poller.task_graph_sync(self.CFG, win, self.SESSIONS, runner), {})
        down = [{"name": "server1", "reachable": False}]
        self.assertEqual(poller.task_graph_sync(self.CFG, down, self.SESSIONS, runner), {})
        up = [{"name": "server1", "reachable": True, "os": "Linux", "via": "me@x"}]
        got = poller.task_graph_sync(self.CFG, up, self.SESSIONS, runner)
        self.assertIn("error", got["server1"])

    @unittest.skipIf(os.name == "nt", "the POSIX sender")
    def test_sender_posts_with_the_machines_own_token(self):
        import http.server
        import threading
        seen = {}

        class H(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                seen["path"] = self.path
                seen["auth"] = self.headers.get("Authorization")
                seen["body"] = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b'{"ok": true, "updated": [], "unchanged": [], "unknown": ["x"]}')

            def log_message(self, *a):
                pass
        srv = http.server.HTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.handle_request, daemon=True).start()
        with tempfile.TemporaryDirectory() as home:
            os.makedirs(os.path.join(home, ".config"))
            with open(os.path.join(home, ".config", "task-graph-mcp.env"), "w") as f:
                f.write("# test\nTASK_GRAPH_HTTP_ADDR=127.0.0.1:%d\nTASK_GRAPH_TOKEN=s3cret\n" % srv.server_port)
            env = {k: v for k, v in os.environ.items() if not k.startswith("TASK_GRAPH")}
            env["HOME"] = home
            out = subprocess.run(["sh", "-c", qc.task_graph_sender_command()], input=b'{"profiles": []}',
                                 stdout=subprocess.PIPE, env=env, timeout=20).stdout.decode()
        srv.server_close()
        self.assertEqual(seen["path"], "/api/workers/profiles")
        self.assertEqual(seen["auth"], "Bearer s3cret")
        self.assertEqual(seen["body"], {"profiles": []})
        self.assertEqual(json.loads(out)["unknown"], ["x"])


class TaskGraphDirectivesAndSwap(unittest.TestCase):
    """The poll's directives into task-graph, and the hot switch of a worktree."""

    NOW = 1_800_000_000_000
    WT = [{"id": "v:/a", "lease_state": "active", "active_worker_id": "gem1",
           "seats": [{"worker_id": "gem1", "pool": "antigravity_gemini", "last_heartbeat": NOW},
                     {"worker_id": "cl1", "pool": "claude", "last_heartbeat": NOW - 10_000}]},
          {"id": "v:/b", "lease_state": "handoff_pending", "active_worker_id": "gem2",
           "seats": [{"worker_id": "gem2", "pool": "antigravity_gemini", "last_heartbeat": NOW},
                     {"worker_id": "cl2", "pool": "claude", "last_heartbeat": NOW}]},
          {"id": "v:/c", "lease_state": "active", "active_worker_id": "gem3",
           "seats": [{"worker_id": "gem3", "pool": "antigravity_gemini", "last_heartbeat": NOW},
                     {"worker_id": "cl3", "pool": "claude", "last_heartbeat": NOW - 3_600_000}]},
          {"id": "v:/d", "lease_state": "active", "active_worker_id": "cl4",
           "seats": [{"worker_id": "cl4", "pool": "claude", "last_heartbeat": NOW},
                     {"worker_id": "gem4", "pool": "antigravity_gemini", "last_heartbeat": NOW}]}]
    SWITCH = [{"target": "*", "pool": "antigravity_gemini", "action": "STAND_DOWN", "reason": "1%"},
              {"target": "*", "pool": "antigravity_gemini", "action": "SWITCH_POOL", "to": "claude", "reason": "gemini out"}]

    def test_switch_moves_only_active_trees_of_that_pool_with_a_live_standby(self):
        plan = qc.task_graph_swap_plan(self.WT, self.SWITCH, self.NOW)
        self.assertEqual(plan, [{"worktree": "v:/a", "from_worker": "gem1", "to_worker": "cl1", "force": False,
                                 "reason": "gemini out"}])

    def test_no_switch_no_swap(self):
        self.assertEqual(qc.task_graph_swap_plan(self.WT, self.SWITCH[:1], self.NOW), [])
        wait = [{"pool": "antigravity_gemini", "action": "WAIT"}]
        self.assertEqual(qc.task_graph_swap_plan(self.WT, wait, self.NOW), [])

    def test_a_target_limits_the_switch(self):
        d = [dict(self.SWITCH[1], target="gem9")]
        self.assertEqual(qc.task_graph_swap_plan(self.WT, d, self.NOW), [])

    def test_directives_payload_keeps_the_servers_fields(self):
        d = [{"target": "*", "pool": "claude", "action": "STAND_UP", "since": "x", "reason": "ok"}]
        self.assertEqual(qc.task_graph_directives(d), [{"target": "*", "pool": "claude", "action": "STAND_UP", "reason": "ok"}])

    def test_sync_sends_directives_even_with_no_profiles_and_swap_by_config(self):
        calls = []

        def runner(cmd, timeout, stdin=None):
            calls.append(json.loads(stdin))
            return 0, '{"directives": {"ok": true, "changed": 2}, "swaps": []}'
        cfg = {"ssh": {}, "machines": [{"name": "server1", "targets": ["x"], "task_graph": True, "task_graph_swap": True}]}
        reports = [{"name": "server1", "reachable": True, "os": "Linux", "via": "local"}]
        got = poller.task_graph_sync(cfg, reports, [], runner, directives=self.SWITCH)
        self.assertEqual(got["server1"]["directives"]["changed"], 2)
        self.assertEqual(calls[0]["profiles"], [])
        self.assertTrue(calls[0]["swap"])
        self.assertEqual([d["action"] for d in calls[0]["directives"]], ["STAND_DOWN", "SWITCH_POOL"])
        # An empty list is sent too: the server clears what is gone.
        poller.task_graph_sync(cfg, reports, [], runner, directives=[])
        self.assertEqual(calls[1]["directives"], [])

    @unittest.skipIf(os.name == "nt", "the POSIX sender")
    def test_sender_syncs_and_swaps_against_a_server(self):
        import http.server
        import threading
        seen = []
        wt = self.WT

        class H(http.server.BaseHTTPRequestHandler):
            def _answer(self, obj):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(obj).encode())

            def do_GET(self):
                seen.append(("GET", self.path, None))
                shift = int(time.time() * 1000) - TaskGraphDirectivesAndSwap.NOW
                fresh = json.loads(json.dumps(wt))
                for w in fresh:
                    for st in w["seats"]:
                        st["last_heartbeat"] += shift
                self._answer({"worktrees": fresh})

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                seen.append(("POST", self.path, body))
                self._answer({"ok": True, "changed": 1} if "sync" in self.path else
                             {"state": "requested"} if "swap" in self.path else {"updated": []})

            def log_message(self, *a):
                pass
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        with tempfile.TemporaryDirectory() as home:
            os.makedirs(os.path.join(home, ".config"))
            with open(os.path.join(home, ".config", "task-graph-mcp.env"), "w") as f:
                f.write("TASK_GRAPH_HTTP_ADDR=127.0.0.1:%d\nTASK_GRAPH_TOKEN=t\n" % srv.server_port)
            env = {k: v for k, v in os.environ.items() if not k.startswith("TASK_GRAPH")}
            env["HOME"] = home
            payload = {"profiles": [], "directives": qc.task_graph_directives(self.SWITCH), "swap": True}
            out = subprocess.run(["sh", "-c", qc.task_graph_sender_command()], input=json.dumps(payload).encode(),
                                 stdout=subprocess.PIPE, env=env, timeout=20).stdout.decode()
        srv.shutdown()
        srv.server_close()
        got = json.loads(out)
        self.assertNotIn("error", got)
        self.assertEqual(got["directives"]["changed"], 1)
        self.assertEqual([s["asked"]["worktree"] for s in got["swaps"]], ["v:/a"])
        self.assertEqual([p for m, p, b in seen], ["/api/workers/profiles", "/api/directives/sync", "/api/worktrees",
                                                   "/api/worktrees/swap"])


class QuotaSettings(unittest.TestCase):
    """The settings page's file and what it does to the directives."""

    def pools(self, claude_left=20, claude_state="OK", gemini_state="OK"):
        def pool(left, state):
            w = {"remaining_pct": left, "resets_at_iso": "2026-12-18T05:00:00Z"}
            return {"state": state, "reason": "r", "until": None, "until_iso": None, "five_hour": w, "weekly": None}
        return {"claude": pool(claude_left, claude_state), "antigravity_claude_gpt": pool(80, "OK"),
                "antigravity_gemini": pool(90, gemini_state)}

    def test_clean_drops_what_is_not_a_setting(self):
        got = qc.clean_settings({"pools": {"claude": {"worker_reserve_pct": "25", "bogus": 1, "stand_down_pct": ""},
                                           "nopool": {"swap": True}},
                                 "overrides": {"claude": {"state": "STAND_DOWN"}, "x": {"state": "NO"}}})
        self.assertEqual(got, {"schema": 1, "pools": {"claude": {"worker_reserve_pct": 25}},
                               "overrides": {"claude": {"state": "STAND_DOWN"}}})

    def test_missing_file_is_the_default_reserve(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(qc.load_settings(os.path.join(d, "settings.json"))["pools"]["claude"]["worker_reserve_pct"], 25)
            path = os.path.join(d, "s", "settings.json")
            qc.save_settings(path, {"pools": {"claude": {"stand_down_pct": 5}}})
            self.assertEqual(qc.load_settings(path)["pools"], {"claude": {"stand_down_pct": 5}})

    def test_reserve_stands_down_workers_by_name_not_coordinators(self):
        st = qc.clean_settings({"pools": {"claude": {"worker_reserve_pct": 25}}})
        d = qc.directives(self.pools(), {}, 0, qc.DEFAULT_POLICY, {"claude": ["antigravity_gemini"]}, st,
                          {"claude": ["worker1-x", "worker2-x"]})
        self.assertEqual([(x["action"], x["target"], x.get("to")) for x in d],
                         [("STAND_DOWN", "worker1-x", None), ("SWITCH_POOL", "worker1-x", "antigravity_gemini"),
                          ("STAND_DOWN", "worker2-x", None), ("SWITCH_POOL", "worker2-x", "antigravity_gemini")])
        self.assertEqual(d[0]["until"], "2026-12-18T05:00:00Z")
        # Above the reserve: nothing.
        self.assertEqual(qc.directives(self.pools(claude_left=40), {}, 0, qc.DEFAULT_POLICY, {}, st,
                                       {"claude": ["worker1-x"]}), [])

    def test_swap_off_means_no_switch(self):
        st = qc.clean_settings({"pools": {"antigravity_gemini": {"swap": False}}})
        d = qc.directives(self.pools(claude_left=90, gemini_state="STAND_DOWN"), {}, 0, qc.DEFAULT_POLICY,
                          {"antigravity_gemini": ["claude"]}, st)
        self.assertEqual([x["action"] for x in d], ["STAND_DOWN"])
        d = qc.directives(self.pools(claude_left=90, gemini_state="STAND_DOWN"), {}, 0, qc.DEFAULT_POLICY,
                          {"antigravity_gemini": ["claude"]}, qc.clean_settings({}))
        self.assertEqual([x["action"] for x in d], ["STAND_DOWN", "SWITCH_POOL"])

    def test_pct_marks_judge_a_window(self):
        r = {"remaining_pct": 15, "observed_at": 1000, "resets_at": 99999, "window": "five_hour"}
        pol = qc.pool_policy(qc.DEFAULT_POLICY, qc.clean_settings({"pools": {"claude": {"wind_down_pct": 20}}}), "claude")
        self.assertEqual(qc.judge_window(r, 1000, pol)[0], "WIND_DOWN")
        pol = qc.pool_policy(qc.DEFAULT_POLICY, qc.clean_settings({"pools": {"claude": {"stand_down_pct": 15}}}), "claude")
        self.assertEqual(qc.judge_window(r, 1000, pol)[0], "STAND_DOWN")

    def test_workers_by_pool_leaves_coordinators(self):
        sessions = [{"tool": "claude", "name": "lead-proj"}, {"tool": "claude", "name": "coord-other"},
                    {"tool": "claude", "name": "worker1-proj"}, {"tool": "agy", "name": "gem1", "model": "gemini-4-neon"},
                    {"tool": "claude", "name": ""}]
        seats = qc.clean_seats([{"name": "lead-proj", "role": "coordinator"}])
        self.assertEqual(qc.workers_by_pool(sessions, seats, ["coord-*"]),
                         {"claude": ["worker1-proj"], "antigravity_gemini": ["gem1"]})


class QuotaAlerts(unittest.TestCase):
    """ntfy alerts on WIND_DOWN, STAND_DOWN, and accepted tree swaps; never repeat an unchanged state."""

    def make_status(self, **states_and_reasons):
        pools = {}
        for p in qc.POOLS:
            st, reason = states_and_reasons.get(p, ("OK", "plenty left"))
            pools[p] = {"state": st, "reason": reason}
        return {"pools": pools}

    def test_a1_a2_transitions_and_no_repeat(self):
        sent = []
        send = lambda t, m: sent.append((t, m))  # noqa: E731
        ok = self.make_status()
        wd = self.make_status(claude=("WIND_DOWN", "12% left, resets 03:00"))
        sd = self.make_status(claude=("STAND_DOWN", "0% left, resets 03:00"))

        # OK -> WIND_DOWN (A1)
        got = poller.quota_alerts({}, wd, ok, None, send=send)
        self.assertEqual(len(got), 1)
        self.assertIn("claude", sent[-1][0])
        self.assertIn("wind", sent[-1][0].lower())
        self.assertIn("12% left", sent[-1][1])

        # WIND_DOWN -> WIND_DOWN (A-no-repeat)
        self.assertEqual(poller.quota_alerts({}, wd, wd, None, send=send), [])
        self.assertEqual(len(sent), 1)

        # WIND_DOWN -> STAND_DOWN (A2)
        got = poller.quota_alerts({}, sd, wd, None, send=send)
        self.assertEqual(len(got), 1)
        self.assertIn("claude", sent[-1][0])
        self.assertIn("stood down", sent[-1][0].lower())
        self.assertIn("0% left", sent[-1][1])

        # STAND_DOWN -> STAND_DOWN (A-no-repeat)
        self.assertEqual(poller.quota_alerts({}, sd, sd, None, send=send), [])
        self.assertEqual(len(sent), 2)

        # STAND_DOWN -> OK: working again message (A4 / Q2)
        got = poller.quota_alerts({}, ok, sd, None, send=send)
        self.assertEqual(len(got), 1)
        self.assertIn("claude", sent[-1][0])
        self.assertIn("working again", sent[-1][0].lower())
        self.assertIn("plenty left", sent[-1][1])

        # OK -> OK: no message
        self.assertEqual(poller.quota_alerts({}, ok, ok, None, send=send), [])

        # WIND_DOWN -> OK (never stood down): no message
        self.assertEqual(poller.quota_alerts({}, ok, wd, None, send=send), [])

    def test_a3_accepted_swaps_only_and_one_message_per_poll(self):
        sent = []
        send = lambda t, m: sent.append((t, m))  # noqa: E731
        ok = self.make_status()
        sync = {
            "server1": {
                "swaps": [
                    {
                        "asked": {"worktree": "v:/a", "from_worker": "w1", "to_worker": "w2", "reason": "claude low"},
                        "answer": {"state": "requested"},
                    },
                    {
                        "asked": {"worktree": "v:/b", "from_worker": "w3", "to_worker": "w4", "reason": "claude low"},
                        "answer": {"error": "standby missing"},
                    },
                    {
                        "asked": {"worktree": "v:/c", "from_worker": "w5", "to_worker": "w6", "reason": "quota"},
                        "answer": {"ok": True},
                    },
                ]
            }
        }
        got = poller.quota_alerts({}, ok, ok, sync, send=send)
        self.assertEqual(len(got), 1, "one message per poll listing accepted swaps")
        title, body = sent[0]
        self.assertIn("2", title)
        self.assertIn("switching", title)
        self.assertIn("requested", title)
        self.assertNotIn("switched", title, "graceful swaps must say requested, not switched")
        self.assertIn("v:/a: w1 -> w2 ( claude low )", body)
        self.assertIn("v:/c: w5 -> w6 ( quota )", body)
        self.assertNotIn("v:/b", body, "errored swap must not be announced")

        # Completed/forced swap says "switched".
        sent.clear()
        forced = {
            "server1": {
                "swaps": [{
                    "asked": {"worktree": "v:/a", "from_worker": "w1", "to_worker": "w2", "force": True, "reason": "out"},
                    "answer": {"state": "completed"},
                }]
            }
        }
        poller.quota_alerts({}, ok, ok, forced, send=send)
        self.assertEqual(len(sent), 1)
        self.assertIn("switched 1 tree", sent[0][0])
        self.assertNotIn("requested", sent[0][0])

        # All swaps errored -> no message
        err_only = {"server1": {"swaps": [sync["server1"]["swaps"][1]]}}
        self.assertEqual(poller.quota_alerts({}, ok, ok, err_only, send=send), [])

    def test_ntfy_failure_never_raises(self):
        def boom(t, m):
            raise OSError("ntfy down")
        ok = self.make_status()
        sd = self.make_status(claude=("STAND_DOWN", "empty"))
        self.assertEqual(poller.quota_alerts({}, sd, ok, None, send=boom), [])

    def test_q3_known_state_carries_across_stale_and_unknown(self):
        ok = self.make_status(claude=("OK", "back since 05:00"))
        wd = self.make_status(claude=("WIND_DOWN", "12% left"))
        sd = self.make_status(claude=("STAND_DOWN", "0% left"))
        stale = self.make_status(claude=("STALE", "reset; no reading since"))
        unk = self.make_status(claude=("UNKNOWN", "unreachable"))

        # 1. STAND_DOWN -> STALE -> OK sends `working again` once on the OK poll.
        with tempfile.TemporaryDirectory() as d:
            sent = []
            send = lambda t, m: sent.append((t, m))  # noqa: E731
            poller.quota_alerts({}, stale, sd, None, send=send, state_dir=d)
            self.assertEqual(sent, [], "STALE must send nothing")
            poller.quota_alerts({}, ok, stale, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 1)
            self.assertIn("working again", sent[0][0].lower())
            self.assertIn("back since 05:00", sent[0][1])

        # 2. WIND_DOWN -> STALE -> WIND_DOWN sends nothing on the second WIND_DOWN.
        with tempfile.TemporaryDirectory() as d:
            sent = []
            send = lambda t, m: sent.append((t, m))  # noqa: E731
            poller.quota_alerts({}, wd, ok, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 1)
            poller.quota_alerts({}, stale, wd, None, send=send, state_dir=d)
            poller.quota_alerts({}, wd, stale, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 1, "must not re-send winding down after STALE")

        # 3. STAND_DOWN -> UNKNOWN -> UNKNOWN -> OK sends `working again` once.
        with tempfile.TemporaryDirectory() as d:
            sent = []
            send = lambda t, m: sent.append((t, m))  # noqa: E731
            poller.quota_alerts({}, sd, ok, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 1)
            poller.quota_alerts({}, unk, sd, None, send=send, state_dir=d)
            poller.quota_alerts({}, unk, unk, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 1)
            poller.quota_alerts({}, ok, unk, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 2)
            self.assertIn("working again", sent[1][0].lower())

        # 4. First run with no known state (previous STALE or None): silent, then tracks.
        with tempfile.TemporaryDirectory() as d:
            sent = []
            send = lambda t, m: sent.append((t, m))  # noqa: E731
            poller.quota_alerts({}, wd, stale, None, send=send, state_dir=d)
            self.assertEqual(sent, [], "no message when pool had no prior known state")
            poller.quota_alerts({}, sd, wd, None, send=send, state_dir=d)
            self.assertEqual(len(sent), 1)
            self.assertIn("stood down", sent[0][0].lower())


class Env(object):
    """Sets and clears environment variables for a block, and puts them back after."""

    def __init__(self, **kv):
        self.kv = kv

    def __enter__(self):
        self.old = {k: os.environ.get(k) for k in self.kv}
        for k, v in self.kv.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v

    def __exit__(self, *a):
        for k, v in self.old.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


class StateDir(unittest.TestCase):
    """The state directory: --dir, else $TASK_GRAPH_QUOTA_DIR, else ~/.local/share/quota-poller - the dashboard's."""

    def test_flag_over_env_over_default(self):
        with Env(TASK_GRAPH_QUOTA_DIR="/tmp/q-env", HOME="/tmp/h"):
            self.assertEqual(qc.state_dir("/tmp/q-flag"), "/tmp/q-flag")
            self.assertEqual(qc.state_dir(), "/tmp/q-env")
        with Env(TASK_GRAPH_QUOTA_DIR=None, HOME="/tmp/h"):
            self.assertEqual(qc.state_dir(), "/tmp/h/.local/share/quota-poller")
            self.assertEqual(qc.state_dir("~/q"), "/tmp/h/q")
            self.assertEqual(qc.settings_path(), "/tmp/h/.local/share/quota-poller/settings.json")
            self.assertEqual(qc.settings_path("/x"), "/x/settings.json")

    def test_config_and_status_paths(self):
        with Env(QUOTA_CONFIG=None, QUOTA_STATUS_FILE=None, TASK_GRAPH_QUOTA_DIR="/tmp/q"):
            self.assertEqual(qc.config_path(), "/tmp/q/config.json")
            self.assertEqual(qc.config_path(None, "/d"), "/d/config.json")
            self.assertEqual(qc.config_path("/c.json", "/d"), "/c.json")
            self.assertEqual(qc.status_path(), "/tmp/q/status.json")
        with Env(QUOTA_CONFIG="/e.json", QUOTA_STATUS_FILE="/s.json"):
            self.assertEqual(qc.config_path(None, "/d"), "/e.json")
            self.assertEqual(qc.status_path("/d"), "/s.json")

    def test_hook_reads_the_state_dir(self):
        with tempfile.TemporaryDirectory() as d:
            st = {"updated_at_s": qc.now_s(), "directives": [],
                  "pools": {"claude": {"state": "STAND_DOWN", "reason": "weekly: 1% left",
                                       "weekly": {"remaining_pct": 1, "resets_at": qc.now_s() + H}}}}
            json.dump(st, open(os.path.join(d, "status.json"), "w"))
            env = {k: v for k, v in os.environ.items() if not k.startswith("QUOTA_")}
            env.update(HOME=d, TASK_GRAPH_QUOTA_DIR=d, QUOTA_NOW_FILE=os.path.join(d, "none.json"))
            out = subprocess.run([sys.executable, os.path.join(HERE, "quota-hook")], env=env, stdout=subprocess.PIPE,
                                 input=json.dumps({"hook_event_name": "UserPromptSubmit", "session_id": "s"}),
                                 universal_newlines=True).stdout
            self.assertIn("STAND_DOWN", json.loads(out)["hookSpecificOutput"]["additionalContext"])


class Seats(unittest.TestCase):
    """Seats from config.json and from a seats command, in place of any one person's notes."""

    def test_clean_and_merge(self):
        got = qc.clean_seats({"seats": [{"name": "a", "role": "coordinator", "pool": "claude", "effort": "high"},
                                        {"name": "b", "role": "boss", "pool": "nopool", "effort": "huge", "machine": "m"},
                                        {"role": "worker"}, "junk"]})
        self.assertEqual(got, [{"name": "a", "role": "coordinator", "pool": "claude", "effort": "high"},
                               {"name": "b", "role": "worker", "machine": "m"}])
        merged = qc.merge_seats(got, qc.clean_seats([{"name": "b", "effort": "low"}, {"name": "c"}]))
        self.assertEqual({s["name"]: s.get("effort") for s in merged}, {"a": "high", "b": "low", "c": None})

    def test_seats_command(self):
        cfg = {"seats": [{"name": "a", "role": "coordinator"}, {"name": "b", "effort": "high"}]}
        cmd = "echo '{\"seats\": [{\"name\": \"b\", \"effort\": \"low\", \"pool\": \"claude\"}]}'"
        seats = poller.load_seats(cfg, cmd, "/tmp")
        self.assertEqual({s["name"]: (s["role"], s.get("effort")) for s in seats},
                         {"a": ("coordinator", None), "b": ("worker", "low")})
        # A command that fails, or prints no JSON, leaves the config's seats.
        self.assertEqual(len(poller.load_seats(cfg, "exit 3", "/tmp")), 2)
        self.assertEqual(len(poller.load_seats(cfg, "echo nonsense", "/tmp")), 2)
        # The command sees the state directory.
        seen = []
        poller.load_seats({}, "x", "/some/dir", lambda c, t, i, env, sh: (seen.append(env["QUOTA_STATE_DIR"]), (0, "[]"))[1])
        self.assertEqual(seen, ["/some/dir"])

    def test_config_workers_and_coordinators(self):
        seats = qc.clean_seats([{"name": "lead", "role": "coordinator", "pool": "claude"},
                                {"name": "idle-w", "pool": "antigravity_gemini"}, {"name": "nopool"}])
        self.assertEqual(qc.workers_by_pool([{"tool": "claude", "name": "w1"}], seats),
                         {"claude": ["w1"], "antigravity_gemini": ["idle-w"]})

    def test_effort_and_model_wanted_by_a_seat(self):
        cfg = {"seats": [{"name": "w1", "effort": "high"}, {"name": "w2", "effort": "low", "model": "claude-fable-5-2"},
                         {"name": "w3"}]}
        rep = {"name": "m1", "reachable": True, "os": "Linux", "sessions": [
            {"machine": "m1", "tool": "claude", "name": n, "model": mo, "effort": e, "last_s": NOW}
            for n, mo, e in (("w1", "claude-opus-5-5", "medium"), ("w2", "claude-fable-5-2", "high"),
                             ("w3", "claude-sonnet-5-5", "high"))]}
        st = poller.build_status(dict(cfg, expected_model="opus"), [rep], [], [], {}, None, NOW)
        by = {s["name"]: s for s in st["sessions"]}
        self.assertEqual((by["w1"]["wants"], by["w1"]["effort_vs"]), ("high", -1))
        self.assertEqual((by["w2"]["wants"], by["w2"]["effort_vs"]), ("low", 1))
        self.assertNotIn("wants", by["w3"])
        self.assertIsNone(by["w2"]["flag"], "the seat's own model is the one expected of it")
        self.assertEqual(by["w3"]["flag"], "sonnet, not opus")
        md = poller.status_md(st)
        self.assertIn("| m1 | w1 | opus 5.5 | medium | high **BELOW** | 0 min ago |  |", md)
        self.assertIn("| m1 | w3 | sonnet 5.5 | high | - | 0 min ago | **sonnet, not opus** |", md)
        self.assertEqual([x["name"] for x in st["seats"]], ["w1", "w2", "w3"])


class Poll(unittest.TestCase):
    """A whole poll, its probes faked: the files in the state directory, the hooks, dry runs and the git option."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.d = self.tmp.name
        self._probe = poller.probe_machine
        now = qc.now_s()

        def fake(cfg, m, full=True):
            rep = {"name": m["name"], "reachable": True, "via": "local", "os": "Linux", "probe_s": 0.1,
                   "agy": "ok", "agents": {"claude": 1},
                   "sessions": [{"machine": m["name"], "tool": "claude", "name": "worker1", "model": "claude-opus-5-5",
                                 "effort": "high", "last_s": now}]}
            rs = [qc.reading("claude", "weekly", 60, now + 3 * 86400, now, m["name"], "statusline"),
                  qc.reading("antigravity_gemini", "five_hour", 90, now + 3 * H, now, m["name"], "agy")]
            return rep, rs, []
        poller.probe_machine = fake
        self.env = Env(TASK_GRAPH_QUOTA_DIR=None, QUOTA_CONFIG=None, HOME=self.d)
        self.env.__enter__()

    def tearDown(self):
        poller.probe_machine = self._probe
        self.env.__exit__()
        self.tmp.cleanup()

    def test_files_in_the_state_dir_and_hooks(self):
        sdir = os.path.join(self.d, "state")
        got = os.path.join(self.d, "hook.json")
        rc = poller.main(["--dir", sdir, "poll", "--no-task-graph",
                          "--after-poll", "cat > %s; echo $QUOTA_STATE_DIR > %s.dir" % (got, got)])
        self.assertEqual(rc, 0)
        for f in ("history.jsonl", "last.json", "status.json", "status.md"):
            self.assertTrue(os.path.exists(os.path.join(sdir, f)), f)
        hist = qc.read_history(os.path.join(sdir, "history.jsonl"))
        self.assertEqual(sorted(h["pool"] for h in hist), ["antigravity_gemini", "claude"])
        st = json.load(open(os.path.join(sdir, "last.json")))
        self.assertEqual(st["pools"]["claude"]["weekly"]["remaining_pct"], 60)
        self.assertEqual(st["policy"]["stand_down_minutes"], 10)
        self.assertEqual(st["switch_to"]["claude"][0], "antigravity_claude_gpt")
        self.assertEqual(json.load(open(got))["updated_at_s"], st["updated_at_s"])
        self.assertEqual(open(got + ".dir").read().strip(), sdir)

    def test_env_dir_config_file_and_reserve(self):
        sdir = os.path.join(self.d, "envdir")
        os.makedirs(sdir)
        json.dump({"seats": [{"name": "worker1", "pool": "claude"}], "policy": {"stand_down_minutes": 12}},
                  open(os.path.join(sdir, "config.json"), "w"))
        qc.save_settings(os.path.join(sdir, "settings.json"), {"pools": {"claude": {"worker_reserve_pct": 70}}})
        with Env(TASK_GRAPH_QUOTA_DIR=sdir):
            self.assertEqual(poller.main(["poll", "--no-task-graph"]), 0)
        st = json.load(open(os.path.join(sdir, "status.json")))
        self.assertEqual(st["policy"]["stand_down_minutes"], 12)
        self.assertIn(("STAND_DOWN", "worker1"), [(x["action"], x["target"]) for x in st["directives"]])
        self.assertFalse(os.path.exists(os.path.join(self.d, ".local")), "nothing in the default directory")

    def test_a_named_config_must_exist(self):
        with self.assertRaises(SystemExit):
            poller.main(["--dir", self.d, "--config", os.path.join(self.d, "missing.json"), "poll", "--dry-run"])

    def test_dry_run_writes_nothing(self):
        sdir = os.path.join(self.d, "dry")
        self.assertEqual(poller.main(["--dir", sdir, "poll", "--dry-run", "--after-poll", "touch %s/x" % self.d]), 0)
        self.assertFalse(os.path.exists(sdir))
        self.assertFalse(os.path.exists(os.path.join(self.d, "x")))

    def test_git_repo_commits_on_a_change_only(self):
        genv = Env(GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com", GIT_COMMITTER_NAME="t",
                   GIT_COMMITTER_EMAIL="t@example.com", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        genv.__enter__()
        try:
            bare, clone = os.path.join(self.d, "bare.git"), os.path.join(self.d, "clone")
            subprocess.run(["git", "init", "-q", "--bare", bare], check=True)
            subprocess.run(["git", "clone", "-q", bare, clone], check=True, stderr=subprocess.DEVNULL)
            with open(os.path.join(clone, "README"), "w") as f:
                f.write("x\n")
            subprocess.run(["git", "-C", clone, "add", "README"], check=True)
            subprocess.run(["git", "-C", clone, "commit", "-q", "-m", "init"], check=True)
            subprocess.run(["git", "-C", clone, "push", "-q", "origin", "HEAD"], check=True)
            with open(os.path.join(clone, "stray"), "w") as f:
                f.write("not mine\n")
            args = ["--dir", os.path.join(self.d, "s"), "poll", "--no-task-graph", "--git-repo", clone,
                    "--git-subdir", "quota"]
            self.assertEqual(poller.main(args), 0)
            count = lambda: int(subprocess.run(["git", "-C", bare, "rev-list", "--count", "HEAD"],  # noqa: E731
                                               stdout=subprocess.PIPE, universal_newlines=True).stdout)
            self.assertEqual(count(), 2)
            files = subprocess.run(["git", "-C", bare, "show", "--name-only", "--format=", "HEAD"],
                                   stdout=subprocess.PIPE, universal_newlines=True).stdout.split()
            self.assertEqual(sorted(files), ["quota/status.json", "quota/status.md"])
            self.assertEqual(poller.main(args), 0)
            self.assertEqual(count(), 2, "nothing meaningful changed")
        finally:
            genv.__exit__()


if __name__ == "__main__":
    unittest.main()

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

    def test_the_second_accounts_section_is_its_own(self):
        s = poller.sections("@@claude\n\n@@claude_company\n{\"a\":2}\n@@end\n")
        self.assertEqual((s["claude"], s["claude_company"]), ("", '{"a":2}'))

    def test_a_status_line_of_the_past_is_dropped(self):
        def one(left, at, source="statusline", resets=9000):
            return qc.reading("claude_company", "five_hour", left, resets, at, "m", source)
        past = [one(94, 1000, "usage"), one(84, 1100)]
        for r, stays in ((one(84, 1200), True), (one(85, 1200), True), (one(80, 1200), True),
                         (one(94, 1200), False),                    # an idle session's, drawn again
                         (one(3, 1200, resets=5000), False),        # of the window before
                         (one(100, 1200, resets=27000), True),      # of the next one
                         (one(100, 1200, "usage"), True)):          # a refill, told by the service
            self.assertEqual(qc.drop_outdated([r], past), [r] if stays else [], r)

    def test_sections(self):
        s = poller.sections("junk\n@@os\nLinux\n@@claude\n{\"a\":1}\n@@agy\nNO_AGY\n@@end\n")
        self.assertEqual(s["os"], "Linux")
        self.assertEqual(s["agy"], "NO_AGY")
        self.assertIn("end", s)


class ClaudeUsage(unittest.TestCase):
    NOW = 1798085800    # 2026-12-24 04:16 UTC, 23 Dec 21:16 in Boise
    TEXT = ("You are currently using your subscription to power your Claude Code usage\n\n"
            "Current session: 12% used \u00b7 resets 9:30pm (America/Boise)\n"
            "Current week (all models): 49% used \u00b7 day 3 of 7 \u00b7 resets Dec 28, 9am (America/Boise)\n"
            "Current week (Fable): 67% used \u00b7 resets Dec 28, 9am (America/Boise)\n\nLast 24h\n  98%  Review\n")

    def test_reads_each_limit_with_its_reset(self):
        got = {r["window"]: (r["remaining_pct"], r["resets_at"]) for r in qc.usage_readings(self.TEXT, "h", self.NOW)}
        self.assertEqual(got, {"five_hour": (88.0, 1798086600), "weekly": (51.0, 1798473600),
                               "weekly_fable": (33.0, 1798473600)})

    def test_a_reset_past_the_new_year_or_unreadable(self):
        self.assertEqual(qc.iso(qc.usage_reset("Jan 2, 9am (America/Boise)", self.NOW)), "2027-01-02T16:00:00Z")
        self.assertEqual(qc.iso(qc.usage_reset("Jan 4, 2027, 9am (America/Boise)", self.NOW)), "2027-01-04T16:00:00Z")
        self.assertEqual(qc.iso(qc.usage_reset("Jan 4, 2027 at 9:30am (America/Boise)", self.NOW)), "2027-01-04T16:30:00Z")
        self.assertIsNone(qc.usage_reset("soon", self.NOW))
        self.assertIsNone(qc.usage_reset("Dec 28, 9am (Nowhere/Land)", self.NOW))

    def test_an_empty_fable_limit_is_shown_and_does_not_stop_the_pool(self):
        rs = qc.usage_readings(self.TEXT.replace("67%", "100%"), "h", self.NOW)
        st = poller.build_status({}, [], rs, [], {}, None, self.NOW)
        self.assertEqual(st["pools"]["claude"]["weekly_fable"]["remaining_pct"], 0.0)
        self.assertEqual(st["pools"]["claude"]["state"], "OK")
        self.assertEqual(st["directives"], [])
        self.assertIn("limit of fable alone: **0.00% left**", poller.status_md(st))

    def test_a_models_week_has_the_three_burn_rates(self):
        hist = [r("claude", "weekly_fable", 10 + 2 * m / 60.0, 3 * 86400, age=m * 60) for m in range(180, 0, -10)]
        p = qc.judge_pool("claude", {"weekly_fable": r("claude", "weekly_fable", 10, 3 * 86400)}, [], None, NOW, P, hist)
        self.assertEqual([(e["minutes"], e["rate_pct_per_hour"]) for e in p["weekly_fable"]["rates"]],
                         [(30, 2.0), (60, 2.0), (180, 2.0)])

    def test_runs_when_due_and_keeps_the_last_when_it_fails(self):
        calls = []

        def ok(cmd, **kw):
            calls.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, self.TEXT, "")

        def bad(cmd, **kw):
            calls.append(cmd)
            return subprocess.CompletedProcess(cmd, 1, "", "not signed in")
        with tempfile.TemporaryDirectory() as d:
            cfg = {"claude_refresh_minutes": 10}
            self.assertEqual(poller.claude_usage({}, d, ok, self.NOW), [])
            first = poller.claude_usage(cfg, d, ok, self.NOW)
            self.assertEqual(len(first), 3)
            self.assertEqual(poller.claude_usage(cfg, d, ok, self.NOW + 120), first)
            self.assertEqual(len(calls), 1)
            self.assertEqual(poller.claude_usage(cfg, d, bad, self.NOW + 700), first)
            self.assertEqual(len(calls), 2)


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
        ds = qc.directives(pools, prev, NOW, P)
        # No hand-over and no WAIT: the coordinators move the work.
        self.assertEqual([(d["action"], d["pool"]) for d in ds],
                         [("STAND_DOWN", "claude"), ("STAND_UP", "antigravity_gemini")])
        # The STAND_UP is carried for the hold, then dropped.
        prev2 = {"antigravity_gemini": {"state": "OK", "stand_up_since": NOW - 10 * 60}}
        pools2 = json.loads(json.dumps(pools))
        self.assertTrue(any(d["action"] == "STAND_UP" for d in qc.directives(pools2, prev2, NOW, P)))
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

    def test_agy_conversation_listed_twice_keeps_its_model(self):
        # agy lists a conversation in two summary databases, its generations ( the model ) in one only.
        text = "\n".join([
            'S {"tool": "agy", "name": "c1", "model": "gemini-4-carbon", "effort": "high", "last_s": 100, "id": "d6"}',
            'S {"tool": "agy", "name": "c1", "model": "?", "effort": null, "last_s": 170, "id": "d6"}'])
        ss = qc.parse_sessions(text, "m")
        self.assertEqual((ss[0]["model"], ss[0]["effort"], ss[0]["last_s"]), ("gemini-4-carbon", "high", 170))
        ss = qc.parse_sessions("\n".join(reversed(text.splitlines())), "m")
        self.assertEqual((ss[0]["model"], ss[0]["last_s"]), ("gemini-4-carbon", 170), "in either order")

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

    def test_the_reader_reads_the_context_of_a_transcript(self):
        def reply(n, **more):
            return dict({"type": "assistant", "message": {"model": "claude-opus-5-5", "usage": {
                "input_tokens": 2, "cache_read_input_tokens": n, "cache_creation_input_tokens": 100, "output_tokens": 8}}}, **more)
        boundary = {"type": "system", "subtype": "compact_boundary", "compactMetadata": {"preTokens": 9, "postTokens": 170}}
        synthetic = {"type": "assistant", "message": {"model": "<synthetic>", "usage": {"input_tokens": 0}}}
        cases = {"last": ([reply(500), reply(700), reply(3, isSidechain=True), synthetic], 810),
                 "compacted": ([reply(700), boundary], 170), "after": ([reply(700), boundary, reply(200)], 310),
                 "none": ([{"type": "assistant", "message": {"model": "claude-opus-5-5"}}], None)}
        with tempfile.TemporaryDirectory() as home:
            d = os.path.join(home, ".claude", "projects", "-x-proj")
            os.makedirs(d)
            for name, (entries, _) in cases.items():
                with open(os.path.join(d, name + ".jsonl"), "w") as f:
                    for e in [{"type": "custom-title", "customTitle": name}] + entries:
                        f.write(json.dumps(e, separators=(",", ":")) + "\n")
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True,
                                 env=dict(os.environ, HOME=home, USERPROFILE=home),
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
            self.assertEqual({s["name"]: s["context"] for s in qc.parse_sessions(out, "m")},
                             {name: want for name, (_, want) in cases.items()})

    def test_the_record_of_compactions(self):
        t = int(time.time()) - 600
        iso = lambda s: time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(s))
        with tempfile.TemporaryDirectory() as home:
            d = os.path.join(home, ".claude", "projects", "-x-proj")
            os.makedirs(d)
            cut = lambda s, pre: {"type": "system", "subtype": "compact_boundary", "timestamp": iso(s),
                                  "compactMetadata": {"trigger": "auto", "preTokens": pre, "postTokens": 20000}}
            with open(os.path.join(d, "abcdefgh-1.jsonl"), "w") as f:
                for e in ({"type": "custom-title", "customTitle": "seat"}, cut(t - 9 * 3600, 1), cut(t, 370000),
                          {"type": "assistant", "timestamp": iso(t + 9), "message": {"model": "claude-opus-5-6", "usage": {"input_tokens": 90000}}}):
                    f.write(json.dumps(e, separators=(",", ":")) + "\n")
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, env=dict(os.environ, HOME=home, USERPROFILE=home),
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
            found = [dict(k, machine="m") for k in qc.parse_usage(out, "K")]
            self.assertEqual([(k["name"], k["before"], k["after"], k["how"]) for k in found], [("seat", 370000, 20000, "auto")])
            path = os.path.join(home, "c.jsonl")
            seen = qc.parse_sessions(out, "m")
            first = qc.record_compactions(path, found, seen, t + 60)
            self.assertEqual((len(first), first[0]["peak"], first[0]["at"], first[0]["model"]), (1, 90000, t, "claude-opus-5-6"))
            # Found again at the next poll it is the same one; the peak goes with the session and does not fall.
            again = qc.record_compactions(path, found, [dict(seen[0], context=150000, last_s=t + 900)], t + 900)
            self.assertEqual([(r["peak"], r["last_s"]) for r in again], [(150000, t + 900)])
            # A second one of the same session: the first is closed.
            two = qc.record_compactions(path, [dict(found[0], key="z", at=iso(t + 1000))], [dict(seen[0], context=60000, last_s=t + 1100)], t + 1100)
            self.assertEqual([r["peak"] for r in two], [150000, 60000])
            self.assertEqual(qc.record_compactions(path, [], [], t, write=False), two)

    def test_the_reader_fits_a_windows_command_line(self):
        self.assertLess(len(qc.sessions_reader_command(30, "python")), 8000)  # cmd takes 8,191 characters

    def test_the_reader_tells_what_each_session_spent(self):
        at = int(time.time()) // 300 * 300 - 600
        def reply(mid, t, out, model="claude-opus-5-6", **usage):
            return {"type": "assistant", "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(t)),
                    "message": {"id": mid, "model": model, "usage": dict(usage, output_tokens=out)}}
        with tempfile.TemporaryDirectory() as home:
            d = os.path.join(home, ".claude", "projects", "-x-proj")
            os.makedirs(os.path.join(d, "abcdefgh-1", "subagents"))
            def write(name, entries):
                with open(os.path.join(d, name), "w") as f:
                    for e in entries:
                        f.write(json.dumps(e, separators=(",", ":")) + "\n")
            write("abcdefgh-1.jsonl", [
                {"type": "custom-title", "customTitle": "seat"},
                reply("old", at - 3 * 3600, 9000000),
                reply("a", at, 100000), reply("a", at + 1, 200000),  # one reply, written twice: the last counts
                reply("b", at + 301, 0, input_tokens=1000000, cache_read_input_tokens=10000000,
                      cache_creation_input_tokens=3000000, cache_creation={"ephemeral_1h_input_tokens": 1000000})])
            write(os.path.join("abcdefgh-1", "subagents", "agent-1.jsonl"), [reply("s", at, 1000000, "claude-fable-5-2")])
            # Quiet for an hour: no longer a session at work, but what it spent is still told.
            write("quiet.jsonl", [{"type": "custom-title", "customTitle": "quiet"}, reply("q", at - 3600, 200000)])
            os.utime(os.path.join(d, "quiet.jsonl"), (at - 3600, at - 3600))
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True,
                                 env=dict(os.environ, HOME=home, USERPROFILE=home),
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
        self.assertEqual([s["name"] for s in qc.parse_sessions(out, "m")], ["seat"])
        self.assertEqual({u["name"]: u["use"] for u in qc.parse_usage(out)},
                         {"seat": [[at, 0, 1.0], [at, 1, 5.0], [at + 300, 0, 6.5]], "quiet": [[at - 3600, 0, 1.0]]})

    def test_the_reader_reads_codex_chats(self):
        import sqlite3
        with tempfile.TemporaryDirectory() as home:
            os.makedirs(home + "/.codex")
            c = sqlite3.connect(home + "/.codex/state_5.sqlite")
            c.execute("create table threads ( id, rollout_path, name, cwd, model, reasoning_effort, archived, thread_source,"
                      " updated_at )")
            count = lambda n: {"type": "event_msg", "payload": {"type": "token_count", "info": {
                "last_token_usage": {"total_tokens": n}, "model_context_window": 258400}}}
            turn = {"type": "turn_context", "payload": {"model": "gpt-6.3-astra", "effort": "high"}}
            for i, (name, lines, arch, src) in enumerate((
                    ("astra1-x", [turn, count(100), count(240000),
                                  {"type": "compacted", "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())}, count(88933)], 0, "user"), (None, [], 0, "user"),
                    ("gone", [turn], 1, "user"), ("sub", [turn], 0, "subagent"))):
                p = "%s/r%d.jsonl" % (home, i)
                with open(p, "w") as f:
                    f.write("".join(json.dumps(x) + "\n" for x in lines))
                c.execute("insert into threads values ( ?, ?, ?, '/dv/tree', 'gpt-a', 'low', ?, ?, ? )",
                          ("id%d" % i, p, name, arch, src, i))
            c.commit()
            c.close()
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True,
                                 env=dict(os.environ, HOME=home, USERPROFILE=home),
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
            got = {s["name"]: (s["tool"], s["model"], s["effort"], s["context"], s["context_limit"])
                   for s in qc.parse_sessions(out, "m")}
            self.assertEqual(got, {"astra1-x": ("codex", "gpt-6.3-astra", "high", 88933, 258400),
                                   "tree": ("codex", "gpt-a", "low", None, None)})
            self.assertEqual([(k["name"], k["before"], k["after"]) for k in qc.parse_usage(out, "K")], [("astra1-x", 240000, 88933)])
            self.assertEqual(qc.session_pool({"tool": "codex", "model": "gpt-a"}), "codex")

    def test_codex_limits(self):
        week = lambda used: {"usedPercent": used, "windowDurationMins": 10080, "resetsAt": NOW + 86400}
        got = qc.codex_readings({"rateLimitsByLimitId": {
            "codex": {"primary": {"usedPercent": 40, "windowDurationMins": 300, "resetsAt": NOW + 60}, "secondary": week(7)},
            "codex_astra": {"limitName": "GPT-6.3 Astra", "primary": week(50), "secondary": None}}}, "h", NOW)
        self.assertEqual({r["window"]: r["remaining_pct"] for r in got},
                         {"five_hour": 60.0, "weekly": 93.0, "weekly_gpt_6_3_astra": 50.0})
        self.assertEqual([r["window"] for r in qc.codex_readings({"rateLimits": {"primary": week(0)}}, "h", NOW)], ["weekly"])
        self.assertEqual(qc.codex_readings({}, "h", NOW), [])

    def test_a_second_claude_account_is_a_pool_of_its_own(self):
        with tempfile.TemporaryDirectory() as home:
            now = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())
            for folder, seat in ((".claude", "one"), (".claude-company", "two")):
                d = os.path.join(home, folder, "projects", "p")
                os.makedirs(d)
                with open(os.path.join(d, seat * 4 + ".jsonl"), "w") as f:
                    f.write(json.dumps({"type": "custom-title", "customTitle": seat}, separators=(",", ":")) + "\n")
                    f.write(json.dumps({"type": "assistant", "timestamp": now, "uuid": seat, "effort": "low", "message": {
                        "id": seat, "model": "claude-opus-5-6", "usage": {"input_tokens": 9, "output_tokens": 1}}},
                        separators=(",", ":")) + "\n")
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, stdout=subprocess.PIPE,
                                 universal_newlines=True, env=dict(os.environ, HOME=home, USERPROFILE=home)).stdout
            pools = {s["name"]: qc.session_pool(s) for s in qc.parse_sessions(out, "m")}
            self.assertEqual(pools, {"one": "claude", "two": "claude_company"})
            # Its tokens stay out of what the first account's week is measured by.
            self.assertEqual([u["name"] for u in qc.parse_usage(out)], ["one"])
        r = qc.usage_readings("Current week (all models): 3% used\n", "m", 1000, "claude_company")
        self.assertEqual([(x["pool"], x["window"], x["remaining_pct"]) for x in r], [("claude_company", "weekly", 97.0)])

    def test_codex_usage_keeps_the_last_reading_when_it_fails(self):
        limits = {"rateLimits": {"primary": {"usedPercent": 10, "windowDurationMins": 10080, "resetsAt": NOW + 86400}}}

        def fails(exe):
            raise ValueError("signed out")
        with tempfile.TemporaryDirectory() as d:
            first = poller.codex_usage({}, d, lambda exe: limits, NOW)
            self.assertEqual(first[0]["remaining_pct"], 90.0)
            self.assertEqual(poller.codex_usage({}, d, fails, NOW + 120), first)
            self.assertEqual(poller.codex_usage({"codex_refresh_minutes": 0}, d, fails, NOW), [])

    def test_a_claude_sessions_limit_is_its_seats_then_its_machines(self):
        with tempfile.TemporaryDirectory() as home:
            os.makedirs(home + "/.claude/projects/p")
            os.makedirs(home + "/.cache/task-graph-mcp")
            for name, model in (("a", "claude-opus-5-6"), ("b", "claude-opus-5-6"), ("c", "claude-fable-5-2")):
                with open("%s/.claude/projects/p/%s.jsonl" % (home, name), "w") as f:
                    f.write('{"type":"assistant","message":{"model":"%s"},"customTitle":"%s"}\n' % (model, name))
            with open(home + "/.claude/settings.json", "w") as f:
                f.write('{"modelSettings":{"claude-opus-5-6":{"autoCompactWindow":550000}}}')
            with open(home + "/.cache/task-graph-mcp/context-b", "w") as f:
                f.write("800000\n")
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, stdout=subprocess.PIPE,
                                 env=dict(os.environ, HOME=home, USERPROFILE=home), universal_newlines=True).stdout
            self.assertEqual({s["name"]: qc.context_limit(s) for s in qc.parse_sessions(out, "m")},
                             {"a": 550000, "b": 800000, "c": 400000})

    def test_context_limit(self):
        opus = {"model": "claude-opus-5-5", "context": 854000}
        self.assertEqual(qc.context_limit(opus), 400000)
        self.assertEqual(qc.context_limit(opus, {"claude-opus-*": 500000}), 500000, "the config's goes first")
        self.assertEqual(qc.context_limit({"model": "gemini-4-neon", "context_limit": 512000}), 512000)
        self.assertIsNone(qc.context_limit({"model": "gemini-4-neon"}))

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
            used = ld(9, ld(10, vi(1 << 3) + vi(311928) + vi(4 << 3) + vi(512000)))
            d.execute("insert into gen_metadata values ( 0, ? )",
                      (ld(1, ld(9, ld(10, vi(1 << 3) + vi(700000)))),))       # compacted since: 700,000 -> 311,928
            d.execute("insert into gen_metadata values ( 2, ? )", (ld(1, used + ld(19, b"gemini-4-neon")),))
            d.commit(); d.close()
            env = dict(os.environ, HOME=home, USERPROFILE=home)
            out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, env=env,
                                 stdout=subprocess.PIPE, universal_newlines=True).stdout
            ss = qc.parse_sessions(out, "m")
            self.assertEqual([(s["tool"], s["name"], s["model"], s["effort"], s["cwd"]) for s in ss],
                             [("agy", "gem-w1", "gemini-4-neon", "high", "/x/proj")])
            self.assertEqual((ss[0]["context"], ss[0]["context_limit"]), (311928, 512000))
            self.assertEqual([(k["name"], k["key"], k["at"], k["before"], k["after"]) for k in qc.parse_usage(out, "K")],
                             [("gem-w1", 2, None, 700000, 311928)])
            self.assertIsNone(qc.model_flag(ss[0], self.ALLOWED))
            self.assertEqual(qc.model_short("gemini-4-neon"), "gemini-4-neon")
            # One which agy has closed for now, on a Mac: it cannot be opened to read ( here as its folder takes no new file ),
            # and its context stayed at an old 0% on the Workers page ( David, 2026-12-24 ).
            if os.name != "nt" and os.getuid():
                convs = os.path.join(base, "conversations")
                d = sqlite3.connect(os.path.join(convs, "abcd1234-0.db"))
                d.execute("pragma journal_mode = wal"); d.close()
                os.chmod(convs, 0o555)
                try:
                    with self.assertRaises(sqlite3.OperationalError):
                        sqlite3.connect("file:%s/abcd1234-0.db?mode=ro" % convs, uri=True).execute("select * from gen_metadata")
                    out = subprocess.run(qc.sessions_reader_command(30, sys.executable), shell=True, env=env,
                                         stdout=subprocess.PIPE, universal_newlines=True).stdout
                finally:
                    os.chmod(convs, 0o755)
                self.assertEqual(qc.parse_sessions(out, "m")[0]["context"], 311928)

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
    def test_a_stand_down_eases_only_after_three_milder_polls(self):
        # David, 2026-12-19: Antigravity's figure bounced 1.54, 0.55, 1.31 % - one low reading may stand down at
        # once, but easing back waits for three polls in a row.
        sd = {"state": "STAND_DOWN", "reason": "weekly: 0.55% left", "until": NOW + 3600, "forced": False}
        wd = {"state": "WIND_DOWN", "reason": "weekly: 1.31% left", "until": NOW + 3600, "forced": False}
        a = qc.hold_easing(wd, sd, NOW, 3)
        self.assertEqual((a["state"], a["easing"]), ("STAND_DOWN", 1))
        self.assertIn("1.31% left - held at STAND_DOWN: 1 of 3", a["reason"])
        b = qc.hold_easing(wd, a, NOW, 3)
        self.assertEqual((b["state"], b["easing"]), ("STAND_DOWN", 2))
        c = qc.hold_easing(wd, b, NOW, 3)
        self.assertEqual(c["state"], "WIND_DOWN")
        self.assertNotIn("easing", c)
        # A stricter poll resets the count; so does staying put.
        self.assertNotIn("easing", qc.hold_easing(sd, b, NOW, 3))
        # Stricter is at once.
        self.assertEqual(qc.hold_easing(sd, wd, NOW, 3)["state"], "STAND_DOWN")
        # The window that caused it has reset: ease at once.
        ok = {"state": "OK", "reason": "100.00% left", "until": None, "forced": False}
        self.assertEqual(qc.hold_easing(ok, dict(sd, until=NOW - 1), NOW, 3)["state"], "OK")
        # A manual override is never held.
        self.assertEqual(qc.hold_easing(dict(ok, forced=True), sd, NOW, 3)["state"], "OK")

    def test_statusline_writes_the_reading(self):
        with tempfile.TemporaryDirectory() as d:
            qn = os.path.join(d, "quota-now.json")
            inp = {"model": {"display_name": "Opus"}, "cwd": "/a/b",
                   "rate_limits": {"seven_day": {"used_percentage": 32, "resets_at": NOW}}}
            out = subprocess.run([sys.executable, os.path.join(HERE, "quota-statusline")], input=json.dumps(inp),
                                 env=dict(os.environ, QUOTA_NOW_FILE=qn, QUOTA_STATUS_FILE=os.path.join(d, "none.json")), stdout=subprocess.PIPE,
                                 universal_newlines=True).stdout
            self.assertIn("wk 68.00% left", out)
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

    def test_profiles_carry_every_machines_context(self):
        ss = [{"machine": "server1", "name": "a", "model": "m", "effort": "low", "context": 5, "context_limit": 10, "last_s": 2},
              {"machine": "other", "name": "b", "model": "m", "effort": "low", "context": 7, "context_limit": 10, "last_s": 3},
              {"machine": "other", "name": "a", "model": "x", "context": 1, "context_limit": 10, "last_s": 1}]
        got = {p["name"]: p for p in qc.task_graph_profiles(ss)["profiles"]}
        self.assertEqual(got["a"], {"name": "a", "model": "m", "effort": "low", "context_used": 5, "context_limit": 10,
                                    "context_at": 2000}, "the newest of two")
        self.assertEqual(got["b"], {"name": "b", "model": "m", "effort": "low", "context_used": 7, "context_limit": 10, "context_at": 3000})

    def test_profiles_of_every_machine_with_a_name(self):
        self.assertEqual(qc.task_graph_profiles(self.SESSIONS), {"profiles": [
            {"name": "gem1-proj", "model": "gemini-4-neon", "effort": "medium"},
            {"name": "worker2-proj", "model": "claude-opus-5-5", "effort": "high"}]})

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


class TaskGraphDirectives(unittest.TestCase):
    """The poll's directives into task-graph, and the hot switch of a worktree."""

    STOP = [{"target": "*", "pool": "antigravity_gemini", "action": "STAND_DOWN", "reason": "1%"}]

    def test_directives_payload_keeps_the_servers_fields(self):
        d = [{"target": "*", "pool": "claude", "action": "STAND_UP", "since": "x", "reason": "ok"}]
        self.assertEqual(qc.task_graph_directives(d), [{"target": "*", "pool": "claude", "action": "STAND_UP", "reason": "ok"}])

    def test_sync_sends_directives_even_with_no_profiles(self):
        calls = []

        def runner(cmd, timeout, stdin=None):
            calls.append(json.loads(stdin))
            return 0, '{"directives": {"ok": true, "changed": 2}}'
        cfg = {"ssh": {}, "machines": [{"name": "server1", "targets": ["x"], "task_graph": True}]}
        reports = [{"name": "server1", "reachable": True, "os": "Linux", "via": "local"}]
        got = poller.task_graph_sync(cfg, reports, [], runner, directives=self.STOP)
        self.assertEqual(got["server1"]["directives"]["changed"], 2)
        self.assertEqual(calls[0]["profiles"], [])
        self.assertNotIn("swap", calls[0])
        self.assertEqual([d["action"] for d in calls[0]["directives"]], ["STAND_DOWN"])
        # An empty list is sent too: the server clears what is gone.
        poller.task_graph_sync(cfg, reports, [], runner, directives=[])
        self.assertEqual(calls[1]["directives"], [])

    @unittest.skipIf(os.name == "nt", "the POSIX sender")
    def test_sender_syncs_against_a_server(self):
        import http.server
        import threading
        seen = []

        class H(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                seen.append((self.path, body))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps({"ok": True, "changed": 1} if "sync" in self.path else
                                            {"updated": []}).encode())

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
            spent = [{"session": "s", "name": "n", "use": [[300, 1, 0.5]]}]
            payload = {"profiles": [], "token_use": spent, "directives": qc.task_graph_directives(self.STOP)}
            out = subprocess.run(["sh", "-c", qc.task_graph_sender_command()], input=json.dumps(payload).encode(),
                                 stdout=subprocess.PIPE, env=env, timeout=20).stdout.decode()
        srv.shutdown()
        srv.server_close()
        got = json.loads(out)
        self.assertNotIn("error", got)
        self.assertEqual(got["directives"]["changed"], 1)
        self.assertEqual([p for p, b in seen], ["/api/workers/profiles", "/api/directives/sync"])
        self.assertEqual(seen[0][1]["token_use"], spent)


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
        d = qc.directives(self.pools(), {}, 0, qc.DEFAULT_POLICY, st, {"claude": ["worker1-x", "worker2-x"]})
        self.assertEqual([(x["action"], x["target"]) for x in d],
                         [("STAND_DOWN", "worker1-x"), ("STAND_DOWN", "worker2-x")])
        self.assertEqual(d[0]["until"], "2026-12-18T05:00:00Z")
        # Above the reserve: nothing.
        self.assertEqual(qc.directives(self.pools(claude_left=40), {}, 0, qc.DEFAULT_POLICY, st,
                                       {"claude": ["worker1-x"]}), [])

    def test_credits_set_the_default_stand_down_mark_and_0_is_none(self):
        r = lambda left: {"remaining_pct": left, "observed_at": 1000, "resets_at": 99999, "window": "weekly"}
        pol = lambda ps: qc.pool_policy(qc.DEFAULT_POLICY, qc.clean_settings({"pools": {"antigravity_gemini": ps}}),
                                        "antigravity_gemini")
        self.assertEqual(qc.judge_window(r(2), 1000, pol({}))[0], "STAND_DOWN")           # no credits: 2 %
        self.assertEqual(qc.judge_window(r(2), 1000, pol({"allow_credits": True}))[0], "OK")  # credits: 1 %
        self.assertEqual(qc.judge_window(r(1), 1000, pol({"allow_credits": True}))[0], "STAND_DOWN")
        # 0: no mark, the pool runs into its credits ( the time limit off, nothing stops it ).
        self.assertEqual(qc.judge_window(r(0), 1000, pol({"allow_credits": True, "stand_down_pct": 0,
                                                          "time_limit": False}))[0], "OK")
        self.assertEqual(qc.clean_settings({"pools": {"claude": {"allow_credits": "on", "time_limit": "off",
                                                                 "swap": True, "switch_to": "x"}}})["pools"],
                         {"claude": {"allow_credits": True, "time_limit": False}})

    def test_an_early_refill_starts_the_rate_anew(self):
        # Claude, 2026-12-25: 15 % to 100 %, the reset's time unchanged; its burn rates then showed 0.
        old = [r("claude", "weekly", 20 - m / 10.0, 80 * H, age=(100 - m) * 60) for m in range(0, 51, 10)]
        new = [r("claude", "weekly", 100 - m / 10.0, 80 * H, age=(40 - m) * 60) for m in range(0, 31, 10)]
        now = r("claude", "weekly", 96, 80 * H)
        rate, _ = qc.burn_rate(now, old + new, NOW, P)
        self.assertAlmostEqual(rate, 6, delta=0.3)
        for e in qc.shown_rates(now, old + new, NOW, P)[:2]:
            self.assertAlmostEqual(e["rate_pct_per_hour"], 6, delta=0.3)
        # Just refilled: no rate yet, not the average of a week which began before it.
        self.assertIsNone(qc.burn_rate(r("claude", "weekly", 100, 80 * H), old, NOW, P)[0])

    def test_time_limit_off_ignores_the_burn_rate(self):
        hist = [r("antigravity_gemini", "weekly", 3 + 30 * m / 60.0, 3 * H, age=m * 60) for m in (45, 30, 15)]
        now = r("antigravity_gemini", "weekly", 3, 3 * H)
        on = qc.pool_policy(P, {}, "antigravity_gemini")
        self.assertEqual(qc.judge_window(now, NOW, on, hist)[0], "STAND_DOWN")
        off = qc.pool_policy(P, qc.clean_settings({"pools": {"antigravity_gemini": {"time_limit": False}}}),
                             "antigravity_gemini")
        st, _, facts = qc.judge_window(now, NOW, off, hist)
        self.assertEqual(st, "OK")
        # When it runs out is still told ( the Quota page's Empties was a dash; David, 2026-12-24 ).
        self.assertAlmostEqual(facts["empties_at"], NOW + 6 * 60, delta=60)
        self.assertFalse(facts["lasts_to_reset"])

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
        self.assertEqual(st["policy"]["stand_down_pct_no_credits"], 2)
        self.assertNotIn("switch_to", st)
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

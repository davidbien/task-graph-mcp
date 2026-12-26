#!/usr/bin/env python3
"""Tests tools/tg-cpus against a real server of this tree, on its own database and port. Linux; standard library only.

Run: cargo build && python3 tools/test_tg_cpus.py     ( TASK_GRAPH_BIN: another binary )
"""
import json
import os
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
TOOL = os.path.join(HERE, "tg-cpus")
BIN = os.environ.get("TASK_GRAPH_BIN") or os.path.abspath(os.path.join(HERE, "..", "target", "debug", "task-graph-mcp"))
TOKEN = "cpus-test-token"
CPUS = sorted(os.sched_getaffinity(0))


def until(what, f, secs=15):
    end = time.monotonic() + secs
    while time.monotonic() < end:
        v = f()
        if v:
            return v
        time.sleep(0.05)
    raise AssertionError("not within %d s: %s" % (secs, what))


def alive(pid):
    try:
        with open("/proc/%d/stat" % pid) as f:
            return f.read().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


class TgCpus(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory(prefix="tg-cpus-test-")
        self.home = self.dir.name
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.url = "http://127.0.0.1:%d" % self.port
        self.server = None
        self.kids = []
        self.start_server()
        self.mcp("register_machine", name="box")
        self.mcp("connect", worker_id="a-t")
        self.mcp("connect", worker_id="b-t")
        # Four CPUs of this machine: two "performance cores" of one thread, two "efficiency" CPUs.
        self.p, self.e = CPUS[:2], CPUS[2:4]
        self.api("/api/cpus/layout", {"machine": "box", "p_cores": [[c] for c in self.p], "e_cpus": self.e,
                                      "can_pin": True})

    def tearDown(self):
        for k in self.kids:
            if k.poll() is None:
                k.kill()
            k.wait()
        self.stop_server()
        self.dir.cleanup()

    def env(self, **extra):
        e = {k: v for k, v in os.environ.items() if not k.startswith(("TG_", "TASK_GRAPH", "TMUX", "CTEST_", "CMAKE_"))}
        e.update(HOME=self.home, XDG_STATE_HOME=self.home + "/state", TASK_GRAPH_URL=self.url, TASK_GRAPH_TOKEN=TOKEN,
                 TG_MACHINE="box", TG_CPUS_POLL_S="0.3", TG_CPUS_WAIT_POLL_S="0.1", TG_CPUS_REACH_S="1",
                 TG_CPUS_SWEEP_ONLY="")
        e.update(extra)
        return e

    def start_server(self):
        env = self.env()
        env.pop("TASK_GRAPH_URL")
        self.log = open(self.home + "/server.log", "a")
        self.server = subprocess.Popen([BIN, "-d", self.home + "/tasks.db", "--http", "127.0.0.1:%d" % self.port], cwd=self.home, env=env, stdin=subprocess.DEVNULL,
                                       stdout=self.log, stderr=self.log)

        def up():
            if self.server.poll() is not None:
                raise AssertionError(open(self.home + "/server.log").read()[-2000:])
            try:
                return self.api("/api/cpus") is not None
            except OSError:
                return False
        until("the server is up", up)

    def stop_server(self):
        if self.server:
            self.server.kill()
            self.server.wait()
            self.log.close()
            self.server = None

    def http(self, path, body=None, headers=None):
        req = urllib.request.Request(self.url + path, data=None if body is None else json.dumps(body).encode(),
                                     headers={"Content-Type": "application/json", "Authorization": "Bearer " + TOKEN,
                                              **(headers or {})})
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.read().decode(), r.headers

    def api(self, path, body=None):
        return json.loads(self.http(path, body)[0])

    def mcp(self, tool, **args):
        h = {"Accept": "application/json, text/event-stream"}
        if not getattr(self, "session", None):
            _, hd = self.http("/mcp", {"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}, h)
            self.session = hd.get("Mcp-Session-Id") or "none"
            self.http("/mcp", {"jsonrpc": "2.0", "method": "notifications/initialized"},
                      dict(h, **{"Mcp-Session-Id": self.session}))
        text, _ = self.http("/mcp", {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                     "params": {"name": tool, "arguments": args}},
                            dict(h, **{"Mcp-Session-Id": self.session}))
        self.assertNotIn('"isError":true', text)
        return text

    def tool(self, *args, seat="a-t", **env):
        k = subprocess.Popen([sys.executable, TOOL, *args], env=self.env(TG_SEAT=seat, **env), cwd=self.home,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.kids.append(k)
        return k

    def done(self, k):
        out, err = k.communicate(timeout=30)
        return k.returncode, out, err

    def rows(self):
        return self.api("/api/cpus")["reservations"]

    def file(self, name):
        def read():
            try:
                with open(os.path.join(self.home, name)) as f:
                    return f.read().strip()
            except OSError:
                return ""
        return until(name + " written", read)

    def sleeper(self, name="pids"):
        """A command that writes its pid and a grandchild's, then sleeps."""
        return ["--", "sh", "-c", "sleep 60 & echo $$ $! > %s.t; mv %s.t %s; wait" % (name, name, name)]

    # ---- what the command gets

    def test_runs_pinned_with_the_count_filled_in_and_releases(self):
        rc, out, err = self.done(self.tool(
            "run", "--min", "1", "--max", "3", "--", sys.executable, "-c",
            "import os,sys; print(sorted(os.sched_getaffinity(0)), sys.argv[1], os.environ['CTEST_PARALLEL_LEVEL'],"
            " os.nice(0)); sys.exit(7)", "{n}"))
        want = sorted(self.e + self.p[1:])
        self.assertEqual((rc, out.strip()), (7, "%s 3 3 19" % want), err)
        self.assertEqual(self.rows(), [])

    def test_the_heat_is_read(self):
        import importlib.machinery
        import importlib.util
        ld = importlib.machinery.SourceFileLoader("tg_cpus_heat", TOOL)
        t = importlib.util.module_from_spec(importlib.util.spec_from_loader("tg_cpus_heat", ld))
        sys.dont_write_bytecode = True
        ld.exec_module(t)
        head = '"(PDH-CSV 4.0)","\\\\BOX\\Thermal Zone Information(z)\\High Precision Temperature","\\\\BOX\\Thermal Zone Information(z)\\% Passive Limit"'
        csv = lambda k, lim: "\n%s\n\"12/25/2026 01:24:53.072\",\"%s\",\"%s\"\nExiting, please wait...\n" % (head, k, lim)
        self.assertEqual(t.thermal_zones(csv("3431.5", "100.0")), {"temp_c": 70.0, "heat_limit": 100})   # the NucBox
        self.assertEqual(t.thermal_zones(csv("3631.5", "60.0")), {"temp_c": 90.0, "heat_limit": 60})
        self.assertEqual(t.thermal_zones(csv("2900.0", "100.0")), {})      # no sensor: a fixed figure
        self.assertEqual(t.thermal_zones("Error: No valid counters.\n"), {})
        self.assertEqual(t.sensor_heat('{"Core (Tctl/Tdie)":71.31,"CCD1 (Tdie)":69.5}\r\n'), {"temp_c": 71.3})   # the cabin PC
        self.assertEqual(t.sensor_heat('{"Core Max":60.0,"Core #1 Distance to TjMax":40.0,"CPU Package":0.0}'), {"temp_c": 60.0})
        self.assertEqual(t.sensor_heat("{}"), {})      # not elevated
        self.assertEqual(t.sensor_heat("Add-Type : refused"), {})
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(d + "/hwmon3")
            for f, v in (("name", "coretemp"), ("temp1_input", "70000"), ("temp2_input", "73500")):
                with open("%s/hwmon3/%s" % (d, f), "w") as o:
                    o.write(v + "\n")
            self.assertEqual(t.heat(d), {"temp_c": 73.5})
            self.assertEqual(t.throttled(d), {})           # not told: not Intel
            for cpu, ms in ("cpu0", "40"), ("cpu1", "70"):
                os.makedirs(os.path.join(d, cpu, "thermal_throttle"))
                with open(os.path.join(d, cpu, "thermal_throttle", "package_throttle_total_time_ms"), "w") as f:
                    f.write(ms + "\n")
            self.assertEqual(t.throttled(d), {"throttled_ms": 70})

    def test_a_run_tells_the_machines_stats(self):
        def row():
            with sqlite3.connect(self.home + "/tasks.db") as c:
                return c.execute("SELECT machine, stats FROM machine_stats").fetchone()
        self.assertIsNone(row())
        self.tool("run", "--min", "1", "--", "sleep", "20")
        machine, stats = until("the stats", row)
        stats = json.loads(stats)
        self.assertEqual(machine, "box")
        self.assertEqual(len(stats["load"]), 3)
        self.assertTrue(0 <= stats["cpu_percent"] <= 100)
        self.assertTrue(0 < stats["memory"]["available"] < stats["memory"]["total"])
        self.assertGreater(stats["uptime_s"], 0)
        self.assertTrue(all(0 <= d["free"] <= d["total"] for d in stats["disks"]))

    def test_a_second_run_waits_for_the_first(self):
        a = self.tool("run", "--min", "4", *self.sleeper())
        self.file("pids")
        b = self.tool("run", "--min", "1", "--", "true", seat="b-t")
        until("b waits", lambda: [r["status"] for r in self.rows()] == ["held", "waiting"])
        a.send_signal(signal.SIGTERM)
        self.assertEqual(self.done(b)[0], 0)
        self.assertEqual(self.done(a)[0], 128 + signal.SIGTERM)

    def test_wait_limit_gives_up_and_leaves_no_place_in_the_line(self):
        self.tool("run", "--min", "4", *self.sleeper())
        self.file("pids")
        self.assertEqual(self.done(self.tool("run", "--min", "1", "--wait", "0.5", "--", "true", seat="b-t"))[0], 75)
        self.assertEqual(len(self.rows()), 1)

    def test_a_run_inside_a_run_uses_what_is_held(self):
        rc, out, err = self.done(self.tool("run", "--min", "4", "--", sys.executable, TOOL, "run", "--min", "4", "--",
                                           "echo", "{n}"))
        self.assertEqual((rc, out.strip()), (0, "4"), err)

    def test_first_use_registers_the_machine(self):
        self.mcp("register_machine", name="fresh")
        rc, _, err = self.done(self.tool("run", "--min", "1", "--", "true", TG_MACHINE="fresh"))
        self.assertEqual(rc, 0, err)
        m = [m for m in self.api("/api/cpus")["machines"] if m["machine"] == "fresh"][0]
        self.assertTrue(m["p_cores"])

    def test_refusals_say_why(self):
        rc, _, err = self.done(self.tool("run", "--min", "9", "--", "true"))
        self.assertEqual(rc, 69)
        self.assertIn("4 CPUs", err)
        rc, _, err = self.done(self.tool("run", "--min", "1", "--", "true", seat="stranger"))
        self.assertEqual(rc, 69)
        self.assertIn("not connected", err)

    def test_a_job_that_is_no_seat_runs_under_its_own_name(self):
        k = self.tool("run", "--job", "nightly", "--min", "2", *self.sleeper(), seat="")
        pids = [int(x) for x in self.file("pids").split()]
        self.assertEqual([(r["worker_id"], r["job"]) for r in self.rows()], [("nightly", True)])
        self.assertIn("nightly ( job )", self.done(self.tool("list"))[1])
        k.kill()
        self.ends_clean(pids)
        rc, _, err = self.done(self.tool("run", "--job", "a-t", "--min", "1", "--", "true", seat=""))
        self.assertEqual(rc, 69)
        self.assertIn("not a seat's", err)

    # ---- the gaps: every way it can end

    def ends_clean(self, pids):
        until("the command and what it started are gone", lambda: not any(alive(p) for p in pids))
        until("nothing held", lambda: self.rows() == [])

    def test_each_signal_stops_the_whole_command_and_releases(self):
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            with self.subTest(sig=sig):
                name = "pids%d" % sig
                k = self.tool("run", "--min", "2", *self.sleeper(name))
                pids = [int(x) for x in self.file(name).split()]
                k.send_signal(sig)
                self.assertEqual(self.done(k)[0], 128 + sig)
                self.ends_clean(pids)

    def test_killed_outright_its_guard_stops_the_command_and_releases(self):
        k = self.tool("run", "--min", "2", *self.sleeper())
        pids = [int(x) for x in self.file("pids").split()]
        k.kill()
        self.ends_clean(pids)

    def test_killed_while_waiting_leaves_the_line(self):
        a = self.tool("run", "--min", "4", *self.sleeper())
        self.file("pids")
        b = self.tool("run", "--min", "1", "--", "true", seat="b-t")
        until("b waits", lambda: len(self.rows()) == 2)
        b.kill()
        until("b left", lambda: len(self.rows()) == 1)
        self.assertIsNone(a.poll())

    def test_a_command_that_cannot_start_releases(self):
        self.assertEqual(self.done(self.tool("run", "--min", "2", "--", "/no/such/thing"))[0], 127)
        self.assertEqual(self.rows(), [])

    def test_the_command_outlives_a_server_restart_and_its_cpus_stay_held(self):
        k = self.tool("run", "--min", "2", *self.sleeper())
        self.file("pids")
        before = self.rows()
        self.stop_server()
        time.sleep(1)
        self.assertIsNone(k.poll())
        self.session = None
        self.start_server()
        time.sleep(1)
        now = self.rows()
        self.assertEqual([(r["id"], r["status"], r["cpus"]) for r in now],
                         [(r["id"], "held", r["cpus"]) for r in before])
        k.send_signal(signal.SIGTERM)
        self.done(k)
        self.assertEqual(self.rows(), [])

    def test_no_server_at_the_start_is_said(self):
        self.stop_server()
        rc, _, err = self.done(self.tool("run", "--min", "1", "--", "true"))
        self.assertEqual(rc, 69)
        self.assertIn("cannot be reached", err)

    # ---- a command that hangs while another waits

    def sql(self, q, *args):
        c = sqlite3.connect(self.home + "/tasks.db", timeout=10)
        try:
            with c:
                return c.execute(q, args).fetchall()
        finally:
            c.close()

    def notices(self):
        return [r[0] for r in self.sql("SELECT details FROM worker_events WHERE event_type = 'notice' AND worker_id = 'a-t'")]

    def back(self, column, minutes):
        self.sql("UPDATE cpu_reservations SET %s = ? WHERE status = 'held' AND worker_id = 'a-t'" % column,
                 int(time.time() * 1000) - minutes * 60000)

    def test_an_idle_command_is_asked_about_may_answer_and_then_loses_its_cpus(self):
        a = self.tool("run", "--min", "4", *self.sleeper())
        self.file("pids")
        rid = self.rows()[0]["id"]
        until("seen idle", lambda: self.rows()[0].get("idle_since"))
        self.back("idle_since", 7)
        time.sleep(1)
        self.assertEqual(self.notices(), [], "no one waits")
        b = self.tool("run", "--min", "1", *self.sleeper("b"), seat="b-t")
        until("asked", self.notices)
        self.assertIn("tg-cpus keep %d" % rid, self.notices()[0])
        self.assertEqual(self.done(self.tool("keep", str(rid)))[0], 0)
        self.assertNotIn("asked_at", self.rows()[0])
        until("idle again", lambda: self.rows()[0].get("idle_since"))
        self.back("idle_since", 7)
        until("asked again", lambda: len(self.notices()) == 2)
        self.back("asked_at", 4)
        self.file("b")
        self.assertEqual([r["worker_id"] for r in self.rows()], ["b-t"])
        self.assertIn("taken back", self.notices()[-1])
        self.assertIsNone(a.poll(), "the command itself is left running")
        self.assertIsNone(b.poll())

    def test_a_busy_command_is_not_idle(self):
        self.tool("run", "--min", "1", "--", "sh", "-c", "echo x > up; while :; do :; done")
        self.file("up")
        time.sleep(1.5)
        self.assertNotIn("idle_since", self.rows()[0])

    # ---- background

    def test_background_holds_nothing_and_has_the_lowest_priority(self):
        a = self.tool("run", "--min", "4", *self.sleeper("a"))
        self.file("a")
        rc, out, err = self.done(self.tool(
            "run", "--kind", "background", "--job", "bg", "--", sys.executable, "-c",
            "import os,sys; print(os.sched_getscheduler(0) == os.SCHED_IDLE, sys.argv[1])", "{n}"))
        self.assertEqual((rc, out.strip()), (0, "True %d" % os.cpu_count()), err)
        self.assertIsNone(a.poll())

    def test_background_keeps_off_the_cores_of_a_timing_run(self):
        self.tool("run", "--kind", "background", "--job", "bg", *self.sleeper("bg"))
        pids = [int(x) for x in self.file("bg").split()]

        def on_timing_cores():
            return [bool(os.sched_getaffinity(p) & set(self.p)) for p in pids]
        self.assertEqual(on_timing_cores(), [True, True])
        t = self.tool("run", "--kind", "timing", "--min", "2", *self.sleeper("t"), seat="b-t")
        self.file("t")
        until("moved off", lambda: not any(on_timing_cores()))
        t.send_signal(signal.SIGTERM)
        self.done(t)
        until("back on", lambda: all(on_timing_cores()))

    def test_a_run_shares_what_a_holder_leaves_idle(self):
        self.tool("run", "--min", "4", *self.sleeper("a"), TG_CPUS_POLL_S="60")   # after its first, no real figures
        self.file("a")

        def told():
            with sqlite3.connect(self.home + "/tasks.db", timeout=10) as c:
                return c.execute("SELECT 1 FROM machine_stats").fetchone()
        until("the first stats", told)
        b = self.tool("run", "--min", "2", *self.sleeper("b"), seat="b-t")
        until("waiting", lambda: any(r["status"] == "waiting" for r in self.rows()))
        self.assertFalse(os.path.exists(self.home + "/b"))
        # As if the polls of the last two minutes had told of an idle holder on an idle machine.
        ago = json.dumps([[int(time.time() * 1000) - s * 1000, 1.0] for s in (100, 70, 40, 10)])
        with sqlite3.connect(self.home + "/tasks.db", timeout=10) as c:
            c.execute("UPDATE cpu_reservations SET recent_use = ? WHERE status = 'held'", (ago,))
            c.execute("UPDATE machine_stats SET recent_cpu = ?, stats = ?", (ago, json.dumps(
                {"memory": {"total": 100, "available": 90}})))
        self.file("b")
        got = {r["worker_id"]: r for r in self.rows()}
        self.assertEqual((got["b-t"]["status"], got["b-t"]["shared"], len(got["b-t"]["cpus"])), ("held", True, 2))
        self.assertEqual(sorted(got["a-t"]["cpus"]), sorted(self.p + self.e))
        self.assertIsNone(b.poll())

    # ---- timing

    def bystander(self):
        k = subprocess.Popen(["sleep", "60"], preexec_fn=lambda: os.sched_setaffinity(0, CPUS[:4]))
        self.kids.append(k)
        return k.pid

    def test_timing_moves_others_off_and_puts_them_back(self):
        by = self.bystander()
        k = self.tool("run", "--kind", "timing", "--min", "2", *self.sleeper(), TG_CPUS_SWEEP_ONLY=str(by))
        me = int(self.file("pids").split()[0])
        self.assertEqual(sorted(os.sched_getaffinity(me)), self.p)
        self.assertEqual(sorted(os.sched_getaffinity(by)), self.e)
        k.send_signal(signal.SIGTERM)
        self.done(k)
        self.assertEqual(sorted(os.sched_getaffinity(by)), CPUS[:4])

    def test_timing_killed_outright_still_puts_them_back(self):
        by = self.bystander()
        k = self.tool("run", "--kind", "timing", "--min", "2", *self.sleeper(), TG_CPUS_SWEEP_ONLY=str(by))
        pids = [int(x) for x in self.file("pids").split()]
        self.assertEqual(sorted(os.sched_getaffinity(by)), self.e)
        k.kill()
        self.ends_clean(pids)
        until("put back", lambda: sorted(os.sched_getaffinity(by)) == CPUS[:4])

    def test_a_build_pinned_to_the_same_cpus_is_not_taken_for_a_moved_one(self):
        by = self.bystander()
        t = self.tool("run", "--kind", "timing", "--min", "2", *self.sleeper("t"), TG_CPUS_SWEEP_ONLY=str(by))
        self.file("t")
        b = self.tool("run", "--min", "2", *self.sleeper("b"), seat="b-t")
        build = int(self.file("b").split()[0])
        self.assertEqual(sorted(os.sched_getaffinity(build)), self.e)
        t.send_signal(signal.SIGTERM)
        self.done(t)
        self.assertEqual(sorted(os.sched_getaffinity(by)), CPUS[:4])
        self.assertEqual(sorted(os.sched_getaffinity(build)), self.e, "the build keeps to its own")
        self.assertIsNone(b.poll())

    def test_the_next_run_puts_back_what_a_dead_guard_could_not(self):
        by = self.bystander()
        os.sched_setaffinity(by, self.e)
        folder = os.path.join(self.home, "state", "tg-cpus")
        os.makedirs(folder)
        with open(os.path.join(folder, "moved-1.json"), "w") as f:
            json.dump({"pid": 1, "start": -1, "cpus": self.p, "rows": {str(by): CPUS[:4]}}, f)
        self.assertEqual(self.done(self.tool("run", "--min", "1", "--", "true"))[0], 0)
        self.assertEqual(sorted(os.sched_getaffinity(by)), CPUS[:4])
        self.assertEqual(os.listdir(folder), [])


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""tg-agy-compact, run as agy runs it: one event on stdin, one JSON object on stdout. Events as agy 1.6.3 sent them."""
import json
import os
import subprocess
import sys
import unittest

TOOL = os.path.join(os.path.dirname(os.path.abspath(__file__)), "tg-agy-compact")


def run(event):
    text = event if isinstance(event, str) else json.dumps(event)
    r = subprocess.run([sys.executable, TOOL], input=text, capture_output=True, text=True, timeout=60)
    assert r.returncode == 0 and not r.stderr, r
    return json.loads(r.stdout)


class Stop(unittest.TestCase):
    END = {"hookEventName": "Stop", "lastUserInput": "/compact", "terminationReason": "TERMINAL_CUSTOM_HOOK",
           "continuationActive": False}

    def test_a_typed_compact_carries_on(self):
        out = run(self.END)
        self.assertEqual((sorted(out), out["decision"]), (["decision", "reason"], "continue"))
        self.assertIn("tg-wait", out["reason"])

    def test_every_other_end_is_let_be(self):
        for change in ({"continuationActive": True, "terminationReason": "NO_TOOL_CALL"},  # the woken turn's own end
                       {"terminationReason": "NO_TOOL_CALL"},       # a later turn, started by a background task
                       {"terminationReason": "USER_CANCELED"}, {"continuationActive": True},
                       {"lastUserInput": "say /compact"}, {"lastUserInput": "/compaction"}, {"lastUserInput": None}):
            self.assertEqual(run(dict(self.END, **change)), {}, change)

    def test_no_event_at_all(self):
        for text in ("", "nonsense", "[]"):
            self.assertEqual(run(text), {})


if __name__ == "__main__":
    unittest.main()

"""The dashboard's shared script ( src/dashboard/templates/responsive.js ), run by node on a small stand-in for a page."""
import json
import os
import shutil
import subprocess
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "src", "dashboard", "templates", "responsive.js")
CHAT = "01a2c895-20ae-7413-96e2-0778a2a30da2"
MAC = "codex://threads/%s?hostId=remote-control%%3Aenv_e_1" % CHAT
PHONE = "https://chatgpt.com/codex/open-app?codex_thread_id=" + CHAT
PAGE = r"""
const [script, userAgent, touch, hrefs] = JSON.parse(require("fs").readFileSync(0, "utf8"));
Object.defineProperty(globalThis, "navigator", { value: { userAgent, maxTouchPoints: touch }, configurable: true });
const link = h => ({ h, getAttribute() { return this.h; }, setAttribute(_, v) { this.h = v; } });
let links = hrefs.map(link), start, changed;
globalThis.window = globalThis;
globalThis.MutationObserver = class { constructor(f) { changed = f; } observe() {} };
globalThis.document = { body: {}, addEventListener: (_, f) => { start = f; },
    querySelectorAll: q => q === "table" ? [] : links.filter(a => a.h.startsWith("codex://threads/")) };
(0, eval)(script);
start();
const loaded = links.map(a => a.h);
links = hrefs.map(link);                      // htmx redraws the table with the server's links
changed([{ type: "childList" }]);
console.log(JSON.stringify([loaded, links.map(a => a.h)]));
"""


@unittest.skipUnless(shutil.which("node"), "no node here")
class ChatLinks(unittest.TestCase):
    def links(self, agent, touch, *hrefs):
        with open(SCRIPT, encoding="utf-8") as f:
            said = subprocess.run(["node", "-e", PAGE], input=json.dumps([f.read(), agent, touch, hrefs]),
                                  capture_output=True, text=True)
        self.assertEqual(said.returncode, 0, said.stderr)
        loaded, redrawn = json.loads(said.stdout)
        self.assertEqual(loaded, redrawn)
        return loaded

    def test_an_iphone_and_an_ipad_get_the_https_link(self):
        other = "https://claude.ai/code/session_1"
        for agent, touch in (("Mozilla/5.0 (iPhone; CPU iPhone OS 18_7 like Mac OS X)", 5),
                             ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", 5)):      # an iPad's Safari
            self.assertEqual(self.links(agent, touch, MAC, "codex://threads/" + CHAT, other), [PHONE, PHONE, other])

    def test_a_computer_keeps_the_apps_own_link(self):
        for agent in ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", "Mozilla/5.0 (X11; Linux x86_64)"):
            self.assertEqual(self.links(agent, 0, MAC), [MAC])


if __name__ == "__main__":
    unittest.main()

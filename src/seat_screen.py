# Run by remote_links::remote_seat on another machine, over ssh: python -c, nothing installed. Its one line of input is the request:
# {"all"} reads every session's screen, the links of Claude's and the state of agy's; {"agy"} only the last; {"seat"} reads the seat's screen, with "text" it types a line, with "put" it types and sends no Enter, with "key" it presses a key. Prints one JSON object and
# always exits 0, as the caller tries a second Python when the first is not there.
import json, os, re, subprocess, sys, time
Q = json.loads(sys.stdin.buffer.readline().decode("utf-8"))
os.environ["PATH"] += os.pathsep + "/opt/homebrew/bin" + os.pathsep + "/usr/local/bin"
def tmux(*a):
    try:
        r = subprocess.run(["tmux"] + list(a), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    except OSError:
        return None
    return r.stdout.decode("utf-8", "replace") if r.returncode == 0 else None
def agy():
    # Google holds about 10 of an account's Remote Control links open at once and refuses the others ( 429 ); agy says so only in
    # its log, and tries again every few seconds. Gives link id -> whether it is connected, for the sessions which run.
    states, home, now = {}, os.path.expanduser("~/.gemini/antigravity-cli/log"), time.time()
    moment = [time.strftime("%m%d %H:%M:%S", time.localtime(now - i)) for i in range(4)]
    for f in os.listdir(home) if os.path.isdir(home) else []:
        try:
            p = os.path.join(home, f)
            if not f.startswith("cli-") or now - os.stat(p).st_mtime > 600:
                continue
            with open(p, "rb") as h:
                h.seek(max(0, os.path.getsize(p) - 65536))
                t = h.read().decode("utf-8", "replace")
        except OSError:
            continue
        ids = re.findall(r"\[remote-control-([0-9a-f-]{36}[-\w]*)\]", t)
        if ids:
            up, down = t.rfind("Connection status: Connected"), t.rfind("] Reconnection attempt ")
            # A refused one is "Connected" for a fifth of a second first.
            just = down >= 0 and t[t.rfind("\n", 0, max(up, 0)) + 2:][:13] in moment
            states[ids[-1]] = down < 0 or (up > down and not just)
    return states
def answer():
    if Q.get("agy"):
        return {"agy": agy()}
    # Not by #{pane_id}: psmux calls the first pane of every session %1.
    fmt = "#{session_name}\t#{window_name}\t=#{session_name}:#{window_index}.#{pane_index}"
    rows = [l.split("\t") for l in (tmux("list-panes", "-a", "-F", fmt) or "").splitlines()]
    if Q.get("all"):
        first = {}
        for r in rows:
            if len(r) == 3 and r[1] != "helper":
                first.setdefault(r[0], r[2])
        # Claude Code keeps each account in a folder of its own.
        links, company, homes = {}, [], [os.path.expanduser(h) for h in ("~/.claude/sessions", "~/.claude-company/sessions")]
        for f in [os.path.join(h, f) for h in homes if os.path.isdir(h) for f in os.listdir(h)]:
            try:
                d = json.load(open(f, encoding="utf-8"))
                v = (d["updatedAt"], d["bridgeSessionId"] or "")
                links[d["name"]] = max(v, links.get(d["name"], v))
                if ".claude-company" in f:
                    company.append(v[1])
            except (OSError, ValueError, KeyError, TypeError):
                pass
        return {"agy": agy(), "links": {n: v[1] for n, v in links.items()}, "company": company, "screens": {s: tmux("capture-pane", "-p", "-J", "-t", p) or "" for s, p in first.items()}}
    rows = [r for r in rows if len(r) == 3 and r[0] == Q["seat"]]
    panes = [r[2] for r in rows if r[1] != "helper"]
    if not panes:
        return {"none": True}
    if Q.get("text"):
        if tmux("send-keys", "-t", panes[0], "-l", Q["text"]) is None:
            return {"ok": False}
        time.sleep(2 if len(Q["text"]) > 500 else 0.7)
        # Codex makes a long line into a "[Pasted Content]" box first, slowly on Windows, and drops an Enter before that.
        for _ in range(4):
            if tmux("send-keys", "-t", panes[0], "Enter") is None:
                return {"ok": False}
            if len(Q["text"]) <= 500:
                return {"ok": True}
            time.sleep(1)
            if "[Pasted Content" not in "".join((tmux("capture-pane", "-p", "-t", panes[0]) or "").rstrip().splitlines()[-6:]):
                return {"ok": True}
        return {"ok": False}
    if Q.get("put"):
        return {"ok": tmux("send-keys", "-t", panes[0], "-l", Q["put"]) is not None}
    if Q.get("key"):
        return {"ok": tmux("send-keys", "-t", panes[0], Q["key"]) is not None}
    text = tmux("capture-pane", "-p", "-J", "-S", "-400", "-t", panes[0])
    return {"none": True} if text is None else {"screen": text}
print(json.dumps(answer()))

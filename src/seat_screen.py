# Run by remote_links::remote_seat on another machine, over ssh: python -c, nothing installed. Its one line of input is the request:
# {"all"} reads every session's screen and the links of Claude's; {"seat"} reads the seat's screen, with "text" it types a line, with "key" it presses a key. Prints one JSON object and
# always exits 0, as the caller tries a second Python when the first is not there.
import json, os, subprocess, sys, time
Q = json.loads(sys.stdin.buffer.readline().decode("utf-8"))
os.environ["PATH"] += os.pathsep + "/opt/homebrew/bin" + os.pathsep + "/usr/local/bin"
def tmux(*a):
    try:
        r = subprocess.run(["tmux"] + list(a), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    except OSError:
        return None
    return r.stdout.decode("utf-8", "replace") if r.returncode == 0 else None
def answer():
    # Not by #{pane_id}: psmux calls the first pane of every session %1.
    fmt = "#{session_name}\t#{window_name}\t=#{session_name}:#{window_index}.#{pane_index}"
    rows = [l.split("\t") for l in (tmux("list-panes", "-a", "-F", fmt) or "").splitlines()]
    if Q.get("all"):
        first = {}
        for r in rows:
            if len(r) == 3 and r[1] != "helper":
                first.setdefault(r[0], r[2])
        links, home = {}, os.path.expanduser("~/.claude/sessions")
        for f in os.listdir(home) if os.path.isdir(home) else []:
            try:
                d = json.load(open(os.path.join(home, f), encoding="utf-8"))
                v = (d["updatedAt"], d["bridgeSessionId"] or "")
                links[d["name"]] = max(v, links.get(d["name"], v))
            except (OSError, ValueError, KeyError, TypeError):
                pass
        return {"links": {n: v[1] for n, v in links.items()}, "screens": {s: tmux("capture-pane", "-p", "-J", "-t", p) or "" for s, p in first.items()}}
    rows = [r for r in rows if len(r) == 3 and r[0] == Q["seat"]]
    panes = [r[2] for r in rows if r[1] != "helper"]
    if not panes or len(panes) == len(rows):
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
    if Q.get("key"):
        return {"ok": tmux("send-keys", "-t", panes[0], Q["key"]) is not None}
    text = tmux("capture-pane", "-p", "-J", "-S", "-400", "-t", panes[0])
    return {"none": True} if text is None else {"screen": text}
print(json.dumps(answer()))

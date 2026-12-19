---
trigger: always_on
description: Quota pools are shared by every machine on the account; a worker follows the quota directives its coordinator gives through task-graph.
---

# Quota

Antigravity's models draw on two pools of one Google account, each with a 5-hour and a weekly limit: **Gemini
Models** ( pool `antigravity_gemini` ) and **Claude and GPT models** ( pool `antigravity_claude_gpt` ). Every
machine's use comes out of the same pools. A quota poller watches them and tells the **coordinators**; a
coordinator decides what reaches its workers, and may pass a directive on or override it. A worker hears only what
its coordinator passes on: task-graph carries it on the worker's tool calls and `tg-wait` wakes.

- **Do not read quota numbers or `status.json` to decide for yourself.** Follow the directives you are given.
- **WIND_DOWN**: finish the step in hand, take no new large task, keep work committed.
- **STAND_DOWN**: commit the work ( partial work too ), write a handoff note ( what was done, what is next, the
  branch's state ), report on your task, and stop work - but keep `tg-wait` armed, so the next item wakes you.
- **STAND_UP**: work may resume.
- If a model refuses work for quota ( "Baseline model quota reached", or any quota or rate-limit error ), you cannot
  go on anyway: run `python3 /path/to/task-graph-mcp/quota/quota-signal exhausted <pool> --note "<the error>"`, tell
  your coordinator on your task, and stand down. Trust that error over any percentage.

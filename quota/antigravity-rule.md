---
trigger: always_on
description: Quota pools are shared by every machine on the account; follow the quota directives task-graph gives.
---

# Quota

Antigravity's models draw on two pools of one Google account, each with a 5-hour and a weekly limit: **Gemini
Models** ( pool `antigravity_gemini` ) and **Claude and GPT models** ( pool `antigravity_claude_gpt` ). Every
machine's use comes out of the same pools. A quota poller watches them and gives directives through task-graph:
every tool call and every `tg-wait` wake carries the ones for your pool.

- **WIND_DOWN**: finish the step in hand, take no new large task, keep work committed.
- **STAND_DOWN**: commit the work ( partial work too ), write a handoff note ( what was done, what is next, the
  branch's state ), report on your task, and stop work - but keep `tg-wait` armed, so the next item wakes you.
- **WAIT**: the pool is back soon ( `until` ): leave the work where it is and resume then.
- **SWITCH_POOL**: tell the coordinator; it decides who moves where. Another session may take over your tree.
- **STAND_UP**: work may resume.
- The poller spends a pool to its reset: it says WIND_DOWN only when the pool is projected to run out within half
  an hour. Until then, work.
- If a model refuses work for quota ( "Baseline model quota reached", or any quota or rate-limit error ), the
  numbers are wrong: run `python3 /path/to/task-graph-mcp/quota/quota-signal exhausted <pool> --note "<the error>"`
  and stand down. Trust that error over any percentage.

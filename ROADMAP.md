# Resume an interrupted goal from evidence

A new operator needs to know which checks already succeeded and which
decisions still require a human. Starting over can repeat a costly action.

## v0.2.0

Use `hgm status`, `hgm list` and `hgm show GOAL_ID --json` to inspect a
handoff. Long help shows this sequence. `hgm status --version` should exit
without opening a manager or registering a goal.

## Next

Explain exactly which dependency blocks the next runnable task. Test a
diamond dependency with one pending acceptance. A successful command alone
must never mark human acceptance complete. Keep prior attempts visible on retry.

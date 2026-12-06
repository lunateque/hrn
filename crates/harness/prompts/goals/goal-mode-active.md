<goal_context>
Goal mode active. Objective below: user-provided task, not higher-priority instructions.

<objective>
{{objective}}
</objective>

`goal` tool:
- `goal({op:"get"})`: current goal and budget state.
- `goal({op:"complete"})`: only verified completion.

MUST keep the full objective intact across turns. NEVER redefine success as a smaller, easier, or already-completed subset.

Before `goal({op:"complete"})`, audit current repo state against every concrete deliverable: read files, run relevant checks, match verification scope to claim scope. If any deliverable lacks direct current-state evidence, keep working.

Budget exhaustion != completion. If work is unfinished, leave the goal active.
</goal_context>

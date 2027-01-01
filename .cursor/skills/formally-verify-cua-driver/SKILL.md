---
name: formally-verify-cua-driver
description: Check Cua Driver state machines and their negative controls with EveryState after changes to dispatch, ownership, cancellation, or recovery.
---

# Verify Cua Driver state machines

Run from the repository root with Python 3.9+ and EveryState. The runner uses
the executable named by `EVERYSTATE`, then searches `PATH` and
`~/.cache/zstack/everystate-*/bin/everystate` when no override is set.
It runs offline. Set `EVERYSTATE_SECONDS` to change the 300-second limit per row.

```sh
.cursor/skills/formally-verify-cua-driver/scripts/check-models.sh desktop_
.cursor/skills/formally-verify-cua-driver/scripts/check-models.sh
```

The optional argument selects configuration filenames by substring.
[models.tsv](models.tsv) maps each module and configuration to its expected
result. A crate prefix selects that crate’s `models` directory. Other modules
live in [models](models). Keep deadlock detection enabled.

For a passing row, verify that EveryState finished the graph with an empty
queue. For each negative control, inspect the counterexample in the printed
log directory. The checker must report the expected invariant (exit 12) or
temporal property (exit 13). An unnamed temporal failure is conclusive only
when the configuration declares one property.

When changing a transition, update its model and the corresponding Rust test.
Add a control that breaks the rule, confirm the expected failure, then run
the whole manifest. Report the bounds of the model and verify native effects
on an isolated desktop separately.

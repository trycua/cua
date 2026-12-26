# Before/after Linux/KWin comparison

36 primary fresh-container trials: 18 per revision, exactly three per timeout/terminate/nofault × a/wxy cell. Identical primary dependency target, immutable image and Driver bytes; changed Hermes revision only, with documented invocation-selection seams. Runtime source setup does not equal full package acquisition or agent loop.

| Contract | Base | Head |
|---|---|---|
| Timeout after confirmed mutation | unknown, fresh read recovers | preserved |
| Termination after confirmed mutation | MCPError; next read fails | transport_outcome_unknown; next read succeeds |
| No-fault | successful response/read | preserved |
| Primary classification |12 PASS/6 FAIL|18 PASS|

72 primary physical mutation requests: initial plus separately labelled manual resubmission per trial. Zero automatic mutation replay observed. Manual submissions duplicate a→aa/wxy→wxywxy. B remains empty.

Eight additional one-off cases:4 PASS/2 FAIL/2 INCONCLUSIVE. Head read termination retries once; second loss propagates bounded error. Failed recreation loses structured mutation uncertainty, not replay safety. Baseline cannot reach that recovery branch; classify its test INCONCLUSIVE, not PASS.

Receiver timestamps separate field completion, suppression, caller return and0.4s settlement. In6/12 no-fault controls, full mutation occurred53–65ms after caller return. All fault trials wait for independently observed full mutation before suppression. No partial-prefix experiment or native receiver ACK is established.

Actual Driver route label is global_input even in controls. Transport requests retain target pid/window_id/foreground; recovery adds no untargeted mutation. This is not proof of global-input-free execution, universal fallback safety or strict recipient isolation. Key transitions here do not include cross-focus release switches.

See runtime/REPORT.md, raw per-run logs, runtime/ADDITIONAL_RESULTS.json and source-review/REPORT.md. Independent final review verified raw counts, timing, manifests and scope: GO for bounded improvement, HOLD unconditional patch acceptance. Final disposition recorded in HANDOFF.md.

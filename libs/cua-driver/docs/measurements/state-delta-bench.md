# state_delta bench evidence (not a claim of improvement)

Sonnet 5.5, background condition, Cua Driver Bench macOS harness in a Lume macOS 26.5.2 VM (6 CPU, 12 GB, 1920x1080),
arm `cc-cua-driver-main` (run_steps only). BEFORE is 0.73.3 from main (8c419c0c52). AFTER is this branch (3f8463f79b,
compact `state_delta`). BEFORE and AFTER runs were interleaved run by run with the same seeds. Spend $28.3 of a $30 cap.

Result: no improvement. Per-task tables, run ids and per-trial rows are in the PR discussion; the numbers, in short:

| task | cond | n | full-pass | turns | get_window_state | cost $ |
|---|---|---|---|---|---|---|
| CDB-G02 | before | 5 | 5/5 | 31.8 | 11.6 | 0.670 |
| CDB-G02 | after | 5 | 4/5 | 33.8 | 9.8 | 0.691 |
| CDB-G03 | before | 5 | 0/5 | 45.0 | 16.8 | 0.930 |
| CDB-G03 | after | 5 | 0/5 | 45.0 | 16.4 | 0.907 |
| CDB-G04 | before | 5 | 4/5 | 24.6 | 7.2 | 0.433 |
| CDB-G04 | after | 5 | 5/5 | 30.6 | 8.4 | 0.516 |
| IR-01 | before | 5 | 5/5 | 7.8 | 1.0 | 0.112 |
| IR-01 | after | 5 | 5/5 | 7.6 | 1.0 | 0.108 |

Paired by task and run (20 pairs): turns +1.95 (se 1.42), get_window_state -0.25 (se 1.49), cost +$0.019 (se 0.034).

Where the delta applied (AFTER, G03): 78 of 100 single actions carried a `state_delta`, and 40 of those 78 were still
followed by a `get_window_state` (BEFORE: 42 of 76 single actions followed by one). Models re-read regardless.
A skill appendix telling models to rely on the reply made it worse on G02 (39.0 turns, 15.6 get_window_state, $0.91).

Harness setup finding: with `--no-recorder` the runner never starts the window-placement daemon (the 0.34.0 app on
`/tmp/cdb-bench-cua-rec.sock`), so multi-app tasks fail with "window of app X did not appear" and the pointer park
fails with ParkFailed; the recorder's 3 s test fails on a static VM desktop. Starting that daemon without recording
(and uploading `fairness/` next to `src/`) runs G02-G04.

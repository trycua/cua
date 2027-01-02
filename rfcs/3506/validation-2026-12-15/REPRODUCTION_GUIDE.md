# Reproduction and limitations

## Verify the selected retained evidence (no desktop input)

From this directory run `PYTHONDONTWRITEBYTECODE=1 python3 verify.py`.
This rehashes published bytes, derives all runtime summaries from retained
wire/result/receiver records, checks exact coverage, source pytest outcomes,
settlement, binary pins, modifier events and provenance. It does not rerun the
historical desktop matrix or certify current upstream. The full original
manifest remains local; its hash anchors originals, not transformed copies.

## Runtime rerun : disposable sandbox only

`runtime/client.py`, `proxy.py`, `receiver.py`, `session.sh`, `analyze.py` preserve
the recorded harness source with whitespace/path sanitization. `runtime/run.py`
is **adapted reproduction tooling**, not exact retained launch bytes: adds
clean-source/pin and argument checks. Do not run it on a host desktop. It starts
only networkless disposable rootless Podman sessions, with an explicit mount
allowlist; no host display, D-Bus, credentials or input devices are mounted.

Acquire clean Hermes checkouts into `runtime/inputs/base` and `runtime/inputs/head`
at the exact base/head SHAs in README; acquire clean Cua helper source in
`runtime/inputs/cua` at `35a52b1cc816f6b4f227ada223587ea7f91a4c53`.
Acquire official Driver tag `cua-driver-v0.75.5-nightly.20261213.49066520022`;
archive SHA256 `0cf85490cb2f7f4471fc20c6d5996e6a958d0d483974303e73c68ebf3206a2d2`;
place binary at `runtime/inputs/cua-driver`, SHA256
`f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632`.
Prepare a separate runtime dependency target at `runtime/deps` matching retained
`versions.json` (Python 3.14.4, MCP 2.3.0, AnyIO 4.15.1), not the source-test venv.

The local immutable image ID is
`sha256:cc3ae74c8c4ee51050faf4842899bafee7533baf3ce64e83e97fb24843062b0d`.
Its availability on another machine is **not guaranteed**, and no portable
registry digest/image export is included. Consequently fresh runtime execution
is blocked until an equivalent independently qualified KWin 6.6.7 image exists;
rebuilding a similar image is not an exact reproduction claim. The launcher
fails rather than silently selecting a moving image tag. See runtime/REPORT.md
for lifecycle seams and retrospective helper-source verification.

With those prerequisites, from `runtime/`, one explicit new trial is
`python3 run.py head terminate a 1 fresh-review`; use a unique suffix. Repeat
three times for each base/head × timeout/terminate/nofault × a/wxy cell, never
overwriting evidence. Additional modes are `read-terminate`, `read-repeated`,
`recovery-failure`, `unrelated-error`. Manual resubmission is an intentional
second action and must remain separate from automatic replay counts.

## Source regressions : offline Bubblewrap

Five external test files, original pytest JSON/stdout/stderr and sanitized
recorded command arrays are retained under `source-review/`. Host path
`<LOCAL_PATH>` placeholders in those historical commands are intentionally
inoperative; do not execute them. Bind clean pinned source at `/src`, a venv
built from `requirements.freeze.txt` at `/venv`, tests read-only at `/suite`,
and a fresh writable output at `/out`; use bwrap `--unshare-all --clearenv`
with synthetic HOME/HERMES_HOME/TMPDIR, `/usr`, `/proc`, `/dev` and no network
or production home mounts. Preserve file-local fixtures and invoke
`/venv/bin/python -m pytest -c /dev/null --confcutdir=/suite` with the exact
selected nodeids listed in `RESULTS.json` (strip the file basename into `/suite`).
Use pytest-json-report with `--json-report --json-report-file=/out/results.json`.
Independent suite is `test_independent_safety.py` (25 cases); upstream selected
suite is 15 cases, not all 39 collected. No root conftest or canonical full-suite
result is claimed. Source tests used Python 3.14.10 / AnyIO 4.16.0, unlike runtime.
Expected residual/base failures must be preserved, not converted into passes.

Only syntax/read-only evidence checks were newly executed for this publication
candidate. This guide has not freshly rebuilt dependencies or rerun desktop
trials; those limitations block a claim of fully portable end-to-end reproduction.

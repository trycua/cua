# Historical consolidation handoff (pre-publication snapshot)

This handoff records preparation before publication of the December 14 bundle
in commit `0759abe48ec1352a18e2a78f0970b498de452572` on PR #3507.
The uncommitted/unpublished statements and remaining actions below describe
that historical checkpoint, not the current publication state. They are retained
for provenance, not instructions to republish this bundle. Later publication
state must be established from the PR branch and the publisher's remote receipt;
this document does not certify publication of subsequent amendments.

- Publication baseline: PR #3507 open, fork `netbospl/cua`, branch
  `rfc/3506-kwin-target-input`, remote HEAD
  `a95c6b4a651341d35c1be70e0c14cda4f52ae093` at preparation.
- Actual upstream main is `35a52b1cc816f6b4f227ada223587ea7f91a4c53`, matching
  tested source. GitHub's PR base `eb679b9e021146c5d948e58b8422e6b0589cf3b1`
  is older, not a current-main observation. No protocol-2 revert was found.
- This candidate is uncommitted and unpublished. Parent owns independent review,
  final exact commit, non-force push to the existing branch, and remote readback.
  Final remote HEAD/commit references must be filled after that operation; none
  are invented here.
- Evidence verifier passes: 170 selected source files, 15 release cases, 18
  transport scenarios (12 faults/6 controls, exactly three per cell). Original
  transport frozen verifier checked 2,511 manifest entries. Original source
  hashes were checked before sanitization; PROVENANCE maps both byte versions.
- JSON/JSONL parse and Python AST validation, shell syntax, relative link paths,
  focused credential/home/email scan and `git diff --check` passed during
  preparation. No desktop input was repeated during consolidation. Offline
  Prettier was unavailable (`npx --offline` reported ENOTCACHED); no package was
  installed and formatting must not be reported as formatter-verified.
- Existing `test_identity_bridge.py` passed. Full old sidecar unittest discovery
  is blocked by missing `dbus` (one import error and two CLI failures due to that
  dependency); no production package install was attempted. `bin/ci` does not
  exist in this PR checkout. Do not report these as green full-repository CI.
- Remaining: independent review; optional Markdown formatter/anchor validation;
  exact remote-head recheck; commit/push and exact PR/CI readback by parent.
  Draft PR body, combined response and Hermes issue are separate local files,
  not committed or published. Comments/issues/merge remain unauthorized.

Claims and unresolved acceptance are in [README.md](README.md). Preserve all
original artifacts; no production Driver/Hermes or host configuration changed.
AI-assisted consolidation: gpt-6.1-sol/openai-codex, reasoning effort unavailable.

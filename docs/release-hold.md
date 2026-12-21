# How to hold and release a release PR

Release Please uses squash auto-merge behind the required checks. Most
components enable it as soon as the release PR is current and its body passes
the tag guard. **Cua Driver (`cua-driver-rs`) releases daily at 16:00 UTC.**

## Hold any release

Add the `release-hold` label to the release PR. The older `hold` label also works.
The workflow disables auto-merge, and the required `ci-gate` check fails while
either label is present, including in the merge queue. A hold takes precedence
over `release-ready`.

Turning off auto-merge by hand is temporary. The workflow runs on PR updates,
pushes to `main` and twice an hour. Remove both hold labels to let the PR follow
its normal schedule again. Removing a hold reruns `ci-gate`.

## Release Cua Driver

Only `release-please--branches--main--components--cua-driver-rs` waits for the
daily window. The workflow schedules sweeps at 16:00 and 16:50 UTC and accepts
any run during 16:00–16:59 UTC to allow for delays. A request enabled during
that hour stays on while checks or the queue finish, even past 17:00. A hold,
stale branch or invalid release body still blocks it.

For a hotfix or launch, add **`release-ready`** to the driver release PR. The
label event requests auto-merge immediately, subject to the same checks.
Remove it to resume the daily schedule. Outside the window, the workflow
disables requests enabled outside that hour once the override is gone.

Both paths require a current, metadata-only Release Please PR and a full green
[Cua Driver release gate](../.github/workflows/e2e-cua-driver-release-gate.yml)
on `main`. The sweep adopts a running check or requests one on `main` if
missing. Auto-merge stays off until an eligible sweep sees it pass. The second
sweep leaves time for a gate started at 16:00. If the window closes first,
the PR waits for the next window unless it has `release-ready`.

For a failed or cancelled gate, rerun it on the same commit or merge a fix
on `main`. The release PR stays open without consuming a version. A green
push that skipped the desktop jobs does not certify the release. The required
`ci-gate` checks the queue base again in case `main` advanced.

The `Release: Auto-merge release PRs` manual dispatch follows these same rules.
`ReleasePRStuck` counts six hours of green `ci-gate` time from eligibility,
excluding a driver's wait for the next window.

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
pushes to `main`, successful driver gates on `main` and twice an hour. Remove
both hold labels to let the PR follow its normal schedule again. Removing a
hold reruns `ci-gate`.

## Release Cua Driver

Only `release-please--branches--main--components--cua-driver-rs` waits for the
daily window. The workflow schedules sweeps at 16:00 and 16:50 UTC and accepts
any run during 16:00–16:59 UTC to allow for delays. A request enabled during
that hour stays on while checks or the queue finish, even past 17:00. A hold,
merge conflict or invalid release body still blocks it.

For a hotfix or launch, add **`release-ready`** to the driver release PR. The
label event requests auto-merge immediately, subject to the same checks.
Remove it to resume the daily schedule. Outside the window, the workflow
disables requests enabled outside that hour once the override is gone.

Both paths require a full green
[Cua Driver release gate](../.github/workflows/e2e-cua-driver-release-gate.yml)
on the release commit's **exact parent**. Release Please builds the PR as one
metadata commit on the newest certified `main` commit that includes the last
release's version sync and the pinned release tooling. It keeps the PR on that
commit while auto-merge is armed or the PR is queued, unless it conflicts.

Newer changes on `main` wait for the next release, even if their gate fails.
A newer failure on **identical driver and gate inputs** blocks the release.
A green push that skipped the desktop jobs cannot certify it. The sweep can
request a missing gate on `main` when no usable certification exists. A green
gate triggers another sweep. To refresh the PR before the next push, run
`Release: Prepare component releases` on `main` and select `cua-driver-rs`.

The required `ci-gate` verifies the parent against the queue base and checks
the changelog through the PR head. Squash-merging syncs the release metadata
onto `main`. After merge the release App verifies the PR again, tags its
original head and creates the draft on that SHA. If preparation stops partway,
the next push retries without moving an existing tag.

The `Release: Auto-merge release PRs` manual dispatch follows these same rules.
`ReleasePRStuck` counts six hours of green `ci-gate` time from eligibility,
excluding a driver's wait for the next window.

# CI

Every pull request must pass one required check, **CI: gate** (`ci-gate`). The gate waits for the other
pull request workflows and passes when they pass. This page explains which of those workflows it waits for,
and the two checks in front of them: the quick stage and, for agent pull requests, the `local-ci` sign-off.

## Run the checks locally first: `bin/ci`

`bin/ci` runs, on your machine, the CI checks that your change can break, and prints the command that fixes
each failure. Run it before you push. It catches in minutes what otherwise costs a full CI round:

- rustfmt, and clippy `-D warnings` on the crates you changed and the crates that depend on them;
- each workspace's Windows CI lane, cross-compiled with `cargo xwin` on the same packages (read from the
  workflow), which catches code that only Unix uses. A C dependency that cannot be cross-built on your
  machine is reported as a warning, and every crate that does not need it is still checked;
- lockfiles that no longer match their manifests, including the nested workspaces under `examples/` and `tests/`;
- stale generated files: the cua SDK and Cua Driver UniFFI bindings, the Electron and SwiftUI app bindings,
  the Spaces contract manifest and control fixtures, and the Cua Driver contract;
- stale generated reference docs, docs code blocks with no disposition, and image refs outside the catalog;
- Python isort, black and ruff; TypeScript typecheck, tests and the design lint for the web packages you touched;
- actionlint for workflows, SPDX headers, and the unit tests of the crates you changed.
- Prettier on the Cua Spaces app files you changed, with each app's own `.prettierrc.yaml` (double quotes).

`CI: Quick` runs `bin/ci --quick` on every pull request, so these checks have no workflow of their own: SPDX
headers, lockfiles, actionlint, the larger-runner ban, image refs, Python lint, rustfmt and the docs image
refs (the last also runs nightly in `ci-check-docs-image-refs.yml`). On the runner a missing tool fails them
(`CUA_CI_REQUIRE_TOOLS=1`) instead of skipping them, and `bin/ci --verify-sync` fails if `ci-quick.yml`
stops running `bin/ci --quick`. Do not add a workflow that repeats one of them.

```bash
bin/ci                 # the checks your change affects (compares with the merge base with origin/main)
bin/ci --quick         # only checks that build nothing: seconds
bin/ci --fix           # apply the safe fixers (formatters, lockfiles, generators), then check again
bin/ci --full          # every check, whatever you changed
bin/ci --keep-target   # keep the cargo target dir (.bin-ci-target) between runs
bin/ci --list          # show the plan and the exact commands
bin/ci --only rust-fmt,lockfiles
```

### Windows

`bin/ci` runs on Windows from PowerShell, cmd or Git Bash: `python bin\ci --quick` (Python 3.10 or later;
`python3` is not needed). The checks are bash, so it runs them with **Git for Windows' bash**, found next
to `git` (set `CUA_CI_BASH` to another `bash.exe`). It never uses `bash` from `PATH`: there that is usually
`C:\Windows\System32\bash.exe`, which is WSL, and would run the checks inside a Linux distribution.
It runs in UTF-8 mode and gives the checks a `python3`. Cargo checks need the MSVC toolchain; on a shared PC
use `--quick`. The sign-off is the same (`python bin\ci --quick --signoff`; its description ends with `(win32)`).

### Disk safety

Heavy checks (cargo test, clippy, build, cross-target) run one at a time, one crate per cargo call, with
`CARGO_INCREMENTAL=0`, no debuginfo and sccache when installed, in a per-run target dir that is deleted on exit.

| Variable | Default | Effect |
| --- | --- | --- |
| `CUA_CI_MIN_FREE_GB` | 40 | below this much free disk, heavy checks are skipped ("CI will run these") and the cheap checks still run |
| `CUA_CI_MAX_TARGET_GB` | 15 | a background check every 15 s stops cargo if the target dir grows past this |
| `CUA_CI_MIN_FREE_FLOOR_GB` | 25 | the same check stops cargo if free disk falls under this |

When the watcher stops cargo, `bin/ci` exits 3 with a "rerun in CI" hint. On shared hosts use `bin/ci --quick`
and leave heavy checks to CI or a VM.

The commands are the ones the workflows run. Each check names the workflow text it mirrors, and
`bin/ci --verify-sync` (run by **CI: Test Scripts**) fails when a workflow stops running it. When you change
how a workflow runs a check, change `bin/ci` in the same pull request.

A check whose tool is missing is reported as skipped, never as passed, with the install command. `bin/ci`
uses the pinned Rust toolchain (`rust-toolchain.toml`) through rustup even when another `cargo` comes first on
your `PATH`, and installs a web package's `node_modules` with its frozen lockfile when a check needs them
(`--no-install` skips those checks instead). Logs are kept under `.git/bin-ci/logs/`.

What it cannot catch: failures that only happen on a real Windows or Linux host (sockets, permissions,
installers), the end-to-end and image lanes, and flakes. CI still runs those.

### Pre-push hook

```bash
bin/ci --install-hook          # run affected checks before each push from this clone and its worktrees
bin/ci --install-hook --quick  # use build-free checks by default on shared machines
bin/ci --uninstall-hook
CUA_SKIP_LOCAL_CI=1 git push   # skip it once
```

Agent machines install the hook; for everyone else it is opt-in. The hook goes in the clone's
`hooks/pre-push`. An existing pre-push hook is kept and still runs first. If you set a global
`core.hooksPath`, your global pre-push hook must chain to the repository hook; the installer tells you
whether it does. Prefer `CUA_SKIP_LOCAL_CI=1` to `git push --no-verify`, which also skips every other
pre-push hook. `CUA_LOCAL_CI_ARGS="--quick"` changes what the hook runs.

### Local sign-off with `bin/ci --quick --signoff`

Push the commit, then run `bin/ci --quick --signoff` in a clean checkout. This runs the quick checks and
posts the `local-ci` commit status on `HEAD`. The status description counts the builds left to GitHub CI.
A failure or a skipped check due to a missing tool or low disk blocks sign-off. With `--full` every check
must run. A filtered run (`--only`) cannot sign off a commit.

If you already ran the checks, `bin/ci --signoff` can reuse the last unfiltered run in the same checkout
for the same clean commit and comparison base, including a quick run. Without a matching run it
runs the quick checks. Use `bin/ci --full --signoff` to run every check before signing off.

The gate determines the required sign-off from the pull request's source.

- **A branch of this repository** (members and agents) needs a successful `local-ci` status. Our Mac runner
  can post it after `bin/ci --quick` (`ci-remote-sweep` starts that run for each such PR). You can also
  post it yourself with `bin/ci --quick --signoff`.
  A two-parent merge of `main` can reuse the first parent's green status only if the head has no
  `local-ci` status and passed `CI: Quick`. The second parent must be on `main`, and the PR's entire
  change against it must match the signed change against the common ancestor, including file modes
  and blob IDs. Overlapping edits, conflict resolutions, missing history and any other new changes
  require a new sign-off. A pending or failed status on the head always takes precedence.
- **A fork** (community): fork code never runs on our Macs. The sign-off is a successful `CI: Quick` run
  (`ci-quick.yml`, which runs `bin/ci --quick`) on the head commit in GitHub Actions: a `pull_request` job
  with a read-only token and no secrets. A first-time contributor's run needs a maintainer to approve it.
- **The automated cua-sandbox driver-bound pull request**: when a Cua Driver release moves to a new minor,
  `release-please.yml` opens a pull request from `automation/cua-sandbox-driver-bound` that raises
  cua-sandbox's `cua-driver` bound (`.github/scripts/sync_cua_sandbox_driver_bound.py`). No one runs it on a
  Mac, so its sign-off is the same successful `CI: Quick` run a fork needs. The gate accepts that only when
  `.github/scripts/ci_gate_driver_bound.py`, read from the base commit, confirms every point: the release
  App (`cua-release-bot[bot]`) opened it from that branch of this repository into `main`; it is open and not
  a draft; its head is the commit being gated (in the merge queue, the queue ref names this pull request);
  and it only modifies files the sync script owns, including the pyproject, with the full file list read.
  If any check fails or errors, it needs the `local-ci` status like any other branch.
- **The automated post-publish Cua Driver installer promotion pull request**: after a signed Cua Driver
  release and its published installers verify, `cd-rust-cua-driver.yml` (`advance-installer-version`) opens a
  pull request from `post-publish-installer-<run id>-<attempt>` that advances the baked stable installer
  version. Its sign-off is likewise a successful `CI: Quick` run only when
  `.github/scripts/ci_gate_post_publish_installer.py`, read from the base commit, confirms every point: the
  release App (`cua-release-bot[bot]`) opened it from a matching `post-publish-installer-<run id>-<attempt>`
  branch of this repository into `main`; it is open and not a draft; its head is the commit being gated (or
  the queue ref names this pull request); and it modifies exactly the three installer bookkeeping files
  (`.github/release-state/cua-driver-rs-published-version`, `libs/cua-driver/scripts/_install-rust.sh`, and
  `libs/cua-driver/scripts/install.ps1`), with the full file list read. If any check fails or errors, it needs
  the `local-ci` status like any other branch.
- **The automated Cua Spaces bundled cua version pull request**: when `libs/cua/VERSION` advances on `main`,
  `release-spaces-bundle-cua.yml` opens a pull request from `chore/cua-spaces-bundle-cua-<x.y.z>` that
  records the new version in `apps/cua-spaces-macos/BUNDLED_CUA_VERSION`. Its sign-off is likewise a
  successful `CI: Quick` run only when `.github/scripts/ci_gate_spaces_bundle_cua.py`, read from the base
  commit, confirms every point: the release App (`cua-release-bot[bot]`) opened it from a matching
  `chore/cua-spaces-bundle-cua-<x.y.z>` branch of this repository into `main`; it is open and not a draft;
  its head is the commit being gated (or the queue ref names this pull request); and it modifies only
  `apps/cua-spaces-macos/BUNDLED_CUA_VERSION`, with the full file list read. If any check fails or errors,
  it needs the `local-ci` status like any other branch.
- **The automated benchmark image catalog pull request**: after `cd-bench-images.yml` promotes an `osworld`
  or `web` benchmark image, it opens or updates a rolling pull request from `images/bench-(osworld|web)-catalog`
  that updates that benchmark's lockfile and catalog references. Its sign-off is likewise a successful
  `CI: Quick` run only when `.github/scripts/ci_gate_bench_image_catalog.py`, read from the base commit,
  confirms every point: the release App (`cua-release-bot[bot]`) opened it from a matching branch of this
  repository into `main`; it is open and not a draft; its head is the commit being gated (or the queue ref
  names this pull request); and it modifies only `libs/images/bench/<bench>/lock.json` for that matching
  benchmark (required), plus optionally `libs/images/sandbox-images.json` and
  `libs/cua-bench/cua_bench/images.py`, with the full file list read. If any check fails or errors, it needs
  the `local-ci` status like any other branch. Release Please pull requests themselves need no sign-off.

The `agent` label is only for filtering; it does not change the gate.

The repository variable `REQUIRE_LOCAL_CI=true` makes the requirement blocking. Otherwise the gate
reports a warning. The gate checks for failures early and decides as soon as the other required workflows
finish. A successful sign-off posted later automatically triggers a recheck of a failed pull request gate
as long as the pull request is still open, on the same commit and off hold.

`bin/ci --quick --signoff` uses the credentials of the GitHub CLI (`gh auth login` or `GH_TOKEN`).
They need permission to write commit statuses on this repository.

## Quick stage

[`ci-quick.yml`](../../.github/workflows/ci-quick.yml) runs `bin/ci --quick` on the pull request: formatting,
lockfiles, SPDX headers, workflow lint and the other checks that build nothing. It is the command you run
locally, so the two cannot drift (`bin/ci --verify-sync` covers the rest). It needs no secrets and builds
nothing, so it is deterministic. A check that needs a package's `node_modules` is skipped there; that
package's own workflow still runs it.

One standalone run supplies the result for each pull request head. The merge gate requires
the latest run and its `quick` job to succeed, even with a local sign-off. When
`CI_QUEUE_RUNS=true` it also requires a pass on the merge group commit.

The heavy workflows call the same file for its trusted `scope` job. They can start selected
builds while the standalone checks run. A scope failure blocks that workflow. A Quick failure
blocks the gate even if those builds pass. Pushes and manual runs skip the scope call.

When you add a heavy workflow, keep the reusable call named `quick`. Each job that follows
must list `quick` in its `needs` and include `needs.quick.outputs.skip != 'true'` in its `if`.
`test_ci_gate_workflow.py` checks both.

## Path-scoped gate and checks

One decision says which workflows a pull request needs, and it is used twice:

- **The gate** waits only for the workflows the pull request needs.
- **The workflows** skip their jobs when they are not needed. Each heavy workflow's `quick` stage runs the same
  script with `--workflow <its file>` (the `scope` job in `ci-quick.yml`) and the heavy jobs skip on
  `skip == 'true'`. A workflow's own `paths:` filter is only a cheap pre-filter that stops it from starting
  at all; it must stay a superset of what the map requires.

A skipped workflow is one the gate does not wait for, so a lane skipped by scope never blocks the merge. If the
`scope` job itself fails, the workflow's jobs are skipped and its run fails, so the gate fails.

Two inputs decide the areas:

- The area map, [`.github/ci-areas.json`](../../.github/ci-areas.json): path globs to areas, and areas to workflows.
- The package graph, [`.github/scripts/ci_graph.py`](../../.github/scripts/ci_graph.py): every crate and
  JavaScript package in the repo and their `path` / `workspace:` dependencies, read from the manifests
  (`Cargo.toml`, `package.json`, `pnpm-workspace.yaml`). A test checks it against `cargo metadata`.

The scope step in `.github/workflows/ci-gate.yml` runs
[`.github/scripts/ci_gate_scope.py`](../../.github/scripts/ci_gate_scope.py) on the pull request's file list.

Rules, in order:

1. A changed file that matches a **shared** glob makes the gate wait for every run.
2. A **workspace file** (a Cargo or pnpm workspace's root manifest, `Cargo.lock`, `pnpm-lock.yaml`,
   `rust-toolchain.toml` or `.cargo/`) affects every member of that workspace.
3. A file inside a package (the nearest `Cargo.toml` or `package.json` above it) affects that package.
   A file listed under `inputs` in the map (for example `libs/cua/proto/**` for `cua-proto`) affects the
   packages named there, and its own area.
4. Every affected package also affects **every package that depends on it**, transitively. So a change to a
   shared crate such as `cua-proto` or `cua-driver-core` waits for the areas of all its dependents, and no others.
5. Any other file belongs to the first area (top to bottom in the table) whose globs match it. A file, or an
   affected package, outside every area makes the gate wait for every run.
6. A workflow listed under an area is required only when one of its areas is affected.
7. A workflow listed under no area (for example the eMudhra and release-metadata checks) is always required. A new workflow is therefore required until someone maps it. The gate never waits for **CI: CLA**, because the required `contributor-attribution` check enforces the CLA.
8. A workflow under **`narrow`** in the map is required only when one of the packages it builds (`packages`,
   package directories) is affected under rule 4, or a changed file matches its `paths`. This is the
   "affected" model of Nx and Turborepo: name the packages a suite builds, and the package graph adds
   everything they depend on. Narrowing only removes a workflow that rules 6 and 7 required; a shared file
   still requires it. For example, a change to `cua-spaces-app-core` runs the Rust, web and app lanes that build
   it or its dependents, but not `CI: Test Python` (which builds only `cua-sdk`) or the openkoalabot examples.

Branch protection requires `ci-gate`, `contributor-attribution`, `validate` and
`E2E gate / result`. Main pushes, nightly and manual runs skip `quick` and use each
workflow's own triggers.

**A pull request cannot narrow its own gate.** The gate checks out the map and both scripts from the base
commit, not from the pull request. It reads the pull request's manifests only to add the dependency edges the
pull request introduces. Any `.github/**` change (workflows, the map, the scripts) waits for every workflow,
and `.github/` changes need a code owner's review.

If the scope step fails for any reason, the gate fails. It never skips on error.

### Cua Driver pull requests

Ready pull requests run affected Linux and Windows desktop checks alongside
other CI. Add `e2e-gate` for extra coverage or to request quick checks on a
draft. See the [desktop test matrix](../../scripts/ci/README.md#cua-driver-desktop-e2e).

A [verified driver release](../../.github/scripts/cua_driver_release_pr_skip.py)
can skip the reference builds, OCI images, OIDC, Linux portability and focused
driver build on its pull request. Script CI retains the release wiring, version,
workflow sync and Release Please checks. Each workflow uses the base commit's
check for release bot identity, exact branch, labels, head SHA and complete
release file list. Mixed changes or unreadable metadata keep the usual checks.
See [daily driver releases and overrides](../release-hold.md).

### Merge queue

Every workflow with the `quick` stage also starts on `merge_group`. The selector
compares the queue's base with its merged commit. Only the workflows listed
under `queue` in the base commit's `.github/ci-areas.json` run their selected
jobs within the queue's 60-minute timeout. The gate reads the pull request
results for the other workflows.

| Workflow | Runs in the queue | Waits for the run after merge |
| --- | --- | --- |
| `E2E: Cua Driver release gate` (gated paths) | Verify successful desktop coverage for the exact PR head. Run affected checks for batches or missing coverage on a green PR | Windows shared Electron and Tauri, hosted macOS, standalone browsers |

`CI: cua SDK` is not in the list: its Windows rust leg takes longer than the queue's timeout (its long test step
compiles for 26 to 31 minutes and runs for about 17), so it runs after merge.

`ci-gate` waits at least 30 seconds for the queue runs to appear and requires
every in-scope workflow triggered by `merge_group` to report. It waits for
two identical listings of completed runs. Pull requests retain a 120-second
minimum because path filters can suppress entire workflows. The gate judges
PR and queue runs separately. Skipped queue jobs cannot hide a failing PR run.
Set the repository variable `CI_QUEUE_RUNS` to `true` to run every workflow
the change reaches.

### When a rerun turns green

The gate is one job that gives one verdict after every other workflow finishes. If a job fails, the gate fails,
at once: it does not wait for the rest of that job's run (unless the failure is a quarantined flake). In the merge
queue this drops a failing entry within about a minute, so the entries behind it are not held until the queue's
60-minute timeout.
[`ci-gate-recheck.yml`](../../.github/workflows/ci-gate-recheck.yml) reruns the gate when a workflow it waits for
completes green (a first run or a rerun) or the `local-ci` sign-off turns green, if the newest gate run for that
commit failed before that result arrived and the commit is still the head of an open pull request without a
hold label. For a sign-off that arrives as the gate finishes, the listener allows 30 seconds for job teardown.
The rerun keeps the check name `ci-gate`, so branch protection and auto-merge are unchanged. The recheck's list of
workflows must name every workflow the gate waits for; `test_ci_gate_recheck.py` fails when one is missing.

To see what a change affects locally: `printf '%s\n' <files> | python3 .github/scripts/ci_gate_scope.py`.
To list a package's dependents: `python3 .github/scripts/ci_graph.py cua-proto`.

### Shared files (wait for everything)

`.github/**`, `*` (any file at the repo root), `**/uv.lock` (the Python graph is not modelled yet),
`scripts/ci/**`, `flake.nix`, `nix/**`

Any file outside every area below also counts as shared.

### Areas

| Area | Paths | Workflows mapped | Slow jobs that gate it |
|---|---|---|---|
| `relay` | `libs/cua-spacesd/crates/cua-relay/**` | 5 (narrowed by hand) | `ci-cua-relay-image`, `ci-cua-spacesd` |
| `spacesd` | `libs/cua-spacesd/**` | 19 | `cd-image-linux`, `ci-cua-oci-spacesd`, `ci-cua-relay-image`, `ci-cua-sandbox-doctor`, `ci-cua-sdk`, `ci-cua-spacesd`, `ci-openkoalabot-example-tauri`, `ci-test-python`, `e2e-cua-sdk` |
| `driver-rust` | `libs/cua-driver/rust/**` | 26 | `ci-check-docs`, `ci-cua-sandbox-doctor`, `ci-cua-spacesd`, `ci-rust-linux`, `ci-rust-macos`, `ci-rust-windows`, `e2e-cua-sdk` |
| `driver` | `libs/cua-driver/**`, `libs/cua-driver-bench/**` | 33 | `ci-check-docs`, `ci-cua-sandbox-doctor`, `ci-cua-spacesd`, `ci-rust-linux`, `ci-rust-macos`, `ci-rust-windows`, `e2e-cua-sdk` |
| `cua` | `libs/cua/**`, `tests/e2e/**` | 44 | `cd-image-linux`, `ci-check-docs`, `ci-cua-oci-spacesd`, `ci-cua-relay-image`, `ci-cua-sandbox-doctor`, `ci-cua-sdk`, `ci-cua-spaces-macos`, `ci-cua-spaces-web`, `ci-cua-spaces`, `ci-cua-spacesd`, `ci-openkoalabot-example-tauri`, `ci-test-python`, `e2b-bindings`, `e2e-cua-sdk` |
| `images` | `libs/images/**`, `scripts/images/**` | 19 | `cd-image-linux`, `ci-check-docs`, `ci-cua-spaces-macos`, `ci-cua-spacesd`, `e2e-cua-sdk` |
| `spaces-web` | `apps/cua-spaces-web/**`, `apps/cua-spaces-desktop/**` | 7 | `ci-cua-spaces-macos`, `ci-cua-spaces-web` |
| `spaces-app` | `apps/cua-spaces/**` | 7 | `ci-cua-spaces-web`, `ci-cua-spaces` |
| `spaces-macos` | `apps/cua-spaces-macos/**`, `libs/spaces-app-swift/**`, `libs/spaces-notch-swift/**` | 8 | `ci-cua-spaces-macos`, `ci-cua-spaces-web` |
| `python` | `libs/python/**`, `libs/cua-bench/**`, `libs/cua-bench-rl/**`, `libs/cua-s1/**` | 24 | `ci-check-docs`, `ci-cua-sdk`, `ci-test-python`, `e2e-cua-sdk` |
| `typescript` | `libs/typescript/**`, `libs/cuabot/**` | 9 | none of the slow jobs |
| `lume` | `libs/lume/**`, `libs/lumier/**`, `libs/spaces-sdk-swift/**` | 11 | `ci-check-docs`, `ci-cua-sdk`, `ci-cua-spaces-macos`, `ci-swift-lume` |
| `containers` | `libs/kasm/**`, `libs/qemu-docker/**`, `libs/xfce/**`, `libs/xfce-cua/**` | 11 | none of the slow jobs |
| `docs` | `docs/**`, `skills/**`, `scripts/docs-generators/**` | 17 | `ci-check-docs`, `e2e-cua-sdk` |
| `compat` | `tests/compat/**` | 11 | none of the slow jobs |
| `installers` | `scripts/install/**` | 6 | none of the slow jobs |
| `examples` | `examples/**` | 5 | `ci-openkoalabot-example-tauri` |

The `narrow` entries carry a `why`. The `relay` area is also narrowed by hand, to `ci-cua-relay-image`, `ci-cua-spacesd` and the cheap repo checks.
`cua-spacesd` and `cua-spacesd-server` link `cua-relay`, so the package graph also adds the `spacesd` area
to a relay change. Every other area lists every workflow whose own `paths:` reach it.

### Keeping the map correct

`.github/scripts/tests/test_ci_gate_scope.py` (run by `CI: Test Scripts`) fails when a workflow's
`pull_request` paths reach an area that does not list it, or when a `narrow` entry names a directory that is not
a package. When you add a workflow with a `paths:` filter, or add a path to one, add it to the matching areas in
`.github/ci-areas.json`. When a narrowed workflow starts building another package, add it to its `packages`. Changing the map or the gate
is a `.github/**` change, so it waits for every workflow, and it takes effect only once it is on `main`.

## Heavy bundles run after merge

The installer bundles take 55 to 100 minutes, so a pull request does not wait for them:

- `CI: Cua Spaces` `bundle` (Tauri: Windows NSIS and MSI, macOS DMG, Linux deb and AppImage) builds on every push to
  `main` that touches the app or `libs/cua`. A pull request builds it only when it changes a packaging path and
  carries the `ci:full` label.
- `CI: Cua Spaces for macOS (SwiftUI)` `SwiftUI app (bundle, launch check, XCUITest)` runs on every push to `main`
  and on a manual run. A pull request runs it only when it changes a packaging path: `apps/cua-spaces-macos`
  `scripts/`, `Support/`, `UITests/`, `project.yml`, the Swift package manifests, the pinned driver files, the
  `libs/spaces-app-swift/scripts/` staging script, or the workflow itself (the `changes` job).
- Pull requests keep the 2 to 5 minute installer smokes (`CI: Installers`, the desktop install smoke) and the
  core, binding and Swift test jobs. A release still builds every bundle.
- The gate waits only for runs and jobs that exist on the pull request, so a job that the pull request does not
  start (a skipped `if`, or a trigger that is `push` only) is never waited for. No change to the area map is needed.

A red run on `main` is already merged, so it is fixed forward. It alerts through `workflow-failure-alerts.yml`
(Alertmanager, `#alerts-staging`) and `ci-postmerge-issue-bundles.yml` opens one issue per workflow, labelled
`ci-postmerge`, comments on it for each later failure and closes it on the next green run.

## Jobs that boot a Linux VM need `setup-pasta`

Secure Spaces is always on, so every Linux QEMU guest runs inside a pasta network namespace. Hosted Ubuntu 24.04 runners block the user namespace pasta needs through AppArmor (`Couldn't write to /proc/self/uid_map`), and the VM then fails to start with a misleading IPv6 error.

Add `- uses: ./.github/actions/setup-pasta` to every job that boots a Linux VM or container through cua (qemu, KVM, `cua run`, image builds, bake-world, doctors). Put it after checkout and before the first VM starts. It installs passt through the cached `apt-install` action, adds the `cua-pasta` AppArmor profile and smoke-tests `pasta --config-net -q -- true`. Do not copy the profile inline into a workflow.

## Flaky checks

Known flakes are listed in [`.github/flaky/quarantine.json`](../../.github/flaky/quarantine.json) and
[`.github/workflows/FLAKY.md`](../../.github/workflows/FLAKY.md). When every failed job of a workflow run
matches a `job` entry and its log contains the entry's `signature`, the gate reruns the failed jobs once. If
they pass, the run passes. If they fail again the same way, the gate reports a quarantined flake and does not
fail. The gate reads the list from the base commit. Every entry has an owner, an issue and an expiry date.
The nightly **Flaky job scan** files a `flaky` issue for each job that failed and then passed on a rerun.

## Measuring CI speed

- **Per-file test times.** Jobs that run under `flaky.py` (nextest JUnit, vitest, Swift logs) and the pytest and
  `swift test` steps of `ci-test-python`, `ci-py-bench`, `ci-cua-sdk` and `ci-cua-microvm` write a "Slowest test
  files" table to the job summary and upload `timings-<suite>` (10 days) through
  `.github/scripts/flaky/timings.py`. pytest also prints `--durations=25`. A new suite gets this by calling
  `flaky.sh run` plus the `flaky-upload` action, or `timings.py` plus `ci-timings-upload`.
- **Weekly report.** `ci-weekly-report.yml` rewrites ONE issue, "CI speed this week", every Monday
  (`.github/scripts/ci_weekly_report.py`): push to green, green to merged, the `ci-gate` tail split into
  "waiting for the `local-ci` sign-off" and "other", release-PR wait, CD time per workflow, and the slowest
  test files. Run it by hand with `gh workflow run ci-weekly-report.yml`.
- **The gate tail.** After the last required workflow finishes, `ci-gate` confirms the list of runs and
  checks the sign-off. It does not hold a runner waiting for the Mac sign-off queue.

## Urgent-fix lane

Label a pull request `urgent` for a production fix that cannot wait for the full suite:

- The gate still scopes to the changed areas (the same logic as above). The lane skips nothing else.
- The pull request description must reference a Linear issue (`CUA-123`, `CLE-45` or a Linear issue URL) or an
  incident (`Incident #482`, `incident 2026-10-25 relay outage`). The gate fails the pull request without one,
  so it blocks the merge. Edit the description to fix it; the gate re-runs on `edited`.
- `trycua/cua` has no merge queue, so an urgent pull request merges with `gh pr merge --auto --squash` as soon
  as its scoped gate is green. Nothing is waiting in front of it.
- Do not use the lane to skip a failing check. A failing required check still blocks the merge.

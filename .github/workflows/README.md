# CI map: what a change runs, and how the builds are cached

Every workflow here is gated by `paths:` so a pull request only runs what its
files can affect. Before you push, run the cheap gates locally:

    scripts/ci/prepush.sh            # headers, lockfiles, fmt, clippy + Windows cfg for changed crates
    scripts/ci/prepush.sh --fast     # seconds: skip clippy and Windows
    scripts/ci/prepush.sh --bindings # also regenerate and compare the UniFFI bindings

## Which change runs what (pull requests)

Typical wall time is the longest workflow in the row (warm cache). Rows are not
exclusive: a change that touches two areas runs both.

| You changed | Workflows that run |
|---|---|
| `libs/cua/**` (Rust core: SDK, daemon, CLI, spaces crates) | CI: cua SDK (rust lint, rust test, spaces e2e, bindings drift, python/node/browser smoke, kotlin; macOS and Windows legs with the `ci:full` label), CI: Cua Spaces (frontend + Rust tests; installer bundles only with the `ci:full` label), CI: Test Python, CI: openkoalabot-example (TypeScript and Tauri; its Swift job only for the rows below), CI: cua contrib providers, CI: cua your-cloud providers, CI: Check Docs |
| `libs/cua/swift/**`, `libs/spaces-sdk-swift/**`, `libs/spaces-app-swift/**`, `libs/cua/crates/cua-sdk/**`, `libs/cua/crates/cua-sdk-native/**`, `libs/cua/proto/**`, the Rust workspace manifest, lockfile and toolchain pin, `.github/actions/setup-protoc/**`, `.github/actions/rust-cache/**`, or the Swift samples (`examples/infinite-canvas-swift/**`, `examples/openkoalabot-example-swift/**` and the files its tests read) | CI: infinite-canvas (Swift) and the Swift job of CI: openkoalabot-example, each 28 to 33 macOS minutes. The full list is in `.github/scripts/ci_swift_samples_scope.py`. Other `libs/cua/**` changes skip them. Both workflows scope pull requests and pushes to main by changed paths. The nightly schedule, manual runs, `ci:full` label and incomplete comparisons run the full builds. Release-please branches skip them as before |
| `libs/cua-spacesd/**` | CI: cua-spacesd (3 OS + relay e2e), CI: Image doctor, CD: Image linux (build and gates only; amd64 slim only on a PR that leaves the image definitions and build scripts alone), CI: Images on the current cua-spacesd, openkoalabot (Tauri) |
| `libs/cua-driver/**` | CI: Rust Linux / macOS / Windows unit, CI: Nix Linux Rust source, CI: cua-driver contract clients, driver quick feedback, Image doctor, CI: cua-spacesd. Ready PRs run the [affected desktop lanes](../../scripts/ci/README.md#cua-driver-desktop-e2e) alongside CI. Add `e2e-gate` for extra coverage or quick checks on drafts. |
| `apps/cua-spaces/src/**` (web frontend only) | CI: Cua Spaces: vitest + typecheck and the Rust command-layer tests. The installer bundles (a Tauri app that does not ship) are not built on pull requests; add the `ci:full` label to build them, and then the Windows and macOS bundles run only when something other than `src/`, `public/`, `e2e/`, `tests/`, `docs/` or markdown changed |
| `apps/cua-spaces/src-tauri/**` or anything native | CI: Cua Spaces (Rust command-layer tests compile and test the Tauri crate; all three bundles with the `ci:full` label) |
| `apps/cua-spaces-macos/**` | CI: Cua Spaces for macOS (SwiftUI) |
| `apps/cua-spaces-desktop/**` | CI: Cua Spaces web UI and Electron shell |
| `docs/**` | CI: Check Docs Links, Docs: compile lanes, Docs page tests |
| `libs/python/**` | CI: Test Python, per-package Python workflows |
| `libs/images/**`, `scripts/images/**` | CD: Image linux / omarchy (PR builds gate, nothing is pushed), Check Image Refs |
| `.github/workflows/<x>.yml` | that workflow, plus CI: Lint workflows |
| markdown, comments only | metadata checks only (Release metadata, SPDX, link checks) |

Main runs every workflow above on its own paths too (the Rust ones warm the
build cache, below), and the nightly schedules cover the rest. Cua Spaces
Tauri installer bundles build on main pushes, manual runs and `ci:full` pull requests.

## Required checks

Staging has no required status checks. trycua/cua requires `ci-gate`,
`contributor-attribution`, `validate` and `E2E gate / result`.
`contributor-attribution` always passes and reports
unresolved attribution as a warning. A workflow skipped by `paths:` never reports, so do not add a path-gated
check to the required list without a gate job that always runs.

## Build cache (Rust)

All Rust CI jobs use `.github/actions/rust-cache`, which routes `rustc` through
sccache with a local cache directory persisted by `actions/cache` (one
size-capped entry per OS, architecture and family). Why not `Swatinem/rust-cache`:
it stored a whole `target/` per job (1-3 GB each), always dropped the workspace
crates, and filled the repository's Actions cache budget, so entries were
evicted within minutes and most jobs compiled cold. sccache is keyed by the
content of each compile unit, so an unchanged crate is reused in any job of any
workflow.

* The family is the `shared-key` input, or the first workspace. Clippy, test
  and build jobs of the same workspace use separate families because they
  compile different units; jobs of the same shape share one on purpose, so one
  main run warms all of them. The `key` input is ignored.
* Keep the same `CARGO_*` environment on every reader and writer of a family.
  Even a release profile override can invalidate debug compiles. The
  `fast-link` and `dev-debug` inputs use Cargo configuration so only the
  affected compiler arguments change. The family and writer checks live in
  `.github/scripts/tests/test_rust_cache_families.py`.
* MCP discovery seeds `cua-driver-fast` on main for the native docs checks,
  live smoke tests and quick E2E driver builds. Mixed jobs can restore an
  additional family with `preload: "true"` before starting sccache. They
  must leave the combined directory read-only in Actions. The post-merge
  E2E gate and Swift linker probe still link the shipping profile.
* On Windows, `windows-unit` covers ordinary debug tests including contract
  parity. Desktop tests with debug info disabled seed `cua-driver-e2e-shared`.
  Only standalone browser builds that include the shipping driver seed
  `cua-driver-e2e-browser`. These replace the mixed workspace key. Hosted PR
  jobs also share the [fast Windows executable](../../scripts/ci/README.md#cua-driver-desktop-e2e)
  for one day as a workflow artifact outside the sccache budget.
* The cache key is `sccache-v2-<OS>-<arch>-<family>_<UTC date>`. The `_` cannot
  occur in a family, so a family is never a prefix of another (`libs-cua` used
  to restore `libs-cua-build-fixtures`' entry). Bump `v2` to start every
  family clean.
* main saves, on every OS, at most once per family per UTC day: the first main
  run of the day saves, later runs that day hit the same key and skip the
  save, and everything else restores the newest entry of the family. A key
  with the commit sha would save a full copy per push and turn the budget over
  several times an hour.
* PRs restore main's cache and do not save (a PR entry is readable only by that
  PR, 1 to 4 GB each, and evicts main's). `pr-save: "true"` lets Linux PR runs
  save too; use it only after raising the repository's cache limit.
* A manual run (`workflow_dispatch`) on any branch saves into that branch's own
  scope. To measure a change to a job's cache before it merges, dispatch the
  workflow twice on the branch and compare the second run.
* The cap (`size`, default 4G) bounds the directory; sccache evicts its least
  recently used objects beyond it. Raise it per job only when the end-of-job
  statistics show "Cache size" equal to "Max cache size".
* Every job ends with sccache's statistics (the "Post Run
  mozilla-actions/sccache-action" step, and a "sccache stats" annotation on the
  run). "Cache hits rate (Rust)" is the number to watch; the "Route rustc
  through sccache" step at the start says how the directory was restored.
* Workflows that build the SDK have a `push: main` trigger (same paths) so main
  keeps the cache warm. Their concurrency only cancels superseded pull request
  runs, never main runs (a cancelled run saves nothing). A workflow that runs
  only on pull requests never seeds its own family; put it on a family that
  main already keeps warm, or add a `push: main` trigger with the same paths.
* CI uses a cheaper release profile (opt-level 1, no LTO, no debug info) for
  smoke tests; release builds in `cd-*.yml` keep the shipped profile.
* The budget is kept for main by `ci-cache-hygiene.yml`
  (`.github/scripts/cache_hygiene.py`): it deletes a pull request's caches
  when the PR closes, and daily the caches of closed PRs, tags and branches
  older than two days, and every superseded day of a main family (only the
  newest entry per family stays; a family is its key without the date or
  hash). Try it with a manual run (dry run by default). `ci-cache-warm.yml`
  dispatches the seeding Rust workflows when none has run green on main for
  36 hours, so a quiet weekend does not let the 7 day idle eviction drop them.
* When sccache cannot start, cargo compiles normally.
* A failed cache save is only a warning, so `CI: Cache guard`
  (`.github/scripts/cache_guard.py`) checks after each green main run of the macOS
  Swift workflows that main holds the entry (the day's sccache key, or the SwiftUI
  slice key the producer printed). A miss turns it red, which posts to Alertmanager
  and opens or updates a `ci-nightly` issue. A pull request on a day main has not
  saved still starts from the newest entry of the family (restore-keys prefix).
* sccache hashes the rustc version into every object key, so a toolchain bump
  simply misses until main re-seeds, and the cap ages the old objects out.

The Nix Linux workflow shares this cache budget. Only its scheduled run
saves a store, with a garbage collection target of 2 GiB per matrix entry.
Pull requests and pushes restore the latest matching store.

## Rust tests: build once, run in shards

`CI: cua SDK` compiles the Linux test binaries once (`rust linux build`, a
`cargo nextest archive` uploaded as the `rust-linux-tests` artifact) and the three
`rust linux shard N/3` jobs run `cargo nextest run --archive-file ... --partition
hash:N/3`. The three `pool_model` model checks (about 254, 112 and 62 s) are left out
of pull request runs and run on every push to main, in the nightly schedule and on a
pull request with the `ci:full` label. Linux links with rust-lld (rustc's default
since 1.90); CI test builds already have debug info off, so the archive stays small.

## Known flaky tests and quarantine

See [`FLAKY.md`](FLAKY.md). A test goes on the list with an owner and a fix
date, never as a silent retry.

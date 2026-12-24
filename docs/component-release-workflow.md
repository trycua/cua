# Release components with Release Please

This runbook covers the normal maintainer release path for Cua Driver and Lume.
Both components use Release Please, but their publication steps differ.

| Component  | Source path       | Release Please component | Tag prefix        | Publisher                                  |
| ---------- | ----------------- | ------------------------ | ----------------- | ------------------------------------------ |
| Cua Driver | `libs/cua-driver` | `cua-driver-rs`          | `cua-driver-rs-v` | `.github/workflows/cd-rust-cua-driver.yml` |
| Lume       | `libs/lume`       | `lume`                   | `lume-v`          | `.github/workflows/cd-swift-lume.yml`      |

The workflows in this table are the source of truth. Historical plans explain
why the system exists, but they do not replace this runbook or the workflow
files.

## Before you begin

Confirm that:

- the product pull request is merged;
- its final title has the intended Conventional Commit type and component;
- its required checks and component-specific acceptance evidence passed;
- the release owner has authorized publication; and
- no existing component tag names the proposed version.

Release Please maps `fix` to a patch and `feat` to a minor. A breaking marker
uses the configured pre-1.0 policy. Non-releasing types such as `docs`, `test`,
`chore`, and `ci` do not create a component release entry. See the release-title policy in
[CONTRIBUTING.md](../.github/CONTRIBUTING.md#agent-assisted-contributions).

Never move, replace, or delete a release tag. If tagged product code is wrong,
fix it in a new pull request and release a new version.

## 1. Let Release Please prepare the release

Every push to `main` runs `Release: Prepare component releases`. Release Please
opens or updates one pull request per component. It also rebases trusted release
branches and synchronizes generated version files.

Check the preparation run and locate the component pull request:

```bash
gh run list --repo trycua/cua \
  --workflow release-please.yml --branch main --limit 10

# Cua Driver
gh pr list --repo trycua/cua --state open \
  --head release-please--branches--main--components--cua-driver-rs

# Lume
gh pr list --repo trycua/cua --state open \
  --head release-please--branches--main--components--lume
```

Use the manual `workflow_dispatch` inputs only to repair or deliberately target
a release. `automatic` is the normal bump choice. A forced bump is a release
decision, not a way to compensate for an incorrect product pull request title.

```bash
gh workflow run release-please.yml --repo trycua/cua --ref main \
  -f component=cua-driver-rs -f bump=automatic
```

## 2. Review the release pull request

Set `PR` to the Release Please pull request number, then inspect its live state:

```bash
gh pr view "$PR" --repo trycua/cua \
  --json title,isDraft,mergeable,mergeStateStatus,reviewDecision,headRefOid,baseRefOid
gh pr diff "$PR" --repo trycua/cua --name-only
gh pr diff "$PR" --repo trycua/cua
gh pr checks "$PR" --repo trycua/cua
```

Require all of the following:

- the title names the expected component and version;
- the changelog contains the intended product commits and SemVer effect;
- the manifest changes only that component's version;
- generated version files agree;
- the branch is current and mergeable;
- required checks pass; and
- there are no requested changes or unresolved review threads.

For Cua Driver, the version must agree in the Rust workspace, `rust/VERSION`,
Cargo lockfile, Python package, TypeScript package and lockfile, bundled driver
skill, generated reference docs, and `.release-please-manifest.json`.

For Lume, the version must agree in `VERSION`, `src/Main.swift`, the installer,
generated reference docs, changelog, and release manifest.

Do not hand-edit the release branch to correct a product entry. Fix the merged
pull request body with the supported commit override when appropriate, then
rerun Release Please. Replace the example entry with one or more Conventional
Commit entries that Release Please should use for that squash commit:

```text
BEGIN_COMMIT_OVERRIDE
fix(cua-driver): preserve keyboard input while the driver reconnects
END_COMMIT_OVERRIDE
```

## 3. Merge the component release pull request

For Cua Driver, follow [the daily release window and hold procedure](release-hold.md).
Auto-merge waits for a verified metadata-only PR and a full green desktop gate
on `main`. The required queue check verifies the actual queued changes and
the current base again. If the gate fails, rerun a flake or fix the break on
`main` while the PR is open.

For Lume, repeat the checks above immediately before merging the release PR.

```bash
gh pr merge "$PR" --repo trycua/cua --squash
```

Repository policy may allow an authorized maintainer to bypass a missing
approval. It never allows bypassing failed checks, unresolved feedback, an
unsafe diff, or a merge conflict.

After the merge, Release Please creates the immutable component tag and a draft
GitHub release. Fetch the tag and prove that it points at the release merge:

```bash
VERSION=0.19.3
TAG="cua-driver-rs-v${VERSION}"

git fetch --tags origin
git rev-list -n 1 "$TAG"
gh release view "$TAG" --repo trycua/cua \
  --json tagName,isDraft,isPrerelease,publishedAt,targetCommitish,url,assets
```

## 4. Publish Cua Driver

The tag push builds and publishes the verified draft automatically. Find the
tag run and inspect the release attribution preflight summary.

```bash
gh run list --repo trycua/cua \
  --workflow cd-rust-cua-driver.yml --branch "$TAG" --limit 5
gh run watch "$RUN_ID" --repo trycua/cua --exit-status
```

The preflight links the [full desktop gate](../scripts/ci/README.md#automatic-release-gate)
when the tag's first parent has a current certification and the release
changed only verified metadata. Otherwise the run must pass the full desktop
matrix on the tag. A rebuild of an existing draft follows the same rule.

Publication also requires attribution, staging smoke, platform builds, Windows
x64 and ARM64 native package tests, archive contract, packaged MCP discovery,
macOS notarization and Windows Authenticode checks. Only after the published
signatures and installers pass does CD open the installer update PR.

**A successful CD run with a skipped `release` job can still be waiting on staging.**
The request job posts a pending `staging-smoke/cua-driver` status on the exact
tag commit before dispatching to `trycua/cloud`. After the candidate checks,
`Driver staging decision` reads the latest status once. If still pending, it
leaves the draft unpublished and frees the runner.

The cloud bot's success resumes the original staging job and its dependents.
The same run keeps its verified archives, signature checks and desktop evidence.
CD checks the tag commit, compares the downloaded candidate bytes with the
verified set, and rechecks the exact status ID and cloud SHA-256 digest before
publication. A new request on the same SHA supersedes the previous one.

After two hours of deferred publication, automatic resumption stops. The next
hourly `Release: Pipeline guard` raises a timeout and links the original attempt.
Check the cloud run and its status on the tag SHA. If needed, run
`spaces-staging-smoke.yml` in `trycua/cloud` with `component=cua-driver` and
that SHA. Once green, rerun **Driver staging decision** on the linked CD run.
Missing or changed archives require a new verified draft rebuild. An emergency
manual status still needs the full `sha256:<64 lowercase hex digits>` followed
by a reason. The posting repository admin must personally rerun the gate.
No status older than 14 days is accepted.

After publication, `CD: Cua Driver SDK packages` publishes the Python wheels,
TypeScript SDK and platform-native npm packages from the same tag.

Watch the SDK publisher before calling the component shipped:

```bash
gh run list --repo trycua/cua \
  --workflow cd-py-cua-driver.yml --event workflow_run --limit 10 \
  --json databaseId,createdAt,event,headSha,status,conclusion
gh run view "$SDK_RUN_ID" --repo trycua/cua --json jobs,status,conclusion
gh run watch "$SDK_RUN_ID" --repo trycua/cua --exit-status
```

Check that the SDK run selected the published version and its wheel and
npm build and publish jobs succeeded.

## 5. Publish Lume

Lume uses a single tag-triggered publication run. Its CD workflow builds,
notarizes, uploads assets, and publishes the verified Release Please draft.

```bash
# Example only; replace this with the version in the Lume release pull request.
VERSION=0.5.2
TAG="lume-v${VERSION}"

gh run list --repo trycua/cua \
  --workflow cd-swift-lume.yml --branch "$TAG" --limit 5
gh run watch "$RUN_ID" --repo trycua/cua --exit-status
```

Require the checked-in versions, notarized assets, attribution manifest, release
body, and published release to agree with the tag.

## 6. Verify distribution

Check the component release directly. Do not use the repository-wide Latest
release badge or `/releases/latest` for Cua Driver.

For Cua Driver:

```bash
gh release view "$TAG" --repo trycua/cua \
  --json tagName,isDraft,isPrerelease,publishedAt,targetCommitish,url,assets

npm view @trycua/cua-driver version
npm view @trycua/cua-driver-win32-arm64-msvc version
python3 -m pip index versions cua-driver

git fetch origin main
git show origin/main:libs/cua-driver/scripts/_install-rust.sh | \
  rg 'CUA_DRIVER_RS_BAKED_VERSION='
git show origin/main:libs/cua-driver/scripts/install.ps1 | \
  rg 'CuaDriverRsBakedVersion ='
```

Require the expected archives, checksums, installers, skill pack, SDK packages,
and native packages. Confirm that both canonical installers resolve the released
component version. Cua Driver releases intentionally use GitHub's prerelease flag;
the component tag and canonical installer resolution determine whether the
component has shipped.

For Lume:

```bash
gh release view "$TAG" --repo trycua/cua \
  --json tagName,isDraft,isPrerelease,publishedAt,targetCommitish,url,assets

git fetch origin main
git show origin/main:libs/lume/scripts/install.sh | rg 'LUME_BAKED_VERSION='
git show origin/main:libs/lume/src/Update/VersionCheck.swift | \
  rg 'releaseTagPrefix|defaultInstallScriptURL'
```

Require the exact tagged GitHub release, notarized archives, baked installer
version, and updater tag prefix and canonical installer path to agree. Lume
releases are published with `make_latest: false`, so they never move the
repository-wide Latest release. The installer resolves `LUME_VERSION` first.
On the stable channel it then uses the baked version, and on the nightly channel
it picks the highest published `nightly-lume-v*` release from the release list.
Neither path reads `/releases/latest`.

## Failure recovery

- If a candidate build fails, leave the release draft and diagnose the failed
  job. Do not publish partial artifacts.
- If current release-control code can safely recover an immutable tag, fix that
  code on `main` and rerun the supported workflow dispatch for the same tag.
- If the attribution preflight fails with `changelog section is missing pull
  requests: [N]`, a pull request merged after Release Please built the release
  PR. The merge queue now catches this before the tag (the `ci-gate` step
  "Check that the changelog lists every pull request in the queued release").
  For a tag that already exists, add the pull request with a reason to
  `.github/releases/changelog-addenda.json` (read from main, never the tag),
  merge that, and rerun the workflow dispatch with `rebuild_tag` and
  `rebuild_sha`.
- If tagged product code or package contents are wrong, land a product fix and
  release a new version. Never move the existing tag.
- If a registry publish partially succeeds, inventory each exact package and
  version before retrying. Registries treat published versions as immutable.
- Record the tag, tag SHA, candidate run, desktop evidence, publish run, SDK run,
  and final distribution checks in the release handoff.

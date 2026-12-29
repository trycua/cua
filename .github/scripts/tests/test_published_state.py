"""A release step that cannot read what is published stops. It never goes on as
if nothing were published: that is how a feed loses entries, `latest` moves
backwards, or a release is skipped in a green run.

The steps run for real, against a fake `gh` whose releases are directories.
"""

import json
from pathlib import Path
import re
import sys

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_workflow_shell_safety import ROOT, execute, run_steps, step  # noqa: E402

# $FAIL is a regex on the arguments. $LOG gets every call.
GH = r"""
echo "$*" >> "$LOG"
if [ -n "${FAIL-}" ] && [[ "$*" =~ $FAIL ]]; then echo "HTTP 502: Bad Gateway" >&2; exit 1; fi
[ "$1" = release ] || { echo "unexpected: $*" >&2; exit 99; }
verb="$2" tag="$3"; shift 3
release="$RELEASES/$tag"
[ -d "$release" ] || { echo "release not found" >&2; exit 1; }
files=() patterns=() dir=. filter=.
while [ $# -gt 0 ]; do
  case "$1" in
    --pattern) patterns+=("$2"); shift ;;
    --dir) dir="$2"; shift ;;
    --jq) filter="$2"; shift ;;
    --repo | --json) shift ;;
    --*) ;;
    *) files+=("$1") ;;
  esac
  shift
done
case "$verb" in
  view) ls "$release" | jq -R '{name: .}' | jq -s '{assets: .}' | jq -r "$filter" ;;
  download)
    found=0
    for pattern in "${patterns[@]}"; do
      for f in "$release"/$pattern; do [ ! -f "$f" ] || { mkdir -p "$dir"; cp "$f" "$dir/"; found=1; }; done
    done
    [ $found = 1 ] || { echo "no assets match the file pattern" >&2; exit 1; } ;;
  upload) cp "${files[@]}" "$release/" ;;
  delete-asset) rm "$release/${files[0]}" ;;
esac
"""


@pytest.fixture
def run(tmp_path):
    (tmp_path / ".github").symlink_to(ROOT / ".github")
    (tmp_path / "scripts").symlink_to(ROOT / "scripts")
    (tmp_path / "releases").mkdir()

    def go(found: dict, values: dict | None = None, tools: dict | None = None, **env: str):
        log = tmp_path / "log"
        log.write_text("")
        return execute(
            found, tmp_path, values, {"gh": GH, "sleep": "exit 0", **(tools or {})},
            GITHUB_WORKSPACE=str(tmp_path), RELEASES=str(tmp_path / "releases"), LOG=str(log), **env,
        )
    return go


def publish(tmp_path: Path, tag: str, files: dict[str, str]) -> Path:
    release = tmp_path / "releases" / tag
    release.mkdir(exist_ok=True)
    for name, content in files.items():
        (release / name).write_text(content)
    return release


# --- download_published_assets.sh ---

DOWNLOAD = {"run": ".github/scripts/download_published_assets.sh feeds got 'latest*.yml' paused.xml"}


def test_download_takes_what_exists_and_accepts_what_does_not(tmp_path, run) -> None:
    result, _ = run(DOWNLOAD)
    assert result.returncode == 0, "no release yet: " + result.stderr
    assert list((tmp_path / "got").iterdir()) == []

    publish(tmp_path, "feeds", {"latest.yml": "a", "latest-linux.yml": "b", "other.yml": "c"})
    result, _ = run(DOWNLOAD)
    assert result.returncode == 0, result.stderr
    assert {p.name for p in (tmp_path / "got").iterdir()} == {"latest.yml", "latest-linux.yml"}


@pytest.mark.parametrize("fail", ["release view", "--pattern paused.xml"])
def test_download_fails_when_github_does_not_answer(tmp_path, run, fail) -> None:
    publish(tmp_path, "feeds", {"latest.yml": "a", "paused.xml": "held"})
    result, _ = run(DOWNLOAD, FAIL=fail)
    assert result.returncode != 0
    assert "::error::" in result.stderr and "HTTP 502" in result.stderr


def test_no_step_reads_a_failed_release_download_as_no_asset() -> None:
    masked = re.compile(r"gh release download(?:[^\n]|\\\n)*\|\| *(?:true|echo|:)")
    assert masked.search("gh release download t \\\n  --dir d 2>/dev/null || true")
    # These two jobs may check out an older commit, which does not have
    # download_published_assets.sh. Their appcast is merged with the live one
    # again by feed_monotonic.py before it is published, and that fails closed.
    allowed = {"cd-cua-spaces.yml:build-macos:Sparkle appcast",
               "cd-cua-spaces.yml:electron-mac:Sparkle appcast (cutover, the Electron app)"}
    found = {label for label, _, script in run_steps() if masked.search(script)}
    assert found <= allowed, found


# --- release-rollout.yml ---

def test_rollout_stops_when_the_paused_appcast_cannot_be_read(tmp_path, run) -> None:
    fetch = step("release-rollout.yml", "rollout", "Fetch the feeds")
    release = publish(tmp_path, "cua-spaces-latest", {"latest.yml": "a"})
    assert run(fetch, TAG="cua-spaces-latest")[0].returncode == 0
    (release / "cua-spaces-appcast-paused.xml").write_text("held")
    result, _ = run(fetch, TAG="cua-spaces-latest", FAIL="download.*paused")
    assert result.returncode != 0


@pytest.mark.parametrize("stage,first,second", [
    ("pause", "cua-spaces-appcast-paused.xml", "cua-spaces-appcast.xml"),
    ("100", "cua-spaces-appcast.xml", "cua-spaces-appcast-paused.xml"),
])
def test_rollout_saves_a_moved_item_before_it_removes_it(tmp_path, run, stage, first, second) -> None:
    upload = step("release-rollout.yml", "rollout", "Upload the feeds")
    release = publish(tmp_path, "cua-spaces-latest", {first: "old", second: "old"})
    out = tmp_path / "out"
    out.mkdir()
    for name in (first, second):
        (out / name).write_text("new")
    (out / "deletions.txt").write_text("")
    values = {"inputs.stage": stage}

    result, _ = run(upload, values, TAG="cua-spaces-latest", FAIL=f"upload .*{re.escape(first)}")
    assert result.returncode != 0
    assert (release / second).read_text() == "old", "removed from one appcast before the other had it"

    result, _ = run(upload, values, TAG="cua-spaces-latest")
    assert result.returncode == 0, result.stderr
    assert (release / first).read_text() == (release / second).read_text() == "new"
    uploads = [c for c in (tmp_path / "log").read_text().splitlines() if c.startswith("release upload")]
    assert [first in uploads[0], second in uploads[1], len(uploads)] == [True, True, 2]


def test_rollout_deletes_only_after_the_uploads(tmp_path, run) -> None:
    upload = step("release-rollout.yml", "rollout", "Upload the feeds")
    release = publish(tmp_path, "cua-spaces-latest", {"cua-spaces-appcast-paused.xml": "held"})
    out = tmp_path / "out"
    out.mkdir()
    (out / "cua-spaces-appcast.xml").write_text("resumed")
    (out / "deletions.txt").write_text("cua-spaces-appcast-paused.xml\n")
    values = {"inputs.stage": "10"}
    assert run(upload, values, TAG="cua-spaces-latest", FAIL="release upload")[0].returncode != 0
    assert (release / "cua-spaces-appcast-paused.xml").exists()
    result, _ = run(upload, values, TAG="cua-spaces-latest")
    assert result.returncode == 0, result.stderr
    assert [p.name for p in release.iterdir()] == ["cua-spaces-appcast.xml"]


def test_a_hold_reason_is_text(tmp_path, run) -> None:
    hold = 'waiting for "0.40" $(touch owned)'
    python = """
while [ $# -gt 0 ]; do [ "$1" != --hold ] || printf %s "$2" > seen; shift; done
echo '{"action":"hold"}'
"""
    result, output = run(
        step("release-rollout-auto.yml", "decide", "decide"),
        {"steps.hold.outputs.hold": hold}, {"python3": python},
    )
    assert result.returncode == 0, result.stderr
    assert (tmp_path / "seen").read_text() == hold and not (tmp_path / "owned").exists()
    assert "action=hold" in output


# --- cd-cua-sdk.yml, cd-cua-spaces.yml ---

SELECT_MANIFEST = r"""
case "$*" in
  *stamp_installers.py*)
    mkdir -p stamped
    for f in install.sh install.ps1 uninstall.sh uninstall.ps1; do echo new > stamped/$f; done ;;
  *"feed_monotonic.py select-manifest release-artifacts.json install-feed-publish/release-artifacts.json --component cli"*)
    case "$SELECT" in
      newer) mkdir -p install-feed-publish; echo merged > install-feed-publish/release-artifacts.json ;;
      older) ;;
      *) exit 1 ;;
    esac ;;
  *) echo "unexpected: $*" >&2; exit 99 ;;
esac
"""


def test_an_older_cli_release_does_not_replace_the_installer_feed(tmp_path, run) -> None:
    """The comparison is feed_monotonic.py's own, with its own tests. The step
    has to publish what it selected, or nothing."""
    update = step("cd-cua-sdk.yml", "publish", "Update the rolling installer manifest (cua-install-latest)")
    live = {"install.sh": "live", "release-artifacts.json": "live"}
    release = publish(tmp_path, "cua-install-latest", live)
    (tmp_path / "release-artifacts.json").write_text("this release")
    for selected, ok in (("older", True), ("error", False)):
        result, _ = run(update, tools={"python3": SELECT_MANIFEST}, SELECT=selected)
        assert (result.returncode == 0) is ok, result.stderr
        assert {p.name: p.read_text() for p in release.iterdir()} == live
    result, _ = run(update, tools={"python3": SELECT_MANIFEST}, SELECT="newer")
    assert result.returncode == 0, result.stderr
    assert (release / "release-artifacts.json").read_text() == "merged\n"
    assert (release / "install.sh").read_text() == "new\n"


@pytest.mark.parametrize("status,kept,ok", [
    ("200", True, True), ("404", False, True), ("503", False, False), ("000", False, False),
])
def test_cli_archives_are_repacked_only_when_pypi_says_the_version_is_new(tmp_path, run, status, kept, ok) -> None:
    script = step("cd-cua-sdk.yml", "publish", "Attach artifacts to the release")["run"]
    probe = script[script.index('if [ "$CANONICAL" = true ]; then\n  pypi='):script.index("python -m pip install --upgrade build")]
    publish(tmp_path, "cua-v1.0.0", {"cua-cli-1.0.0-linux.tar.gz": "published"})
    curl = f"printf {status}; [ {status} != 000 ]"
    result, _ = run({"run": probe + "\necho repack"}, tools={"curl": curl},
                    CANONICAL="true", VERSION="1.0.0", TAG="cua-v1.0.0")
    assert (result.returncode == 0) is ok, result.stderr
    assert ("repack" in result.stdout.splitlines()) is ok
    assert ("release download" in (tmp_path / "log").read_text()) is kept


def test_spaces_does_not_take_latest_when_the_releases_cannot_be_listed(run) -> None:
    script = step("cd-cua-spaces.yml", "installer-manifest", "Publish the release")["run"]
    end = "flags+=(--latest)\n"
    start = script.index('published="$(gh release list')
    block = script[start:script.index(end, start) + len(end)] + "fi"
    found = {"run": f'flags=()\n{block}\necho "flags=${{flags[*]}}"'}
    listing = "printf '%s\\n' cua-spaces-v0.38.0 cua-v9.9.9"
    for version, tools, flag in (("0.37.0", listing, "--latest=false"), ("0.39.0", listing, "--latest"),
                                 ("0.1.0", "exit 0", "--latest")):
        result, _ = run(found, tools={"gh": tools}, VERSION=version)
        assert f"flags={flag}\n" in result.stdout, result.stderr
    result, _ = run(found, tools={"gh": "exit 1"}, VERSION="0.37.0")
    assert result.returncode != 0 and "flags=" not in result.stdout


# --- other release workflows ---

def test_a_labelled_release_is_not_skipped_when_the_files_cannot_be_listed(run) -> None:
    script = next(s for label, _, s in run_steps() if label.startswith("release-on-merge.yml") and "CHANGED_FILES=" in s)
    start = script.index("CHANGED_FILES=")
    block = script[start:script.index("\nfi\n", start) + 4]
    env = {"PR_NUMBER": "1", "REPO": "trycua/cua"}
    result, _ = run({"run": block}, tools={"gh": "echo libs/a"}, **env)
    assert result.returncode == 0 and "No changed files" not in result.stdout
    result, _ = run({"run": block}, tools={"gh": "exit 1"}, **env)
    assert result.returncode != 0 and "No changed files" not in result.stdout


def test_no_step_counts_with_a_second_zero() -> None:
    """`grep -c` prints 0 and exits 1, so `|| echo 0` yields two lines and the
    `-eq 0` check after it errors instead of stopping an unsigned build."""
    masked = re.compile(r"grep -c[^\n|]*\|\| *echo")
    assert [label for label, _, script in run_steps() if masked.search(script)] == []


def test_requalify_stops_when_the_previous_manifest_cannot_be_read(tmp_path, run) -> None:
    previous = step("nightly-hyprland-plugin-requalify.yml", "detect", "Previous manifest")
    git = 'case "$1" in ls-remote) exit "$LS" ;; fetch) exit "$FETCH" ;; show) echo history ;; esac'
    for ls, fetch, ok, found in (("2", "1", True, False), ("128", "1", False, False),
                                 ("0", "1", False, False), ("0", "0", True, True)):
        result, _ = run(previous, tools={"git": git}, COMPAT_BRANCH="compat", LS=ls, FETCH=fetch)
        assert (result.returncode == 0) is ok, result.stderr
        assert (tmp_path / "detect/previous.json").exists() is found

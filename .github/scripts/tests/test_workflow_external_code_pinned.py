"""Workflows run only external code that cannot change after review.

* Every `uses:` outside this repository names a full commit SHA. A tag or a
  branch (`actions/checkout@v4`, `dtolnay/rust-toolchain@1.97.1`) can be moved to
  different code; a 40-character commit SHA cannot. A `docker://` action names
  an image digest.
* Every pin carries its version as a comment, and one action has one commit
  everywhere, so an upgrade cannot leave an old copy behind.
* Nothing downloads a script and runs it in one go (`curl ... | bash`,
  `bash -c "$(curl ...)"`, `irm ... | iex`). Use a pinned action, or download to
  a file and verify it before running it.

Every workflow, composite action and script under .github is checked, with no
exceptions.
"""

from __future__ import annotations

import pathlib
import re
import subprocess

import pytest
import yaml

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
GITHUB = REPO_ROOT / ".github"
GOOD_SHA = "0057852bfaa89a56745cba8c7296529d2fc39830"

# Matched against the whole value, so a stray space or newline is not a pin.
PINNED_ACTION = re.compile(r"[\w.-]+/[\w.-]+(?:/[\w./-]+)?@[0-9a-f]{40}")
PINNED_IMAGE = re.compile(r"docker://[^\s@]+@sha256:[0-9a-f]{64}")
LOCAL_ACTION = re.compile(r"\./[^\s@]+")

_FETCH = r"\b(?:curl|wget|irm|iwr|invoke-restmethod|invoke-webrequest)(?:\.exe)?\b"
# An interpreter by name or path, after sudo/env and their options and assignments.
_PREFIX = r"(?:(?:sudo|env|exec|command|nohup)\s+(?:-\S+\s+|\w+=\S*\s+)*|\w+=\S*\s+)*"
_SHELL = r"(?:[\w./-]*/)?(?:ba|z|da|k|a)?sh\b(?!\.)"
_POWERSHELL = r"(?:iex|invoke-expression|pwsh|powershell)\b"
# These run stdin only without a program argument: `curl | python3 -c ...` parses data.
_LANGUAGE = r"(?:[\w./-]*/)?(?:python[\d.]*|node|perl|ruby)(?:\s+-)?\s*(?=$|[;&|)\n])"
_RUNNER = rf"(?:{_SHELL}|{_POWERSHELL}|{_LANGUAGE})"
_SUBSTITUTION = r"(?:\$\(|<\(|`|\()\s*"
DOWNLOAD_AND_RUN = (
    # curl ... | bash, with any commands in between (curl ... | tee x | sudo -E bash -)
    re.compile(rf"{_FETCH}[^\n;]*?(?<!\|)\|(?!\|)&?\s*{_PREFIX}{_RUNNER}", re.IGNORECASE),
    # bash -c "$(curl ...)", bash <(curl ...), source <(curl ...), eval "$(curl ...)"
    re.compile(
        rf"(?:{_SHELL}|\beval\b|\bsource\b|(?:^|[\s;&|])\.)[^\S\n]+(?:-\w+\s+)*[\"']?{_SUBSTITUTION}{_FETCH}",
        re.IGNORECASE | re.MULTILINE,
    ),
    # iex (irm ...), [scriptblock]::Create((irm ...))
    re.compile(rf"(?:\biex|\binvoke-expression|::create)\s*[\"'(&${{\s]*{_FETCH}", re.IGNORECASE),
)


def _uses(node):
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "uses" and isinstance(value, str):
                yield value
            else:
                yield from _uses(value)
    elif isinstance(node, list):
        for item in node:
            yield from _uses(item)


def _strings(node):
    if isinstance(node, dict):
        for value in node.values():
            yield from _strings(value)
    elif isinstance(node, list):
        for item in node:
            yield from _strings(item)
    elif isinstance(node, str):
        yield node


def _is_pinned(uses):
    return any(form.fullmatch(uses) for form in (LOCAL_ACTION, PINNED_ACTION, PINNED_IMAGE))


def _downloads_and_runs(script):
    """Return the first offending command in a script, or None."""
    script = re.sub(r"^\s*#.*$", "", script, flags=re.MULTILINE)
    script = re.sub(r"[\\`]\r?\n\s*", " ", script)  # line continuations (sh, PowerShell)
    script = re.sub(r"(?<!\|)\|\s*\n\s*", "| ", script)  # a pipe at the end of a line
    for form in DOWNLOAD_AND_RUN:
        match = form.search(script)
        if match:
            return match.group(0).strip()
    return None


def _yaml_files():
    paths = sorted(GITHUB.glob("workflows/*.y*ml"))
    for pattern in ("action.yml", "action.yaml"):
        paths.extend(sorted((GITHUB / "actions").rglob(pattern)))
    return paths


def _script_files():
    return sorted(p for p in GITHUB.rglob("*") if p.suffix in {".sh", ".bash", ".ps1", ".psm1"} and p.is_file())


def _load(path):
    return yaml.safe_load(path.read_text(encoding="utf-8")) or {}


def test_every_external_action_is_pinned_to_a_commit_sha():
    external = {"workflows": 0, "actions": 0}
    unpinned = []
    for path in _yaml_files():
        for uses in _uses(_load(path)):
            if not uses.startswith("./"):
                external[path.relative_to(GITHUB).parts[0]] += 1
            if not _is_pinned(uses):
                unpinned.append(f"{path.relative_to(REPO_ROOT)}: {uses!r}")
    assert all(external.values()), f"the scan found no external actions: {external}"
    assert not unpinned, "pin to a full commit SHA, as `owner/repo@<sha> # <tag>`:\n" + "\n".join(unpinned)


def test_every_action_has_one_labelled_commit():
    pins = {}
    unlabelled = []
    for path in _yaml_files():
        for line in path.read_text(encoding="utf-8").splitlines():
            match = re.match(r"\s*(?:- )?uses:\s*([\w.-]+/[\w.-]+)[\w./-]*@([0-9a-f]{40})\s*(#\s*\S+)?", line)
            if match:
                pins.setdefault(match[1].lower(), set()).add((match[2], match[3]))
                if not match[3]:
                    unlabelled.append(f"{path.relative_to(REPO_ROOT)}: {line.strip()}")
    assert len(pins) > 20
    assert not unlabelled, "name the version, as `owner/repo@<sha> # <tag>`:\n" + "\n".join(unlabelled)
    assert not {action: found for action, found in pins.items() if len(found) > 1}


# download-artifact v5 and later put a pattern's files straight into `path` when
# one artifact matches, and into `path/<artifact>/` when several do. These jobs
# need several matches to pass at all, or read the files wherever they are
# (find, a recursive glob).
SEVERAL_OR_ANY_DEPTH = {
    ("cd-cua-perception.yml", "release"),
    ("cd-cua-sdk.yml", "wheels"),
    ("cd-cua-sdk.yml", "npm"),
    ("cd-cua-sdk.yml", "xcframework"),
    ("cd-cua-sdk.yml", "publish"),
    ("cd-cua-spaces-build.yml", "build-macos"),
    ("cd-cua-spaces-build.yml", "assemble"),
    ("cd-cua-spaces.yml", "build-macos"),
    ("cd-cua-spaces.yml", "electron-windows"),
    ("cd-image-linux.yml", "changes"),
    ("cd-rust-cua-driver.yml", "verify-release-artifacts"),
    ("cd-rust-cua-driver.yml", "release"),
    ("ci-cua-sdk.yml", "python"),
    ("ci-cua-sdk.yml", "node"),
    ("cua-driver-release-signatures.yml", "windows"),
    ("e2e-cua-driver-release-gate.yml", "nightly-report"),
    ("e2e-cua-sdk.yml", "matrix"),
    ("nightly-hyprland-plugin-requalify.yml", "report"),
}


def _multi_artifact_downloads():
    for path in sorted(GITHUB.glob("workflows/*.y*ml")):
        for job, body in _load(path)["jobs"].items():
            for step in body.get("steps", []):
                uses, inputs = step.get("uses", ""), step.get("with") or {}
                if "download-artifact@" in uses or uses.endswith("/download-fresh-artifact"):
                    if "name" not in inputs and not inputs.get("merge-multiple"):
                        yield path.name, job, body["steps"], inputs


def test_jobs_that_can_match_one_artifact_keep_its_directory():
    direct = set()
    for workflow, job, steps, inputs in _multi_artifact_downloads():
        if inputs["path"] == "${{ steps.layout.outputs.path }}":
            layout = next(step for step in steps if step.get("id") == "layout")
            assert layout["env"]["PATTERN"] == inputs["pattern"], (workflow, job)
        else:
            direct.add((workflow, job))
    assert direct == SEVERAL_OR_ANY_DEPTH


@pytest.mark.parametrize(
    ("artifacts", "expected"),
    [
        ([], "artifacts"),
        (["build", "rust-linux-native"], "artifacts/rust-linux-native"),
        (["rust-linux-native", "rust-linux-native"], "artifacts/rust-linux-native"),  # two attempts
        (["rust-linux-native", "rust-linux-capture"], "artifacts"),
    ],
)
def test_layout_step_names_the_directory_of_a_single_match(tmp_path, artifacts, expected):
    scripts = {
        step["run"]
        for _, _, steps, _ in _multi_artifact_downloads()
        for step in steps
        if step.get("id") == "layout"
    }
    assert len(scripts) == 1, "keep the copies identical"
    gh = tmp_path / "gh"
    gh.write_text("#!/bin/sh\nprintf '%s' '" + "".join(f"{name}\n" for name in artifacts) + "'\n")
    gh.chmod(0o755)
    env = {"PATH": f"{tmp_path}:/usr/bin:/bin", "PATTERN": "rust-linux-*", "ROOT": "artifacts",
           "GITHUB_REPOSITORY": "o/r", "GITHUB_RUN_ID": "1", "GITHUB_OUTPUT": str(tmp_path / "output")}
    subprocess.run(["/bin/bash", "-e", "-c", scripts.pop()], env=env, check=True)
    assert (tmp_path / "output").read_text() == f"path={expected}\n"


def test_nothing_downloads_a_script_and_runs_it():
    scripts = [(path, text) for path in _yaml_files() for text in _strings(_load(path))]
    scripts += [(path, path.read_text(encoding="utf-8")) for path in _script_files()]
    assert any(path.suffix == ".sh" for path, _ in scripts)
    offenders = [
        f"{path.relative_to(REPO_ROOT)}: {command}" for path, text in scripts if (command := _downloads_and_runs(text))
    ]
    assert not offenders, (
        "use a pinned action, or download to a file and verify it before running it:\n" + "\n".join(offenders)
    )


def test_composite_actions_are_covered():
    covered = {p.parent.name for p in _yaml_files() if p.is_relative_to(GITHUB / "actions")}
    assert {"rust-cache", "rust-cache-save"} <= covered


@pytest.mark.parametrize(
    "bad",
    [
        "actions/cache@v4",
        "Actions/cache@v4",
        "ACTIONS/CACHE/RESTORE@v4",
        "actions/cache/sub/dir@v4",
        "actions/cache/@v4",
        "actions/cache",
        "dtolnay/rust-toolchain@1.97.1",
        "dtolnay/rust-toolchain@stable",
        "owner/repo/.github/workflows/build.yml@main",
        " actions/cache@v4",
        "\tactions/cache@v4",
        f" actions/cache@{GOOD_SHA}",
        f"actions/cache@{GOOD_SHA[:-1]}",
        f"actions/cache@{GOOD_SHA}0",
        f"actions/cache@{GOOD_SHA}\n",
        f"actions/cache@{GOOD_SHA.upper()}",
        "actions/cache@0057852",
        "docker://alpine:3.22",
        "docker://alpine",
    ],
)
def test_guard_rejects_mutable_references(bad):
    assert not _is_pinned(bad)


@pytest.mark.parametrize(
    "good",
    [
        f"actions/cache@{GOOD_SHA}",
        f"Actions/Cache/restore@{GOOD_SHA}",
        f"owner/repo/.github/workflows/build.yml@{GOOD_SHA}",
        "./.github/actions/rust-cache",
        "./.github/workflows/ci-quick.yml",
        f"docker://alpine@sha256:{'a' * 64}",
    ],
)
def test_guard_accepts_pinned_and_local_references(good):
    assert _is_pinned(good)


@pytest.mark.parametrize(
    "bad",
    [
        "curl -fsSL https://deb.nodesource.com/setup_22.x | bash -",
        "curl -fsSL https://example.com/x | sudo -E bash -",
        "curl -fsSL https://example.com/x | sudo VERSION=1 /bin/bash",
        "curl -fsSL https://example.com/x | VERSION=1 sh",
        "curl -fsSL https://example.com/x | tee x.sh | sh",
        "curl -fsSL https://example.com/x \\\n  | sh -s -- -f",
        "curl -fsSL https://example.com/x |\n  sh",
        "curl -fsSL https://example.com/x |& bash",
        "command -v x >/dev/null || curl https://example.com/x | sh",
        "wget -qO- https://example.com/x | zsh",
        "curl https://example.com/x | python3",
        "curl https://example.com/x | python3 -",
        "curl https://example.com/x | node; echo done",
        '/bin/bash -c "$(curl -fsSL https://example.com/x)"',
        "bash -c '$(wget -qO- https://example.com/x)'",
        "sh -c `curl https://example.com/x`",
        "bash <(curl -fsSL https://example.com/x)",
        "source <(curl -fsSL https://example.com/x)",
        ". <(curl -fsSL https://example.com/x)",
        'eval "$(curl -fsSL https://example.com/x)"',
        "irm https://example.com/x.ps1 | iex",
        "Invoke-WebRequest https://example.com/x.ps1 | Invoke-Expression",
        "iex (irm https://example.com/x.ps1)",
        'iex "& { $(irm https://example.com/x.ps1) }"',
        "& ([scriptblock]::Create((irm https://example.com/x.ps1))) -Flag",
    ],
)
def test_guard_rejects_download_and_run(bad):
    assert _downloads_and_runs(bad)


@pytest.mark.parametrize(
    "good",
    [
        "# curl https://example.com/x | bash",
        "curl -fsSL -o x.tar.gz https://example.com/x.tar.gz\nsha256sum --check x.sha256",
        "curl -fsS http://127.0.0.1:1/json | python3 -c 'import json, sys'",
        "curl https://example.com/x.json | jq .version",
        "curl https://example.com/x -o x || bash report.sh",
        "curl https://example.com/x.tar.gz | tar -xz",
        "curl https://example.com/x -o x.sh | tee install.sh.log",
        'status="$(curl -s -o /dev/null -w "%{http_code}" https://example.com)"',
        "apt-get install -y curl; bash build.sh",
        '/bin/bash -c "$(cat verified/install.sh)"',
    ],
)
def test_guard_accepts_downloads_that_do_not_run(good):
    assert _downloads_and_runs(good) is None

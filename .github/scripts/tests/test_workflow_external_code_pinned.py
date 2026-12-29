"""Workflows run only external code that cannot change after review.

* Every `uses:` outside this repository names a full commit SHA. A tag or a
  branch (`actions/checkout@v4`, `dtolnay/rust-toolchain@1.97.1`) can be moved to
  different code; a 40-character commit SHA cannot. A `docker://` action names
  an image digest.
* Nothing downloads a script and runs it in one go (`curl ... | bash`,
  `bash -c "$(curl ...)"`, `irm ... | iex`). Use a pinned action, or download to
  a file and verify it before running it.

Every workflow, composite action and script under .github is checked, with no
exceptions.
"""

from __future__ import annotations

import pathlib
import re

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

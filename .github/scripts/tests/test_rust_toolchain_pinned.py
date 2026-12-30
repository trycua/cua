"""Rust jobs that run rustfmt or clippy must use a pinned toolchain.

`dtolnay/rust-toolchain@stable` installs whatever stable is today. When Rust
1.100.0 shipped, its rustfmt formatted `raw_client!` invocations differently,
so `cargo fmt --check` failed on every PR (and on main) with no code change.
Pin the compiler with the action's `toolchain: <x.y.z>` input, or use no install
step at all so rustup reads the workspace's `rust-toolchain.toml`.

The action itself is pinned to a commit in the history of its `master` branch,
as its README requires: the commits its version branches (`@1.97.1`) point to
are rewritten and later garbage-collected. A master commit has no default
toolchain, so every step names one.
"""

import re
import tomllib
from pathlib import Path

import pytest
import yaml


ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = sorted((ROOT / ".github/workflows").glob("*.yml"))

FLOATING_CHANNELS = {"stable", "beta", "nightly", "master"}
LINTS = re.compile(r"\bcargo\s+(\+\S+\s+)?(fmt|clippy)\b|\brustfmt\b|\bcargo-clippy\b")
FLOATING_RUN = re.compile(r"rustup\s+(default|update|toolchain\s+install)\s+(stable|beta|nightly)\b")
PINNED = re.compile(r"^(\d+\.\d+(\.\d+)?|(nightly|beta)-\d{4}-\d{2}-\d{2})$")


def _jobs():
    for path in WORKFLOWS:
        for name, job in (yaml.safe_load(path.read_text()).get("jobs") or {}).items():
            if isinstance(job, dict) and job.get("steps"):
                yield path.name, name, job["steps"]


def _channel(step):
    return str((step.get("with") or {}).get("toolchain") or "")


def _floating_installs(steps):
    found = []
    for step in steps:
        uses = step.get("uses") or ""
        if uses.startswith("dtolnay/rust-toolchain@"):
            channel = _channel(step)
            if channel in FLOATING_CHANNELS:
                found.append(f"{uses} (toolchain: {channel})")
        if FLOATING_RUN.search(step.get("run") or ""):
            found.append(step["run"].strip().splitlines()[0])
    return found


def _lints(steps):
    return any(LINTS.search(step.get("run") or "") for step in steps)


def test_every_install_step_names_its_toolchain():
    offenders = []
    steps_by_file = [(f"{wf}: job {job}", steps) for wf, job, steps in _jobs()]
    for path in sorted((ROOT / ".github/actions").glob("*/action.yml")):
        steps_by_file.append((path.parent.name, (yaml.safe_load(path.read_text()).get("runs") or {}).get("steps") or []))
    for where, steps in steps_by_file:
        for step in steps:
            if (step.get("uses") or "").startswith("dtolnay/rust-toolchain@") and not _channel(step):
                offenders.append(where)
    assert not offenders, "Pass `toolchain:` to dtolnay/rust-toolchain:\n" + "\n".join(offenders)


def test_no_rust_lint_job_uses_a_floating_toolchain():
    offenders = [
        f"{wf}: job {job}: {install}"
        for wf, job, steps in _jobs()
        if _lints(steps)
        for install in _floating_installs(steps)
    ]
    assert not offenders, (
        "These jobs run rustfmt/clippy on a floating Rust toolchain, so a new Rust release can "
        "break CI with no code change. Pass dtolnay/rust-toolchain a `toolchain:` matching the "
        "workspace's rust-toolchain.toml:\n" + "\n".join(offenders)
    )


def test_pinned_install_steps_match_the_workspace_toolchain():
    pinned = tomllib.loads((ROOT / "libs/cua/rust-toolchain.toml").read_text())["toolchain"]["channel"]
    mismatched = []
    for wf, job, steps in _jobs():
        if not _lints(steps):
            continue
        for step in steps:
            uses = step.get("uses") or ""
            if uses.startswith("dtolnay/rust-toolchain@"):
                channel = _channel(step)
                if PINNED.match(channel) and channel != pinned and not channel.startswith("nightly"):
                    mismatched.append(f"{wf}: job {job}: toolchain {channel}")
    assert not mismatched, f"Pin to {pinned} (libs/cua/rust-toolchain.toml):\n" + "\n".join(mismatched)


@pytest.mark.parametrize("path", sorted(ROOT.glob("**/rust-toolchain.toml"), key=str))
def test_rust_toolchain_files_pin_an_exact_channel(path):
    if any(part in {"node_modules", "target", ".worktrees"} for part in path.parts):
        pytest.skip("not tracked source")
    channel = tomllib.loads(path.read_text())["toolchain"]["channel"]
    assert PINNED.match(channel), f"{path.relative_to(ROOT)}: channel {channel!r} floats"


def test_cua_spacesd_workspace_pins_the_same_toolchain_as_libs_cua():
    cua = tomllib.loads((ROOT / "libs/cua/rust-toolchain.toml").read_text())["toolchain"]
    spacesd = tomllib.loads((ROOT / "libs/cua-spacesd/rust-toolchain.toml").read_text())["toolchain"]
    assert spacesd["channel"] == cua["channel"]
    assert {"rustfmt", "clippy"} <= set(spacesd["components"])


def _toolchain_dir(workdir: str) -> bool:
    """True if `workdir` (repo-relative) or a parent has a rust-toolchain.toml."""
    path = (ROOT / workdir).resolve()
    while path != ROOT.parent:
        if (path / "rust-toolchain.toml").exists():
            return True
        if path == ROOT:
            break
        path = path.parent
    return False


def test_cross_targets_are_installed_for_the_pinned_toolchain():
    """Cargo uses the toolchain pinned by rust-toolchain.toml, not whatever the
    workflow installed first. A target added to another toolchain (for example
    `toolchain: stable` with `targets:`) leaves the pinned one
    without that target's std: `error[E0463]: can't find crate for core`
    (cua-spacesd-v0.16.0 release run).

    So a step that adds targets must either install the pinned compiler
    itself (`toolchain: <x.y.z>` equal to libs/cua's pin), or run
    `rustup target add` from a directory governed by a rust-toolchain.toml
    (or name `--toolchain`).
    """
    pinned = tomllib.loads((ROOT / "libs/cua/rust-toolchain.toml").read_text())["toolchain"]["channel"]
    offenders = []
    for path in [*WORKFLOWS, *sorted((ROOT / ".github/actions").glob("*/action.yml"))]:
        doc = yaml.safe_load(path.read_text())
        groups = [j.get("steps") or [] for j in (doc.get("jobs") or {}).values() if isinstance(j, dict)]
        groups.append((doc.get("runs") or {}).get("steps") or [])
        for steps in groups:
            for step in steps:
                uses = step.get("uses") or ""
                with_ = step.get("with") or {}
                where = f"{path.relative_to(ROOT)}: {step.get('name') or uses or step.get('run', '')[:40]!r}"
                if uses.startswith("dtolnay/rust-toolchain@") and with_.get("targets"):
                    channel = _channel(step)
                    if channel != pinned:
                        offenders.append(f"{where}: installs {channel!r}, pinned toolchain is {pinned}")
                run = step.get("run") or ""
                if re.search(r"\brustup\s+target\s+add\b", run) and "--toolchain" not in run:
                    workdir = step.get("working-directory") or ""
                    cd = re.search(r"^\s*cd\s+(\S+)", run, re.M)
                    workdir = workdir or (cd.group(1) if cd else "")
                    if "${{" in workdir or not _toolchain_dir(workdir or "."):
                        offenders.append(f"{where}: `rustup target add` outside a rust-toolchain.toml directory")
    assert not offenders, (
        f"Bind cross targets to the pinned toolchain ({pinned}); see docstring:\n" + "\n".join(offenders)
    )

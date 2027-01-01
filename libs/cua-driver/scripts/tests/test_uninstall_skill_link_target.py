"""Release uninstall: agent skill symlinks go only when they name driver files.

This mirrors the target-ownership contract already asserted for the Antigravity
skill locations in ``test_uninstall_antigravity_skill_links.py``, extending it
to every skill location swept by the first loop in ``uninstall.sh`` (and the
matching reparse-point sweep in ``uninstall.ps1``). A user's own symlink that
happens to share the name ``cua-driver``/``cua-driver-rs`` but resolves outside
the driver's package home must survive the uninstall; only symlinks whose final
target sits inside the driver home (current or legacy) are ours to remove.
"""

import os

import pytest


# Skill locations swept by the first (target-unchecked) loop in uninstall.sh.
# These mirror libs/cua-driver/rust/crates/cua-driver/src/skills.rs.
SKILL_DIRS = [
    ".claude/skills",
    ".agents/skills",
    ".openclaw/skills",
    ".config/opencode/skills",
    ".gemini/skills",
    ".hermes/skills",
]

SKILL_NAMES = ["cua-driver", "cua-driver-rs"]


@pytest.mark.parametrize("skills_dir", SKILL_DIRS)
@pytest.mark.parametrize("name", SKILL_NAMES)
def test_driver_owned_skill_link_is_removed(release_install, skills_dir, name):
    f = release_install
    pack = f.home / f".cua-driver/skills/{name}"
    pack.mkdir(parents=True)
    link = f.home / skills_dir / name
    link.parent.mkdir(parents=True)
    link.symlink_to(pack)

    result = f.run()

    assert result.returncode == 0, result.stdout + result.stderr
    assert not link.is_symlink(), result.stdout


@pytest.mark.parametrize("skills_dir", SKILL_DIRS)
@pytest.mark.parametrize("name", SKILL_NAMES)
def test_hand_managed_skill_link_is_preserved(release_install, tmp_path, skills_dir, name):
    f = release_install
    own_copy = tmp_path / "work/my-skill"
    own_copy.mkdir(parents=True)
    link = f.home / skills_dir / name
    link.parent.mkdir(parents=True)
    link.symlink_to(own_copy)

    result = f.run()

    assert result.returncode == 0, result.stdout + result.stderr
    assert link.is_symlink(), result.stdout
    assert link.resolve() == own_copy.resolve()


@pytest.mark.parametrize("skills_dir", SKILL_DIRS)
@pytest.mark.parametrize("name", SKILL_NAMES)
def test_relative_skill_link_is_preserved(
    release_install, tmp_path, skills_dir, name
):
    # Ownership of a relative symlink cannot be proven from its raw target
    # (a leading `../` that happens to resolve into the driver home can also
    # be written by a user). The Rust `cua-driver skills install` path always
    # writes an absolute target, so fail-closed here: leave the link alone.
    f = release_install
    own_copy = tmp_path / "work/my-skill"
    own_copy.mkdir(parents=True)
    link = f.home / skills_dir / name
    link.parent.mkdir(parents=True)
    rel = os.path.relpath(own_copy, link.parent)
    link.symlink_to(rel)

    result = f.run()

    assert result.returncode == 0, result.stdout + result.stderr
    assert link.is_symlink(), result.stdout
    assert link.resolve() == own_copy.resolve()


@pytest.mark.parametrize("skills_dir", SKILL_DIRS)
@pytest.mark.parametrize("name", SKILL_NAMES)
def test_broken_hand_managed_skill_link_is_preserved(
    release_install, tmp_path, skills_dir, name
):
    f = release_install
    missing = tmp_path / "missing/target"
    link = f.home / skills_dir / name
    link.parent.mkdir(parents=True)
    link.symlink_to(missing)

    result = f.run()

    assert result.returncode == 0, result.stdout + result.stderr
    assert link.is_symlink(), result.stdout


@pytest.mark.parametrize("skills_dir", SKILL_DIRS)
@pytest.mark.parametrize("name", SKILL_NAMES)
def test_real_directory_is_preserved(release_install, skills_dir, name):
    f = release_install
    real_dir = f.home / skills_dir / name
    real_dir.mkdir(parents=True)
    keepsake = real_dir / "NOTES.md"
    keepsake.write_text("hand-managed\n", encoding="utf-8")

    result = f.run()

    assert result.returncode == 0, result.stdout + result.stderr
    assert real_dir.is_dir(), result.stdout
    assert not real_dir.is_symlink(), result.stdout
    assert keepsake.read_text(encoding="utf-8") == "hand-managed\n"


@pytest.mark.parametrize("skills_dir", SKILL_DIRS)
@pytest.mark.parametrize("name", SKILL_NAMES)
def test_legacy_home_owned_skill_link_is_removed(release_install, skills_dir, name):
    f = release_install
    legacy_pack = f.home / f".cua-driver-rs/skills/{name}"
    legacy_pack.mkdir(parents=True)
    link = f.home / skills_dir / name
    link.parent.mkdir(parents=True)
    link.symlink_to(legacy_pack)

    result = f.run()

    assert result.returncode == 0, result.stdout + result.stderr
    assert not link.is_symlink(), result.stdout

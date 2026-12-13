from __future__ import annotations

import filecmp
import json
from pathlib import Path
import re
import sys

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / ".github/scripts"))

import package_openclaw_skill  # noqa: E402

SKILL = ROOT / "libs/cua-driver/rust/Skills/cua-driver"


def split(text: str) -> tuple[dict, str]:
    _, frontmatter, body = text.split("---\n", 2)
    return yaml.safe_load(frontmatter), body


def test_canonical_metadata_maps_strings_to_strings() -> None:
    frontmatter, _ = split((SKILL / "SKILL.md").read_text())
    assert frontmatter["metadata"]
    assert all(
        isinstance(key, str) and isinstance(value, str)
        for key, value in frontmatter["metadata"].items()
    )


def test_staged_skill_adds_only_a_native_openclaw_manifest(tmp_path: Path) -> None:
    destination = tmp_path / "cua-driver"
    package_openclaw_skill.stage(SKILL, destination)

    canonical_text = (SKILL / "SKILL.md").read_text()
    staged_text = (destination / "SKILL.md").read_text()
    canonical, canonical_body = split(canonical_text)
    staged, staged_body = split(staged_text)
    assert staged_body == canonical_body
    openclaw = staged["metadata"].pop("openclaw")
    assert staged == canonical
    assert openclaw["requires"] == {"bins": ["cua-driver"]}
    assert openclaw["homepage"] == "https://cua.ai/docs/cua-driver"
    assert all(variable["required"] is False for variable in openclaw["envVars"])

    # The release version site still matches exactly once in the staged copy.
    components = json.loads((ROOT / ".github/releases/components.json").read_text())
    pattern = next(
        site["pattern"]
        for component in components["components"].values()
        for site in component.get("buildVersionSites", [])
        if site["path"].endswith("Skills/cua-driver/SKILL.md")
    )
    assert len(re.findall(pattern, staged_text)) == 1

    comparison = filecmp.dircmp(SKILL, destination)
    assert comparison.left_only == comparison.right_only == []
    assert comparison.diff_files == ["SKILL.md"]


def test_refuses_a_canonical_skill_that_already_carries_openclaw() -> None:
    text = "---\nname: a\ndescription: d\nmetadata:\n  version: 1.0.0\n  openclaw:\n    x: 1\n---\nbody\n"
    with pytest.raises(ValueError, match="must not carry metadata.openclaw"):
        package_openclaw_skill.openclaw_skill(text)


def test_refuses_an_existing_destination(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="already exists"):
        package_openclaw_skill.stage(SKILL, tmp_path)

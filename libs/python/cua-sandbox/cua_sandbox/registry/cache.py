"""Local image cache at ~/.cua/cua-sandbox/images/."""

from __future__ import annotations

import json
import shutil
from pathlib import Path
from typing import Optional

from cua_sandbox._paths import cua_home
from cua_sandbox.registry.ref import is_digest, validate_parts

CACHE_ROOT = cua_home() / "cua-sandbox" / "images"


def _reference_dir(reference: str) -> str:
    """The directory name of a tag or digest.

    Windows does not allow a colon in a name. No tag can hold an "@", so a
    digest never shares a directory with a tag.
    """
    return "@" + reference.replace(":", "-") if is_digest(reference) else reference


def _reference_of(directory: str) -> str:
    """The tag or digest that :func:`_reference_dir` gave this name."""
    return directory[1:].replace("-", ":", 1) if directory.startswith("@") else directory


class ImageCache:
    """Manages locally cached VM/container images.

    Every path is checked before it is used: its parts must be valid OCI names
    and, with links resolved, it must be inside the cache root. ``ValueError``
    otherwise.
    """

    def __init__(self, root: Optional[Path] = None):
        self.root = root or CACHE_ROOT
        self.root.mkdir(parents=True, exist_ok=True)

    def _contained(self, path: Path) -> Path:
        root = self.root.resolve()
        resolved = path.resolve()
        if resolved == root or not resolved.is_relative_to(root):
            raise ValueError(f"{path} is outside the image cache {self.root}")
        return path

    def image_dir(self, registry: str, org: str, name: str, tag: str) -> Path:
        validate_parts(registry, org, name, tag)
        return self._contained(self.root / registry / org / name / _reference_dir(tag))

    def _manifest_path(self, registry: str, org: str, name: str, tag: str) -> Path:
        return self._contained(self.image_dir(registry, org, name, tag) / "manifest.json")

    def is_cached(self, registry: str, org: str, name: str, tag: str) -> bool:
        return self._manifest_path(registry, org, name, tag).exists()

    def save_manifest(self, registry: str, org: str, name: str, tag: str, manifest: dict) -> Path:
        p = self._manifest_path(registry, org, name, tag)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(json.dumps(manifest, indent=2))
        return p.parent

    def get_manifest(self, registry: str, org: str, name: str, tag: str) -> Optional[dict]:
        p = self._manifest_path(registry, org, name, tag)
        if p.exists():
            return json.loads(p.read_text())
        return None

    def list_images(self) -> list[dict]:
        images = []
        for p in self.root.rglob("manifest.json"):
            parts = p.relative_to(self.root).parts[:-1]
            if len(parts) < 4:
                continue
            registry, org, *name_parts, directory = parts
            name, tag = "/".join(name_parts), _reference_of(directory)
            try:
                if self._manifest_path(registry, org, name, tag) != p:
                    continue
            except ValueError:
                continue  # not an entry of this cache
            images.append(
                {"registry": registry, "org": org, "name": name, "tag": tag, "path": str(p.parent)}
            )
        return images

    def remove(self, registry: str, org: str, name: str, tag: str) -> bool:
        d = self.image_dir(registry, org, name, tag)
        if d.exists():
            shutil.rmtree(d)
            return True
        return False

"""The image cache never reads, writes or deletes outside its root."""

from __future__ import annotations

import os

import pytest
from cua_sandbox.registry.cache import ImageCache

IMAGE = ("ghcr.io", "acme", "desktop", "v2")
DIGEST = "sha256:" + "a" * 64
MANIFEST = {"layers": []}

OPERATIONS = {
    "image_dir": lambda cache, parts: cache.image_dir(*parts),
    "is_cached": lambda cache, parts: cache.is_cached(*parts),
    "save_manifest": lambda cache, parts: cache.save_manifest(*parts, MANIFEST),
    "get_manifest": lambda cache, parts: cache.get_manifest(*parts),
    "remove": lambda cache, parts: cache.remove(*parts),
}
each_operation = pytest.mark.parametrize("operation", OPERATIONS.values(), ids=OPERATIONS)


@pytest.fixture
def cache(tmp_path):
    return ImageCache(tmp_path / "images")


@pytest.fixture
def outside(tmp_path):
    """A directory next to the cache that looks like a cached image."""
    directory = tmp_path / "outside"
    directory.mkdir()
    (directory / "manifest.json").write_text('{"keep": true}')
    return directory


def assert_untouched(outside):
    assert [p.name for p in outside.iterdir()] == ["manifest.json"]
    assert (outside / "manifest.json").read_text() == '{"keep": true}'


@pytest.mark.parametrize(
    "parts", [IMAGE, (*IMAGE[:3], DIGEST), ("localhost:5000", "acme", "team/desktop", "v2")]
)
def test_an_image_is_saved_listed_and_removed(cache, parts):
    assert not cache.is_cached(*parts) and cache.get_manifest(*parts) is None
    path = cache.save_manifest(*parts, MANIFEST)
    assert path == cache.image_dir(*parts) and path.is_relative_to(cache.root)
    assert cache.is_cached(*parts) and cache.get_manifest(*parts) == MANIFEST
    [image] = cache.list_images()
    assert image.pop("path") == str(path)
    assert tuple(image.values()) == parts
    assert cache.remove(*parts) and not cache.remove(*parts)
    assert cache.list_images() == []


def test_a_digest_and_a_similar_tag_are_kept_apart(cache):
    tag = DIGEST.replace(":", "-")
    digest_dir = cache.image_dir(*IMAGE[:3], DIGEST)
    assert digest_dir != cache.image_dir(*IMAGE[:3], tag)
    assert ":" not in digest_dir.name


@each_operation
@pytest.mark.parametrize("index", range(4))
@pytest.mark.parametrize(
    "value", ["..", ".", "", "/", "/etc", "../../..", "a/../..", "a\0b", "a\\b"]
)
def test_an_unsafe_part_is_refused(cache, outside, operation, index, value):
    parts = list(IMAGE)
    parts[index] = value
    with pytest.raises(ValueError, match="Invalid image reference"):
        operation(cache, parts)
    assert list(cache.root.iterdir()) == []
    assert_untouched(outside)


@each_operation
@pytest.mark.parametrize("depth", range(1, 5))
@pytest.mark.skipif(os.name != "posix", reason="needs symlinks")
def test_a_link_out_of_the_cache_is_refused(cache, outside, operation, depth):
    link = cache.root.joinpath(*IMAGE[:depth])
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(outside, target_is_directory=True)
    with pytest.raises(ValueError, match="outside the image cache"):
        operation(cache, IMAGE)
    assert cache.list_images() == []
    assert_untouched(outside)


@pytest.mark.skipif(os.name != "posix", reason="needs symlinks")
def test_a_linked_manifest_is_not_followed_out_of_the_cache(cache, outside):
    directory = cache.image_dir(*IMAGE)
    directory.mkdir(parents=True)
    (directory / "manifest.json").symlink_to(outside / "manifest.json")
    for name in ("is_cached", "save_manifest", "get_manifest"):
        with pytest.raises(ValueError, match="outside the image cache"):
            OPERATIONS[name](cache, IMAGE)
    assert cache.list_images() == []
    assert cache.remove(*IMAGE)  # removes the link, not its target
    assert_untouched(outside)


@pytest.mark.skipif(os.name != "posix", reason="needs symlinks")
def test_the_root_itself_may_be_a_link(tmp_path):
    (tmp_path / "disk").mkdir()
    (tmp_path / "images").symlink_to(tmp_path / "disk", target_is_directory=True)
    cache = ImageCache(tmp_path / "images")
    cache.save_manifest(*IMAGE, MANIFEST)
    assert cache.get_manifest(*IMAGE) == MANIFEST
    assert len(cache.list_images()) == 1

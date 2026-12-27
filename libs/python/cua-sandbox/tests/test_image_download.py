"""Downloaded images: nothing in a URL or an archive decides a path."""

from __future__ import annotations

import stat
import zipfile
from pathlib import Path

import pytest
from cua_sandbox import image as image_mod
from cua_sandbox.image import Image

from ._disks import overlay_of, qcow2

ZIP_URL = "https://example.test/x/Ubuntu.qcow2.zip?sig=a"


@pytest.fixture
def serve(monkeypatch, tmp_path):
    """Serve bytes, or a zip of ``(name or ZipInfo, bytes)`` members."""
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    fetched: list[str] = []

    def configure(content):
        def retrieve(url, dest):
            fetched.append(url)
            if isinstance(content, bytes):
                Path(dest).write_bytes(content)
                return
            with zipfile.ZipFile(dest, "w") as zf:
                for name, data in content:
                    zf.writestr(name, data)

        monkeypatch.setattr("urllib.request.urlretrieve", retrieve)
        return fetched

    return configure


def _cached() -> list[Path]:
    return [p for p in image_mod._image_cache().rglob("*") if not p.is_dir()]


@pytest.mark.parametrize(
    "name",
    [
        "Ubuntu.qcow2",
        "a,file=/etc/passwd.img",
        "$(cmd);.img",
        "`id`.raw",
        "it's.img",
        "dir with space/x\n.qcow2",
    ],
)
def test_the_archive_does_not_name_the_disk(serve, name):
    fetched = serve([("__MACOSX/._Ubuntu.qcow2", b"meta"), ("README", b"hi"), (name, qcow2())])
    path = Path(Image.from_file(ZIP_URL)._disk_path)
    assert path.name == "disk.qcow2" and path.read_bytes() == qcow2()
    assert path.parent.parent == image_mod._image_cache() and len(path.parent.name) == 64
    assert _cached() == [path]
    assert Image.from_file(ZIP_URL)._disk_path == str(path) and len(fetched) == 1


def _symlink() -> zipfile.ZipInfo:
    info = zipfile.ZipInfo("disk.qcow2")
    info.external_attr = (stat.S_IFLNK | 0o777) << 16
    return info


@pytest.mark.parametrize(
    "name",
    ["../evil.img", "a/../../evil.img", "/etc/evil.img", "..\\evil.img", "C:/evil.img", _symlink()],
)
def test_an_archive_that_leaves_its_directory_is_refused(serve, tmp_path, name):
    serve([(name, qcow2()), ("disk.img", qcow2())])
    with pytest.raises(ValueError, match="Unsafe archive member"):
        Image.from_file(ZIP_URL)
    assert _cached() == [] and not list(tmp_path.rglob("evil*"))


def test_an_archive_needs_exactly_one_disk(serve):
    serve([("a.img", qcow2()), ("b.qcow2", qcow2())])
    with pytest.raises(ValueError, match="2 disk images"):
        Image.from_file(ZIP_URL)
    serve([("a.txt", b"x")])
    with pytest.raises(FileNotFoundError, match="No disk image"):
        Image.from_file(ZIP_URL)


@pytest.mark.parametrize("zipped", [False, True])
def test_a_refused_image_never_gets_into_the_cache(serve, zipped):
    bad = overlay_of("/etc/passwd", "raw")
    serve([("disk.qcow2", bad)] if zipped else bad)
    with pytest.raises(ValueError, match="backing file"):
        Image.from_file(ZIP_URL if zipped else "https://example.test/disk.qcow2")
    assert _cached() == []


@pytest.mark.parametrize(
    "url, content, name",
    [
        ("https://example.test/a%2Cb=c.img?x=/../y", b"raw disk", "disk.raw"),
        ("https://example.test/win.iso", b"iso", "disk.iso"),
        ("https://example.test/noble-arm64.img", qcow2(), "disk-aarch64.qcow2"),
        ("https://example.test/noble-amd64.img", qcow2(), "disk-x86_64.qcow2"),
    ],
)
def test_the_cached_name_is_generated(serve, url, content, name):
    fetched = serve(content)
    path = Image.from_file(url)._disk_path
    assert Path(path).name == name
    assert Image.from_file(url)._disk_path == path and len(fetched) == 1


def test_a_cached_image_is_checked_again(serve):
    serve(qcow2())
    url = "https://example.test/disk.qcow2"
    Path(Image.from_file(url)._disk_path).write_bytes(overlay_of("/etc/passwd", "raw"))
    with pytest.raises(ValueError, match="backing file"):
        Image.from_file(url)

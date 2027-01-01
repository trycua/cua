"""Downloaded images: nothing in a URL or an archive decides a path."""

from __future__ import annotations

import email.message
import hashlib
import io
import os
import stat
import urllib.request
import urllib.response
import zipfile
from pathlib import Path

import pytest
from cua_sandbox import _atomic
from cua_sandbox import image as image_mod
from cua_sandbox._paths import cua_home
from cua_sandbox.builder import cache
from cua_sandbox.image import Image

from ._disks import overlay_of, qcow2

ZIP_URL = "https://example.test/x/Ubuntu.qcow2.zip?sig=a"


@pytest.fixture
def serve(monkeypatch, tmp_path):
    """Serve bytes, or a zip of ``(name or ZipInfo, bytes)`` members."""
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    fetched: list[str] = []

    def configure(content, *, redirects=None, length=None):
        if not isinstance(content, bytes):
            archive = io.BytesIO()
            with zipfile.ZipFile(archive, "w") as zf:
                for name, data in content:
                    zf.writestr(name, data)
            content = archive.getvalue()

        def answer(handler, request):
            url = request.full_url
            fetched.append(url)
            headers = email.message.Message()
            target = (redirects or {}).get(url)
            if target:
                headers["Location"] = target
            headers["Content-Length"] = str(0 if target else length or len(content))
            body = io.BytesIO(b"" if target else content)
            response = urllib.response.addinfourl(body, headers, url, 302 if target else 200)
            response.msg = "answer"
            return response

        # Below urllib's redirect handling, so that is what the tests run.
        monkeypatch.setattr(urllib.request.HTTPSHandler, "https_open", answer)
        monkeypatch.setattr(urllib.request.HTTPHandler, "http_open", answer)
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


URL = "https://example.test/disk.qcow2"


@pytest.mark.parametrize("url", ["http://example.test/disk.qcow2", "HTTP://example.test/d.img"])
def test_plain_http_is_refused_before_anything_is_sent(serve, url):
    fetched = serve(qcow2())
    with pytest.raises(ValueError, match="insecure connection"):
        Image.from_file(url)
    assert fetched == [] and _cached() == []


def test_the_credentials_of_a_url_are_not_shown(serve, caplog):
    caplog.set_level("DEBUG")
    signed = "https://example.test/disk.qcow2?X-Amz-Signature=s3cret"
    hop = "http://me:s3cret@cdn.example.test/disk?sig=s3cret"
    shown = []
    serve(qcow2(), length=1 << 20)
    with pytest.raises(RuntimeError, match="ended after") as error:
        Image.from_file(signed)
    shown.append(str(error.value))
    serve(qcow2(), redirects={signed: hop})
    with pytest.raises(ValueError, match="insecure connection") as error:
        Image.from_file(signed)
    shown.append(str(error.value))
    serve(qcow2())
    with pytest.raises(ValueError, match="does not match its sha256") as error:
        Image.from_file(signed, sha256="0" * 64)
    shown.append(str(error.value))
    Image.from_file(signed)
    shown.append(caplog.text)
    for text in shown:
        assert "example.test/disk" in text and "s3cret" not in text


def test_a_redirect_to_http_is_refused(serve):
    hop, plain = "https://cdn.example.test/disk", "http://cdn.example.test/disk"
    fetched = serve(qcow2(), redirects={URL: hop, hop: plain})
    with pytest.raises(ValueError, match="insecure connection"):
        Image.from_file(URL)
    assert fetched == [URL, hop] and _cached() == []


def test_a_redirect_to_https_is_followed(serve):
    hop = "https://cdn.example.test/disk"
    fetched = serve(qcow2(), redirects={URL: hop})
    assert Path(Image.from_file(URL)._disk_path).read_bytes() == qcow2()
    assert fetched == [URL, hop]


def test_a_download_that_ends_early_is_refused(serve):
    serve(qcow2(), length=1 << 20)
    with pytest.raises(RuntimeError, match="ended after"):
        Image.from_file(URL)
    assert _cached() == []


@pytest.mark.parametrize("sha256", ["", "abc", "g" * 64])
def test_a_malformed_sha256_is_refused(serve, sha256):
    fetched = serve(qcow2())
    with pytest.raises(ValueError, match="Invalid sha256"):
        Image.from_file(URL, sha256=sha256)
    assert fetched == []


@pytest.mark.parametrize("zipped", [False, True])
def test_a_download_has_to_match_its_sha256(serve, monkeypatch, zipped):
    url = ZIP_URL if zipped else URL
    served = []
    real = image_mod._fetch
    monkeypatch.setattr(image_mod, "_fetch", lambda *a: served.append(real(*a)) or served[-1])
    serve([("disk.qcow2", qcow2())] if zipped else qcow2())

    with pytest.raises(ValueError, match="does not match its sha256"):
        Image.from_file(url, sha256="0" * 64)
    assert _cached() == []

    path = Image.from_file(url, sha256=served[0].upper())._disk_path
    assert Path(path).read_bytes() == qcow2()
    assert Image.from_file(url, sha256=f"sha256:{served[0]}")._disk_path == path
    assert len(served) == 2
    # The digest is in the cache key: without it, the entry is another one.
    assert Image.from_file(url)._disk_path != path

    Path(path).write_bytes(qcow2(size=1 << 31))
    with pytest.raises(ValueError, match="changed after its sha256 was verified"):
        Image.from_file(url, sha256=served[0])


@pytest.fixture
def hashed(monkeypatch):
    """The files hashed in full, with every file as large as a real disk."""
    files: list[Path] = []
    real = _atomic.sha256_file

    def sha256_file(path):
        files.append(Path(path))
        return real(path)

    monkeypatch.setattr(_atomic, "sha256_file", sha256_file)
    monkeypatch.setattr(cache, "sha256_file", sha256_file)
    monkeypatch.setattr(cache, "_ALWAYS_HASH_BYTES", 0)
    return files


def test_a_verified_disk_is_hashed_again_only_when_it_changed(serve, hashed):
    raw = qcow2()
    digest = hashlib.sha256(raw).hexdigest()
    serve(raw)
    path = Path(Image.from_file(URL, sha256=digest)._disk_path)
    hashed.clear()
    for _ in range(3):
        assert Image.from_file(URL, sha256=digest)._disk_path == str(path)
    assert len(hashed) == 1

    before = path.stat()
    changed = qcow2(size=1 << 31)
    assert len(changed) == len(raw)
    path.write_bytes(changed)
    if os.name == "posix":  # the change time still tells
        os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
    for _ in range(2):
        with pytest.raises(ValueError, match="changed after its sha256 was verified"):
            Image.from_file(URL, sha256=digest)
    assert len(hashed) == 2


def test_a_verified_disk_is_used_when_its_digest_cannot_be_remembered(serve, hashed):
    raw = qcow2()
    digest = hashlib.sha256(raw).hexdigest()
    serve(raw)
    path = Image.from_file(URL, sha256=digest)._disk_path
    (cua_home() / "cua-sandbox" / "digests").write_text("not a directory")
    hashed.clear()
    for _ in range(2):
        assert Image.from_file(URL, sha256=digest)._disk_path == path
    assert len(hashed) == 2


def test_a_cached_image_without_its_verified_digest_is_refused(serve):
    raw = qcow2()
    digest = hashlib.sha256(raw).hexdigest()
    fetched = serve(raw)
    path = Path(Image.from_file(URL, sha256=digest)._disk_path)
    verified = path.parent / "verified.sha256"
    assert verified.exists()
    verified.unlink()
    with pytest.raises(ValueError, match="could not be read"):
        Image.from_file(URL, sha256=digest)
    assert fetched == [URL]


def test_a_disk_an_older_version_downloaded_is_not_used(serve):
    old = image_mod._image_cache() / hashlib.sha256(URL.encode()).hexdigest() / "disk.qcow2"
    old.parent.mkdir(parents=True)
    old.write_bytes(qcow2(size=1 << 31))
    fetched = serve(qcow2())
    assert Path(Image.from_file(URL)._disk_path).read_bytes() == qcow2()
    assert fetched == [URL]


def test_a_local_disk_has_to_match_its_sha256(tmp_path):
    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    good = hashlib.sha256(qcow2()).hexdigest()
    assert Image.from_file(str(disk), sha256=good)._disk_path == str(disk)
    with pytest.raises(ValueError, match="does not match its sha256"):
        Image.from_file(str(disk), sha256="0" * 64)

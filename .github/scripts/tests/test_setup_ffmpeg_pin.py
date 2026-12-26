"""Windows CI installs one reviewed FFmpeg build, never whatever is newest.

A floating version, or a checksum fetched from the host that serves the
archive, lets a changed upstream file run on our runners. The version and its
digest are both written in the script, and nothing else can install FFmpeg.
"""

from __future__ import annotations

import pathlib
import re

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
SCRIPT = REPO_ROOT / "scripts/ci/windows/setup-ffmpeg.ps1"
VERSION = "9.1"
SHA256 = "b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd"


def _code() -> str:
    lines = SCRIPT.read_text(encoding="utf-8").splitlines()
    return "\n".join(line for line in lines if not line.lstrip().startswith("#"))


def _assigned(name: str) -> list[str]:
    return re.findall(rf"^\s*\${name}\s*=\s*(.+?)\s*$", _code(), re.MULTILINE)


def test_version_and_digest_are_literal_and_reviewed_together():
    # Each is assigned once, so nothing downloaded can replace it.
    assert _assigned("ffmpegVersion") == [f'"{VERSION}"']
    assert _assigned("expectedSha256") == [f'"{SHA256}"']


def test_the_only_download_is_the_pinned_archive():
    code = _code()
    assert _assigned("archiveName") == ['"ffmpeg-$ffmpegVersion-essentials_build.zip"']
    assert re.findall(r"https?://[^\s\"]+", code) == [
        "https://github.com/GyanD/codexffmpeg/releases/download/$ffmpegVersion/$archiveName"
    ]
    assert re.findall(r"Invoke-DownloadWithRetry -Uri (\S+)", code) == ["$archiveUri"]
    assert code.count("Invoke-WebRequest") == 1


def test_no_package_manager_or_remote_checksum_can_supply_ffmpeg():
    code = _code().lower()
    for floating in ("choco", "winget", "scoop", ".sha256", ".ver\"", "ffmpeg-release", "latest/"):
        assert floating not in code, floating


def test_the_archive_is_verified_before_it_is_unpacked():
    code = _code()
    mismatch = code.index("if ($actualSha256 -ne $expectedSha256)")
    refusal = code.index("throw", mismatch)
    assert code.index("Get-FileHash") < mismatch < refusal < code.index("Expand-Archive")


def test_ffmpeg_already_on_path_is_kept():
    assert re.search(
        r"if \(-not \(Test-FFmpegAvailable\)\) \{\s*Install-PinnedFFmpeg\s*\}", _code()
    )

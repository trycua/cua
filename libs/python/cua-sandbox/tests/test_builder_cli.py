"""``python -m cua_sandbox.builder``."""

from __future__ import annotations

import sys

from cua_sandbox import Image
from cua_sandbox.builder import __main__ as cli
from cua_sandbox.builder import cache


def test_info_counts_the_layers_of_a_built_image(tmp_path, monkeypatch, capsys):
    base, disk = tmp_path / "base.qcow2", tmp_path / "images" / "linux" / "disk.qcow2"
    disk.parent.mkdir(parents=True)
    base.write_bytes(b"base")
    disk.write_bytes(b"disk")
    image = Image.linux().run("true").run("false")
    inputs = cache.cache_inputs(image, base, disk_format="qcow2", arch="x86_64")
    cache.write_metadata(disk, inputs)

    monkeypatch.setattr(cli, "IMAGES_DIR", tmp_path / "images")
    monkeypatch.setattr(sys, "argv", ["builder", "info"])
    cli.main()
    assert "(2 layers)" in capsys.readouterr().out

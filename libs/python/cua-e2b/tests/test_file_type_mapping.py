"""Regression tests for map_file_type_str and WriteInfo.from_dict symlink handling."""

from __future__ import annotations

from e2b.sandbox.filesystem.filesystem import FileType, WriteInfo, map_file_type_str


class TestMapFileTypeStr:
    def test_file(self):
        assert map_file_type_str("file") == FileType.FILE

    def test_dir(self):
        assert map_file_type_str("dir") == FileType.DIR

    def test_symlink(self):
        assert map_file_type_str("symlink") == FileType.SYMLINK

    def test_unknown_returns_none(self):
        assert map_file_type_str("block") is None
        assert map_file_type_str("") is None

    def test_none_returns_none(self):
        assert map_file_type_str(None) is None


class TestWriteInfoFromDict:
    def test_symlink_type_preserved(self):
        payload = {"name": "link.txt", "path": "/tmp/link.txt", "type": "symlink"}
        info = WriteInfo.from_dict(payload)
        assert info.type == FileType.SYMLINK
        assert info.name == "link.txt"
        assert info.path == "/tmp/link.txt"

    def test_file_type(self):
        payload = {"name": "a.txt", "path": "/a.txt", "type": "file"}
        assert WriteInfo.from_dict(payload).type == FileType.FILE

    def test_dir_type(self):
        payload = {"name": "d", "path": "/d", "type": "dir"}
        assert WriteInfo.from_dict(payload).type == FileType.DIR

    def test_missing_type(self):
        payload = {"name": "x", "path": "/x"}
        assert WriteInfo.from_dict(payload).type is None

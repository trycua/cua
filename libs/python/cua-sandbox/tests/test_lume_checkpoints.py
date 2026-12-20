from __future__ import annotations

import httpx
import pytest
from cua_sandbox.image import Image
from cua_sandbox.runtime.lume import LumeRuntime


@pytest.mark.parametrize("status", ["stopped", "suspended"])
async def test_reused_base_has_an_unknown_creation_time(monkeypatch, status):
    async def get_vm(self, url):
        return httpx.Response(200, json={"status": status})

    monkeypatch.setattr(httpx.AsyncClient, "get", get_vm)
    checkpoint = await LumeRuntime().ensure_base(Image.macos(), "cua-base-macos")

    assert checkpoint.name == "cua-base-macos"
    assert checkpoint.created_at == 0.0


async def test_list_checkpoints_reports_an_unknown_creation_time(monkeypatch):
    runtime = LumeRuntime()

    async def fake_list():
        return [
            {"name": "cua-base-macos", "status": "stopped"},
            {"name": "cua-ckpt-one", "status": "stopped"},
            {"name": "ordinary", "status": "running"},
        ]

    monkeypatch.setattr(runtime, "list", fake_list)

    first = await runtime.list_checkpoints()
    second = await runtime.list_checkpoints()

    assert [checkpoint.name for checkpoint in first] == ["cua-base-macos", "cua-ckpt-one"]
    assert [checkpoint.created_at for checkpoint in first] == [0.0, 0.0]
    assert [checkpoint.created_at for checkpoint in second] == [0.0, 0.0]

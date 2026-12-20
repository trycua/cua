from __future__ import annotations

from cua_sandbox.runtime.lume import LumeRuntime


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

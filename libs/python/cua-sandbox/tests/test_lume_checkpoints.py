"""Tests for LumeRuntime checkpoint creation timestamps (trycua/cua#4954).

Hermetic: talks only to in-memory httpx transports or stubbed LumeRuntime.list,
never launches a VM or loads the native cua SDK library.
"""

from __future__ import annotations

import time
from typing import Callable

import httpx
import pytest
from cua_sandbox.image import Image
from cua_sandbox.runtime.base import CheckpointInfo
from cua_sandbox.runtime.lume import LumeRuntime


def _patch_httpx(
    monkeypatch: pytest.MonkeyPatch, handler: Callable[[httpx.Request], httpx.Response]
):
    transport = httpx.MockTransport(handler)
    real_async_client = httpx.AsyncClient

    def _client(*args, **kwargs):
        kwargs["transport"] = transport
        return real_async_client(*args, **kwargs)

    monkeypatch.setattr("cua_sandbox.runtime.lume.httpx.AsyncClient", _client)


async def test_list_checkpoints_is_deterministic_with_stubbed_list(monkeypatch):
    clock = [1_791_666_528.0]
    monkeypatch.setattr(time, "time", lambda: clock[0])

    async def fake_list(self):
        return [
            {"name": "cua-base-macos", "created_at": 1_700_000_000.5},
            {"name": "cua-ckpt-old", "createdAt": 1_700_001_234.0},
            {"name": "worker-1", "created_at": 1_700_009_999.0},
        ]

    monkeypatch.setattr(LumeRuntime, "list", fake_list)
    rt = LumeRuntime()

    first = await rt.list_checkpoints()
    clock[0] += 3600.0
    second = await rt.list_checkpoints()

    assert (
        first
        == second
        == [
            CheckpointInfo(name="cua-base-macos", runtime_type="lume", created_at=1_700_000_000.5),
            CheckpointInfo(name="cua-ckpt-old", runtime_type="lume", created_at=1_700_001_234.0),
        ]
    )


async def test_list_checkpoints_missing_timestamp_defaults_to_zero(monkeypatch):
    clock = [1_791_666_528.0]
    monkeypatch.setattr(time, "time", lambda: clock[0])

    async def fake_list(self):
        return [
            {"name": "cua-base-macos"},
            {"name": "cua-ckpt-old", "created_at": None},
        ]

    monkeypatch.setattr(LumeRuntime, "list", fake_list)
    rt = LumeRuntime()

    first = await rt.list_checkpoints()
    clock[0] += 120.5
    second = await rt.list_checkpoints()

    assert first == second
    assert [(c.name, c.created_at) for c in first] == [
        ("cua-base-macos", 0.0),
        ("cua-ckpt-old", 0.0),
    ]


async def test_list_and_list_checkpoints_read_created_at_from_http(monkeypatch):
    clock = [1_800_000_000.0]
    monkeypatch.setattr(time, "time", lambda: clock[0])

    payload = [
        {"name": "cua-base-abc", "status": "stopped", "createdAt": 1_700_000_000.25},
        {"name": "cua-ckpt-int", "status": "stopped", "created_at": 1_700_000_500},
        {"name": "cua-ckpt-iso", "status": "stopped", "createdAt": "2026-10-12T05:57:16Z"},
        {"name": "cua-ckpt-legacy", "status": "stopped"},
        {"name": "regular-vm", "status": "running", "createdAt": 1_700_000_999.0},
    ]

    def handler(request: httpx.Request) -> httpx.Response:
        assert request.method == "GET"
        assert request.url.path == "/lume/vms"
        return httpx.Response(200, json=payload)

    _patch_httpx(monkeypatch, handler)
    rt = LumeRuntime()

    vms = await rt.list()
    assert {v["name"]: v["created_at"] for v in vms} == {
        "cua-base-abc": 1_700_000_000.25,
        "cua-ckpt-int": 1_700_000_500.0,
        "cua-ckpt-iso": 1_791_784_636.0,
        "cua-ckpt-legacy": None,
        "regular-vm": 1_700_000_999.0,
    }

    first = await rt.list_checkpoints()
    clock[0] += 9999.0
    second = await rt.list_checkpoints()

    assert first == second
    assert [(c.name, c.created_at) for c in first] == [
        ("cua-base-abc", 1_700_000_000.25),
        ("cua-ckpt-int", 1_700_000_500.0),
        ("cua-ckpt-iso", 1_791_784_636.0),
        ("cua-ckpt-legacy", 0.0),
    ]


@pytest.mark.parametrize(
    "raw_value",
    [
        0,
        0.0,
        -42.5,
        True,
        False,
        float("nan"),
        float("inf"),
        float("-inf"),
        "",
        "   ",
        "not-a-timestamp",
        "1970-01-01T00:00:00Z",
        [1_700_000_000],
        {"ts": 1_700_000_000},
    ],
)
async def test_list_checkpoints_invalid_or_nonpositive_timestamps_default_to_zero(
    monkeypatch, raw_value
):
    async def fake_list(self):
        return [{"name": "cua-ckpt-bad", "createdAt": raw_value}]

    monkeypatch.setattr(LumeRuntime, "list", fake_list)
    [ckpt] = await LumeRuntime().list_checkpoints()
    assert ckpt.created_at == 0.0


async def test_list_checkpoints_precedence_and_iso_variants(monkeypatch):
    async def fake_list(self):
        return [
            # Explicit 0.0 in created_at is not overridden by createdAt.
            {"name": "cua-ckpt-zero", "created_at": 0.0, "createdAt": 1_700_000_000.0},
            # Explicit None in created_at falls through to createdAt.
            {"name": "cua-ckpt-none", "created_at": None, "createdAt": 1_700_000_000.0},
            {"name": "cua-ckpt-offset", "createdAt": "2026-10-12T07:57:16+02:00"},
            {"name": "cua-ckpt-frac", "createdAt": "2026-10-12T05:57:16.500000Z"},
            {"name": "cua-ckpt-naive", "createdAt": "2026-10-12T05:57:16"},
        ]

    monkeypatch.setattr(LumeRuntime, "list", fake_list)
    ckpts = await LumeRuntime().list_checkpoints()
    assert [(c.name, c.created_at) for c in ckpts] == [
        ("cua-ckpt-zero", 0.0),
        ("cua-ckpt-none", 1_700_000_000.0),
        ("cua-ckpt-offset", 1_791_784_636.0),
        ("cua-ckpt-frac", 1_791_784_636.5),
        ("cua-ckpt-naive", 1_791_784_636.0),
    ]


@pytest.mark.parametrize("status", ["stopped", "suspended"])
@pytest.mark.parametrize(
    "extra, expected",
    [
        ({"createdAt": 1_700_000_000.5}, 1_700_000_000.5),
        ({}, 0.0),
    ],
)
async def test_ensure_base_existing_uses_vm_created_at(monkeypatch, status, extra, expected):
    clock = [1_800_000_000.0]
    monkeypatch.setattr(time, "time", lambda: clock[0])

    def handler(request: httpx.Request) -> httpx.Response:
        assert request.url.path == "/lume/vms/cua-base-test"
        return httpx.Response(200, json={"name": "cua-base-test", "status": status, **extra})

    _patch_httpx(monkeypatch, handler)
    rt = LumeRuntime()
    image = Image.from_registry("ghcr.io/trycua/macos:26", os_type="macos")

    first = await rt.ensure_base(image, "cua-base-test")
    clock[0] += 500.0
    second = await rt.ensure_base(image, "cua-base-test")

    assert (
        first
        == second
        == CheckpointInfo(name="cua-base-test", runtime_type="lume", created_at=expected)
    )


@pytest.mark.parametrize(
    "post_pull_response, expected",
    [
        (
            httpx.Response(
                200,
                json={"name": "cua-base-new", "status": "stopped", "createdAt": 1_700_000_123.75},
            ),
            1_700_000_123.75,
        ),
        (httpx.Response(200, json={"name": "cua-base-new", "status": "stopped"}), 1_800_000_042.0),
        ("error", 1_800_000_042.0),
    ],
)
async def test_ensure_base_after_pull_reads_created_at_or_falls_back(
    monkeypatch, post_pull_response, expected
):
    monkeypatch.setattr(time, "time", lambda: 1_800_000_042.0)
    calls = 0

    def handler(request: httpx.Request) -> httpx.Response:
        nonlocal calls
        calls += 1
        assert request.url.path == "/lume/vms/cua-base-new"
        if calls == 1:
            return httpx.Response(404)
        if post_pull_response == "error":
            raise httpx.ConnectError("lume unavailable")
        return post_pull_response

    async def fake_pull(self, name, lume_url, payload):
        assert name == "cua-base-new"

    _patch_httpx(monkeypatch, handler)
    monkeypatch.setattr(LumeRuntime, "_pull_vm", fake_pull)
    image = Image.from_registry("ghcr.io/trycua/macos:26", os_type="macos")

    info = await LumeRuntime().ensure_base(image, "cua-base-new")
    assert info == CheckpointInfo(name="cua-base-new", runtime_type="lume", created_at=expected)


@pytest.mark.parametrize(
    "ckpt_response, expected",
    [
        (
            httpx.Response(
                200,
                json={"name": "cua-ckpt-one", "status": "stopped", "createdAt": 1_700_000_777.5},
            ),
            1_700_000_777.5,
        ),
        (httpx.Response(200, json={"name": "cua-ckpt-one", "status": "stopped"}), 1_800_000_099.0),
        (httpx.Response(404), 1_800_000_099.0),
    ],
)
async def test_checkpoint_reads_created_at_or_falls_back(monkeypatch, ckpt_response, expected):
    monkeypatch.setattr(time, "time", lambda: 1_800_000_099.0)

    def handler(request: httpx.Request) -> httpx.Response:
        if request.method == "GET" and request.url.path == "/lume/vms/src":
            return httpx.Response(200, json={"name": "src", "status": "stopped"})
        if request.method == "POST" and request.url.path == "/lume/vms/clone":
            return httpx.Response(200, json={"message": "ok"})
        if request.method == "GET" and request.url.path == "/lume/vms/cua-ckpt-one":
            return ckpt_response
        raise AssertionError(f"unexpected request: {request.method} {request.url}")

    _patch_httpx(monkeypatch, handler)
    info = await LumeRuntime().checkpoint("src", "one")
    assert info == CheckpointInfo(
        name="cua-ckpt-one",
        runtime_type="lume",
        created_at=expected,
        metadata={"source": "src"},
    )


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "answer",
    [
        httpx.Response(401, json={"error": "unauthorized"}),
        httpx.Response(500, text="oops"),
        httpx.Response(200, text="<html>"),
        httpx.Response(200, json={"error": "busy"}),
    ],
    ids=["unauthorized", "server-error", "not-json", "no-list"],
)
async def test_an_error_of_the_server_is_not_an_empty_list(monkeypatch, answer):
    _patch_httpx(monkeypatch, lambda request: answer)
    with pytest.raises(RuntimeError, match="Lume"):
        await LumeRuntime().list_checkpoints()


@pytest.mark.asyncio
async def test_without_a_lume_server_there_are_no_vms(monkeypatch):
    def refuse(request):
        raise httpx.ConnectError("refused")

    _patch_httpx(monkeypatch, refuse)
    assert await LumeRuntime().list() == []


async def test_a_checkpoint_is_deleted_on_the_server_that_has_it(monkeypatch):
    asked = []

    def handler(request: httpx.Request) -> httpx.Response:
        asked.append((request.method, str(request.url)))
        if request.url.path.endswith("cua-ckpt-gone"):
            return httpx.Response(400, json={"message": "Virtual machine not found"})
        return httpx.Response(200)

    async def on_this_mac(self, name):
        raise AssertionError(f"deleted {name!r} on this Mac")

    _patch_httpx(monkeypatch, handler)
    monkeypatch.setattr(LumeRuntime, "delete", on_this_mac)
    rt = LumeRuntime(lume_host="mac.example", lume_port=7000)

    await rt.delete_checkpoint("cua-ckpt-old")
    assert asked == [("DELETE", "http://mac.example:7000/lume/vms/cua-ckpt-old")]
    with pytest.raises(RuntimeError, match="not found"):
        await rt.delete_checkpoint("cua-ckpt-gone")
    with pytest.raises(ValueError, match="does not look like a checkpoint"):
        await rt.delete_checkpoint("worker-1")


@pytest.mark.parametrize("name", ["cua-ckpt-x/../important", "cua-ckpt-x?a", "cua-ckpt-x#a"])
async def test_a_checkpoint_name_cannot_lead_to_another_vm(monkeypatch, name):
    asked = []

    def handler(request: httpx.Request) -> httpx.Response:
        asked.append((request.method, request.url.path))
        return httpx.Response(200)

    _patch_httpx(monkeypatch, handler)
    with pytest.raises(ValueError, match="Invalid Lume VM name"):
        await LumeRuntime().delete_checkpoint(name)
    assert asked == []


async def test_a_pull_survives_one_slow_poll(monkeypatch):
    polls = [httpx.ReadTimeout("slow"), httpx.ConnectTimeout("slow"), {"status": "stopped"}]

    def handler(request: httpx.Request) -> httpx.Response:
        if request.method == "POST":
            return httpx.Response(202, json={})
        answer = polls.pop(0)
        if isinstance(answer, Exception):
            raise answer
        return httpx.Response(200, json=answer)

    async def no_sleep(_seconds):
        pass

    _patch_httpx(monkeypatch, handler)
    monkeypatch.setattr("cua_sandbox.runtime.lume.asyncio.sleep", no_sleep)
    await LumeRuntime()._pull_vm("cua-base-x", "http://localhost:7777", {})
    assert polls == []

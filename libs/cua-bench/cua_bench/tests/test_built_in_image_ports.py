"""A task's ``setup_config.ports`` reach the sandbox on built-in images too."""

from __future__ import annotations

import pytest
from cua_bench.sandboxes import open_sandbox
from cua_bench.targets import Target, resolve_env_spec
from cua_sandbox import Image

from .fakes import FakeSDK


@pytest.mark.parametrize(
    "setup, target",
    [
        pytest.param({"kinds": ["vm"]}, Target(), id="linux-vm"),
        pytest.param({"os_type": "windows"}, Target(), id="windows"),
        pytest.param({"os_type": "macos"}, Target(), id="macos"),
        pytest.param({"os_type": "android"}, Target(), id="android"),
        pytest.param({"image": "macos:tahoe"}, Target(), id="os-alias-with-version"),
        pytest.param({"image": "ghcr.io/x/y:1"}, Target(image="windows"), id="image-flag-alias"),
        pytest.param({"image": "ghcr.io/x/y:1"}, Target(), id="registry-ref"),
    ],
)
async def test_task_ports_are_exposed(monkeypatch, setup, target):
    started = []
    _, sandbox_cls = FakeSDK().pair()
    ephemeral = sandbox_cls.ephemeral

    def record(image, **kwargs):
        started.append((image, kwargs))
        return ephemeral(image, **kwargs)

    monkeypatch.setattr(sandbox_cls, "ephemeral", record)
    # The real Image, so what is checked is what the SDK's runtimes forward.
    monkeypatch.setattr("cua_bench.sandboxes._sdk", lambda: (Image, sandbox_cls))
    setup = {**setup, "server_port": 5000, "ports": [9222, 8080]}
    spec = resolve_env_spec({"provider": "native", "setup_config": setup}, target)

    async with open_sandbox(spec, target):
        pass

    [(image, kwargs)] = started
    assert image.to_dict().get("ports") == [8080, 9222]
    assert kwargs["server_port"] == 5000

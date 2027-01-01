"""A command that does not run to its own end says why.

cua-spacesd reports a timeout, a failed start or a signal beside the output and
without an exit code. ``CommandResult`` has no field for that, so the reason has
to be in ``stderr``: an exit code of -1 and no output explain nothing.
"""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from cua_sandbox import Sandbox
from cua_sandbox.builder.executor import LayerExecutor
from cua_sandbox.transport.agentless import AgentlessTransport
from cua_sandbox.transport.env import EnvTransport

from tests._fake_env import FakeEnv


def output(*, stdout=b"", stderr=b"", **end):
    exit_info = {"code": None, "signal": None, "timed_out": False, "error": None, **end}
    return SimpleNamespace(
        exit=SimpleNamespace(success=exit_info["code"] == 0, **exit_info),
        stdout=stdout,
        stderr=stderr,
        pty=b"",
    )


def spacesd_sandbox(result) -> Sandbox:
    env = FakeEnv()
    env.sh_output = result

    async def factory():
        return env

    return Sandbox(EnvTransport(env_factory=factory), name="fake")


def agentless_sandbox(result) -> Sandbox:
    async def guest_sh(line, timeout_ms):
        return result

    return Sandbox(AgentlessTransport(SimpleNamespace(guest_sh=guest_sh)), name="fake")


@pytest.fixture(params=[spacesd_sandbox, agentless_sandbox])
def sandbox_with(request):
    return request.param


async def test_a_timeout_is_reported_with_the_output_so_far(sandbox_with):
    sb = sandbox_with(output(stdout=b"step 1\n", stderr=b"warn", signal="KILL", timed_out=True))

    result = await sb.shell.run("make", timeout=5)

    assert (result.stdout, result.returncode, result.success) == ("step 1\n", -1, False)
    first, reason = result.stderr.splitlines()
    assert first == "warn"
    assert "timeout" in reason


async def test_a_timed_out_command_that_exits_with_0_did_not_succeed(sandbox_with):
    result = await sandbox_with(output(code=0, timed_out=True)).shell.run("make", timeout=5)

    assert (result.returncode, result.success) == (-1, False)
    assert "timeout" in result.stderr


@pytest.mark.parametrize(
    ("end", "reason"),
    [
        ({"error": "/bin/sh: not found"}, "/bin/sh: not found"),
        ({"signal": "KILL"}, "signal KILL"),
        ({"signal_name": "SEGV"}, "signal SEGV"),
    ],
)
async def test_a_failed_start_and_a_signal_are_reported(sandbox_with, end, reason):
    result = await sandbox_with(output(**end)).shell.run("make")

    assert (result.returncode, result.success) == (-1, False)
    assert reason in result.stderr


@pytest.mark.parametrize(("code", "stderr"), [(0, b""), (0, b"note\n"), (3, b""), (3, b"boom")])
async def test_the_output_of_a_command_that_exits_is_unchanged(sandbox_with, code, stderr):
    result = await sandbox_with(output(code=code, stderr=stderr)).shell.run("make")

    assert (result.returncode, result.stderr) == (code, stderr.decode())


async def test_a_failed_image_layer_says_that_it_timed_out():
    env = FakeEnv()
    env.sh_output = output(signal="KILL", timed_out=True)

    with pytest.raises(RuntimeError, match="timeout"):
        await LayerExecutor(env).execute_layers([{"type": "run", "command": "make"}])

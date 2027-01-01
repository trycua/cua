"""``LumeRuntime._is_local_lume`` recognizes IPv6 loopback too.

Regression: the check used to be ``lume_host in ("localhost", "127.0.0.1")``,
so a Mac reached over IPv6 loopback (``LumeRuntime(lume_host="::1")`` or
``lume_host="[::1]"``) was classified as remote even though it is the same
machine. That fell through to two observable bugs:

* ``_is_sdk_managed`` returned ``False`` for every sandbox, so checkpoints of
  SDK-managed VMs went through the direct ``lume serve`` stop/run path instead
  of the SDK's suspend/resume — which drops the setup share that carries the
  cua-spacesd token.
* ``_restart_vm`` skipped ``_deliver_vnc_config``, so VNC stopped working after
  a restart.

The module already treats ``::1`` as loopback for :func:`_api_token` and for
the ``trust_env`` proxy guard on ``_client``; ``_is_local_lume`` now uses the
same ``_LOOPBACK_HOSTS`` set.
"""

from __future__ import annotations

from unittest.mock import patch

import pytest
from cua_sandbox.runtime.images import LUME_PROVIDER_PORT
from cua_sandbox.runtime.lume import _LOOPBACK_HOSTS, LumeRuntime


@pytest.mark.parametrize("host", _LOOPBACK_HOSTS)
def test_every_loopback_host_is_local(host: str) -> None:
    """Every host in the module's loopback set counts as the local Lume server."""
    assert LumeRuntime(lume_host=host, lume_port=LUME_PROVIDER_PORT)._is_local_lume() is True


@pytest.mark.parametrize("host", ["::1", "[::1]"])
def test_ipv6_loopback_is_local(host: str) -> None:
    """IPv6 loopback — bare or bracketed — names this Mac, not a remote host."""
    assert LumeRuntime(lume_host=host, lume_port=LUME_PROVIDER_PORT)._is_local_lume() is True


def test_remote_host_is_not_local() -> None:
    runtime = LumeRuntime(lume_host="mac.example", lume_port=LUME_PROVIDER_PORT)
    assert runtime._is_local_lume() is False


def test_non_default_port_is_not_the_default_local() -> None:
    runtime = LumeRuntime(lume_host="localhost", lume_port=LUME_PROVIDER_PORT + 1)
    assert runtime._is_local_lume() is False


@pytest.mark.parametrize("host", ["localhost", "127.0.0.1", "::1", "[::1]"])
def test_sdk_managed_recognizes_every_loopback_host(host: str) -> None:
    """An SDK-managed VM is recognized regardless of which loopback spelling
    the caller used for ``lume_host`` — otherwise checkpoint drops the setup
    share (the cua-spacesd token) on IPv6 loopback but not on IPv4.
    """
    runtime = LumeRuntime(lume_host=host, lume_port=LUME_PROVIDER_PORT)
    state = {"name": "box", "runtime_type": runtime.runtime_type}
    with (
        patch("cua_sandbox.sandbox_state.load", return_value=state),
        patch("cua_sandbox.runtime.lume.is_native_state", return_value=True),
    ):
        assert runtime._is_sdk_managed("box") is True


def test_sdk_managed_still_skips_remote_hosts() -> None:
    """A truly remote host does not gain sandbox-state lookups."""
    runtime = LumeRuntime(lume_host="mac.example", lume_port=LUME_PROVIDER_PORT)
    state = {"name": "box", "runtime_type": runtime.runtime_type}
    with (
        patch("cua_sandbox.sandbox_state.load", return_value=state),
        patch("cua_sandbox.runtime.lume.is_native_state", return_value=True),
    ):
        assert runtime._is_sdk_managed("box") is False


def test_sdk_managed_is_false_without_a_state_record() -> None:
    """A loopback host without a recorded sandbox is still not SDK-managed."""
    runtime = LumeRuntime(lume_host="::1", lume_port=LUME_PROVIDER_PORT)
    with patch("cua_sandbox.sandbox_state.load", return_value=None):
        assert runtime._is_sdk_managed("box") is False


def test_sdk_managed_is_false_for_a_different_runtime_type() -> None:
    """A state file written by another runtime type must not be claimed."""
    runtime = LumeRuntime(lume_host="::1", lume_port=LUME_PROVIDER_PORT)
    state = {"name": "box", "runtime_type": "not-lume"}
    with (
        patch("cua_sandbox.sandbox_state.load", return_value=state),
        patch("cua_sandbox.runtime.lume.is_native_state", return_value=True),
    ):
        assert runtime._is_sdk_managed("box") is False

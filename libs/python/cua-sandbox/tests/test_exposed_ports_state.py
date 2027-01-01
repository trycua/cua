"""Regression tests for the exposed_ports state bug shipped in 0.3.1.

#3130 passed exposed_ports= to sandbox_state.save(), which accepted no such
argument, so every NON-ephemeral local sandbox raised TypeError after the guest
had booted. Ephemeral sandboxes skip that branch entirely, which is exactly why
the released path looked healthy.
"""

import inspect


class TestExposedPortsSurviveAReconnect:
    def test_every_kwarg_the_runtime_passes_is_accepted(self):
        """Guards the whole call, not just the one argument that broke."""
        from cua_sandbox import sandbox_state

        src = inspect.getsource(
            __import__("cua_sandbox.runtime.qemu", fromlist=["x"]).QEMUBaremetalRuntime._launch
        )
        call = src.split("sandbox_state.save(", 1)[1].split(")", 1)[0]
        passed = {
            line.strip().split("=", 1)[0].strip()
            for line in call.splitlines()
            if "=" in line and not line.strip().startswith("#")
        }
        accepted = set(inspect.signature(sandbox_state.save).parameters)
        assert passed <= accepted, f"save() rejects: {sorted(passed - accepted)}"

    def test_save_round_trips_the_mapping(self, tmp_path, monkeypatch):
        from cua_sandbox import sandbox_state

        monkeypatch.setattr(sandbox_state, "SANDBOX_STATE_DIR", tmp_path)
        monkeypatch.setattr(sandbox_state, "_state_path", lambda n: tmp_path / f"{n}.json")
        sandbox_state.save(
            "demo",
            runtime_type="qemu-baremetal",
            image={},
            host="localhost",
            api_port=41000,
            exposed_ports={3000: 41041},
        )
        loaded = sandbox_state.load("demo")
        assert loaded is not None
        # JSON turns int keys into strings; the accessor is what restores them.
        assert {int(k): v for k, v in loaded["exposed_ports"].items()} == {3000: 41041}


class TestTunnelErrorNamesEverySupportedTransport:
    """The message hardcoded a list that fell out of date: a transport that
    implements forward_tunnel was not named, so a caller was told it could not
    tunnel — contradicting the documented path."""

    def test_message_lists_exactly_the_transports_that_implement_it(self):
        from cua_sandbox.transport.base import Transport

        implementers = _tunnelling_transports()
        assert implementers, "no transport implements forward_tunnel"

        message = inspect.getsource(Transport.forward_tunnel)
        missing = sorted(n for n in implementers if n not in message)
        assert not missing, f"error message omits transports that support tunnelling: {missing}"

    def test_transports_defined_outside_the_package_are_not_required(self):
        """A fake from another test stays in __subclasses__() until it is
        garbage-collected, and the message has no reason to name it."""
        from cua_sandbox.transport.base import Transport

        class FakeTunnelTransport(Transport):
            async def forward_tunnel(self, sandbox_port):
                raise NotImplementedError

        assert FakeTunnelTransport in _subclasses(Transport)
        assert _tunnelling_transports() == {
            "ADBTransport",
            "EnvTransport",
            "GRPCEmulatorTransport",
            "SSHTransport",
        }


def _tunnelling_transports():
    """Names of the package's own transports that implement forward_tunnel."""
    import importlib
    import pkgutil

    import cua_sandbox.transport as pkg
    from cua_sandbox.transport.base import Transport

    for mod in pkgutil.iter_modules(pkg.__path__):
        importlib.import_module(f"{pkg.__name__}.{mod.name}")

    return {
        cls.__name__
        for cls in _subclasses(Transport)
        if cls.__module__.startswith(f"{pkg.__name__}.") and "forward_tunnel" in vars(cls)
    }


def _subclasses(cls):
    for sub in cls.__subclasses__():
        yield sub
        yield from _subclasses(sub)

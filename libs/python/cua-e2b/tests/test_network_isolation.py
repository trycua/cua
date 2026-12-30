"""`allow_internet_access=False` and `network` rules are in force before the
guest runs, or the create raises and starts nothing. The real backend over a
recording SDK client: no VM, no network."""

from __future__ import annotations

import types

import pytest
from e2b import (
    ALL_TRAFFIC,
    AsyncSandbox,
    InvalidArgumentException,
    Sandbox,
    SandboxException,
    _backend,
)

pytest.importorskip("cua")

DENY_SOME = {"deny_out": ["10.0.0.0/8"]}
ALLOW_SOME = {"allow_out": ["1.1.1.1"], "deny_out": [ALL_TRAFFIC]}
RESTRICTIONS = [
    pytest.param({"allow_internet_access": False}, id="no-internet"),
    pytest.param({"network": {"deny_out": [ALL_TRAFFIC]}}, id="deny-all"),
    pytest.param({"network": DENY_SOME}, id="deny-some"),
    pytest.param({"network": ALLOW_SOME}, id="allow-some"),
    pytest.param({"network": {"allow_out": ["1.1.1.1"]}}, id="allow-only"),
    pytest.param({"network": DENY_SOME, "allow_internet_access": False}, id="both"),
    pytest.param({"network": DENY_SOME, "allow_internet_access": True}, id="rules-internet-on"),
]


class Client:
    """The SDK calls a create makes. `started` holds every call that starts or
    adopts a machine: `(call, argument)`."""

    def __init__(self, checkpoints=()):
        self.names = list(checkpoints)
        self.started = []
        self.late_egress = []

    def spaces(self):
        return self

    def sandboxes(self):
        return self

    async def checkpoints(self):
        return [types.SimpleNamespace(name=n) for n in self.names]

    def _space(self, name):
        info = types.SimpleNamespace(id=f"local:{name}", name=name)
        return types.SimpleNamespace(info=lambda: info, spacesd=lambda: object())

    async def create(self, options):
        self.started.append(("create", options))
        return types.SimpleNamespace(space=self._space(options.name).info())

    async def fork(self, source, name):
        self.started.append(("fork", source))
        return self._space(name)

    async def sandbox_fork(self, source, name):
        """`Sandboxes.fork`, which older SDKs have in place of `Spaces.fork`."""
        self.started.append(("fork", source))

        async def spacesd(token):
            return object()

        async def set_lifetime(seconds, on_expire):
            pass

        return types.SimpleNamespace(name=lambda: name, spacesd=spacesd, set_lifetime=set_lifetime)

    async def add(self, url, token, name):
        self.started.append(("add", url))
        return types.SimpleNamespace(id="direct:1.2.3.4:5", name=name)

    async def space(self, ref):
        return self._space(ref.rpartition(":")[2])

    async def set_egress(self, ref, policy):
        self.late_egress.append(ref)

    async def set_lifetime(self, ref, seconds, on_expire):
        pass

    async def list(self, *a):
        return []


@pytest.fixture
def client(monkeypatch, tmp_path):
    monkeypatch.setenv("CUA_HOME", str(tmp_path))
    for var in ("CUA_E2B_ON", "CUA_E2B_TEMPLATES", "CUA_E2B_IMAGE"):
        monkeypatch.delenv(var, raising=False)
    c = Client(checkpoints=["my-template", "built-1"])
    _backend.set_backend(_backend.CuaBackend(client=c))
    yield c
    _backend.set_backend(None)


def _records():
    return [k for k in _backend._load_records() if k.startswith(_backend.NAME_PREFIX)]


# -- forks ---------------------------------------------------------------------


@pytest.mark.parametrize("options", RESTRICTIONS)
async def test_a_restriction_on_a_fork_is_refused_and_starts_nothing(client, options):
    with pytest.raises(InvalidArgumentException, match="'my-template'.*its snapshot was taken"):
        await AsyncSandbox.create("my-template", **options)
    assert client.started == [] and client.late_egress == [] and _records() == []


@pytest.mark.parametrize("template", ["checkpoint:my-template", "build:app"])
async def test_images_the_core_forks_are_refused_too(client, template):
    """The core forks these itself, and drops `network` for a build."""
    with pytest.raises(InvalidArgumentException, match="keeps the network"):
        await AsyncSandbox.create(template, allow_internet_access=False)
    assert client.started == []
    sb = await AsyncSandbox.create(template, allow_internet_access=True)
    assert sb._allow_internet is None  # the network of what it was forked from


async def test_names_that_lead_to_a_checkpoint_are_refused(client, monkeypatch):
    backend = _backend.get_backend()
    await backend.save_template("app:default", {"kind": "snapshot", "snapshot": "built-1"})
    monkeypatch.setenv("CUA_E2B_TEMPLATES", '{"mapped": "my-template"}')
    monkeypatch.setenv("CUA_E2B_IMAGE", "my-template")
    for template in ("app:default", "mapped", "base", None):
        with pytest.raises(InvalidArgumentException, match="snapshot or template"):
            await AsyncSandbox.create(template, allow_internet_access=False)
    assert client.started == []


async def test_forks_of_an_older_sdk_are_refused_too(client, monkeypatch):
    monkeypatch.setattr(_backend, "_HAS_SPACE_FORK", False)
    with pytest.raises(InvalidArgumentException):
        await AsyncSandbox.create("my-template", allow_internet_access=False)
    assert client.started == []


def test_the_sync_api_refuses_too(client):
    with pytest.raises(InvalidArgumentException, match="keeps the network"):
        Sandbox.create("my-template", allow_internet_access=False)
    assert client.started == []


@pytest.mark.parametrize("space_fork", [True, False])
@pytest.mark.parametrize("asked", [None, True])
async def test_a_fork_does_not_claim_a_network_it_does_not_know(
    client, monkeypatch, asked, space_fork
):
    """It may be offline (its snapshot was): `True` would be a guess."""
    monkeypatch.setattr(_backend, "_HAS_SPACE_FORK", space_fork)
    if not space_fork:
        client.fork = client.sandbox_fork
    sb = await AsyncSandbox.create("my-template", allow_internet_access=asked)
    assert client.started == [("fork", "my-template")]
    assert sb._allow_internet is None
    record = _backend.get_backend().record(sb.sandbox_id)
    assert record.get("allow_internet_access") is None and record.get("egress") is None


# -- direct: machines ----------------------------------------------------------


@pytest.mark.parametrize("template", [None, "my-template"])
@pytest.mark.parametrize("options", RESTRICTIONS)
async def test_a_restriction_in_direct_mode_is_refused(client, monkeypatch, options, template):
    monkeypatch.setenv("CUA_E2B_ON", "direct:http://1.2.3.4:5")
    with pytest.raises(InvalidArgumentException, match="CUA_E2B_ON=direct:"):
        await AsyncSandbox.create(template, **options)
    assert client.started == [] and _records() == []
    assert _backend.get_backend()._direct_claims == {}  # a refusal claims no machine


async def test_direct_mode_without_a_restriction_still_works(client, monkeypatch):
    monkeypatch.setenv("CUA_E2B_ON", "direct:http://1.2.3.4:5")
    for options in ({}, {"allow_internet_access": True}, {"network": {}}):
        sb = await AsyncSandbox.create(**options)
        assert sb._allow_internet is None
        record = _backend.get_backend().record(sb.sandbox_id)
        assert record.get("allow_internet_access") is None and record.get("egress") is None
    assert [call for call, _ in client.started] == ["add"] * 3


@pytest.mark.parametrize(
    "on_value",
    [
        "DIRECT:http://1.2.3.4:5/Path",
        "Direct:http://1.2.3.4:5/Path",
        "  dIrEcT:http://1.2.3.4:5/Path  ",
    ],
)
async def test_mixed_case_direct_prefix_is_refused_and_inherits_network(
    client, monkeypatch, on_value
):
    monkeypatch.setenv("CUA_E2B_ON", on_value)
    for options in ({"allow_internet_access": False}, {"network": DENY_SOME}):
        with pytest.raises(InvalidArgumentException, match="CUA_E2B_ON=direct:"):
            await AsyncSandbox.create("linux", **options)
    assert client.started == [] and _records() == []
    assert _backend.get_backend()._direct_claims == {}
    sb = await AsyncSandbox.create("linux", allow_internet_access=True)
    assert client.started == [("add", "http://1.2.3.4:5/Path")]
    assert sb._allow_internet is None


@pytest.mark.parametrize(
    "template", ["BUILD:app", "Build:app", "Checkpoint:my-template", "CHECKPOINT:my-template"]
)
async def test_mixed_case_fork_image_prefixes_are_refused(client, template):
    for options in ({"allow_internet_access": False}, {"network": DENY_SOME}):
        with pytest.raises(InvalidArgumentException, match="keeps the network"):
            await AsyncSandbox.create(template, **options)
    assert client.started == []
    sb = await AsyncSandbox.create(template, allow_internet_access=True)
    assert sb._allow_internet is None


async def test_padded_mixed_case_fork_image_from_env_is_refused(client, monkeypatch):
    monkeypatch.setenv("CUA_E2B_IMAGE", "  BUILD:app  ")
    with pytest.raises(InvalidArgumentException, match="keeps the network"):
        await AsyncSandbox.create(allow_internet_access=False)
    assert client.started == []


# -- selectors and ingress options ---------------------------------------------


@pytest.mark.parametrize(
    "make_network, expected_net, expected_egress",
    [
        pytest.param(
            lambda: {"deny_out": (x for x in [ALL_TRAFFIC])},
            "none",
            None,
            id="gen-deny-all",
        ),
        pytest.param(
            lambda: {"deny_out": iter(["10.0.0.0/8"])},
            None,
            ([], ["10.0.0.0/8"]),
            id="iter-deny-some",
        ),
        pytest.param(
            lambda: {
                "allow_out": (x for x in ["1.1.1.1"]),
                "deny_out": (x for x in [ALL_TRAFFIC]),
            },
            None,
            (["1.1.1.1"], [ALL_TRAFFIC]),
            id="gen-allow-and-deny",
        ),
    ],
)
async def test_generator_and_iterator_selectors_on_new_vm_and_fork(
    client, make_network, expected_net, expected_egress
):
    sb = await AsyncSandbox.create("linux", network=make_network())
    call, sent = client.started.pop()
    assert (call, sent.network) == ("create", expected_net)
    if expected_egress is None:
        assert sent.egress is None and sb._allow_internet is False
    else:
        assert (sent.egress.allow, sent.egress.deny) == expected_egress
    with pytest.raises(InvalidArgumentException, match="keeps the network"):
        await AsyncSandbox.create("my-template", network=make_network())
    assert client.started == []


async def test_callable_selectors_on_new_vm_and_fork(client):
    calls = 0

    def deny_all(ctx):
        nonlocal calls
        calls += 1
        return [ctx.all_traffic]

    sb = await AsyncSandbox.create("linux", network={"deny_out": deny_all})
    call, sent = client.started.pop()
    assert (call, sent.network, sent.egress) == ("create", "none", None)
    assert sb._allow_internet is False and calls == 1

    sb2 = await AsyncSandbox.create(
        "linux",
        network={
            "allow_out": lambda ctx: ["1.1.1.1"],
            "deny_out": lambda ctx: (x for x in [ctx.all_traffic]),
        },
    )
    call, sent = client.started.pop()
    assert (call, sent.network) == ("create", None)
    assert (sent.egress.allow, sent.egress.deny) == (["1.1.1.1"], [ALL_TRAFFIC])
    assert sb2._allow_internet is False

    for net in (
        {"deny_out": lambda ctx: [ctx.all_traffic]},
        {"allow_out": lambda ctx: ["1.1.1.1"], "deny_out": lambda ctx: [ctx.all_traffic]},
    ):
        with pytest.raises(InvalidArgumentException, match="keeps the network"):
            await AsyncSandbox.create("my-template", network=net)
    assert client.started == []


async def test_network_allow_internet_access_false_is_preserved(client, monkeypatch):
    sb = await AsyncSandbox.create("linux", network={"allow_internet_access": False})
    call, sent = client.started.pop()
    assert (call, sent.network, sent.egress) == ("create", "none", None)
    assert sb._allow_internet is False

    with pytest.raises(InvalidArgumentException, match="keeps the network"):
        await AsyncSandbox.create("my-template", network={"allow_internet_access": False})
    monkeypatch.setenv("CUA_E2B_ON", "direct:http://1.2.3.4:5")
    with pytest.raises(InvalidArgumentException, match="CUA_E2B_ON=direct:"):
        await AsyncSandbox.create("linux", network={"allow_internet_access": False})
    assert client.started == []


@pytest.mark.parametrize("target", ["new-vm", "fork", "direct"])
@pytest.mark.parametrize(
    "network, label",
    [
        pytest.param({"allow_public_traffic": False}, "allow_public_traffic=False", id="public"),
        pytest.param(
            {"mask_request_host": "${PORT}-app.example.com"}, "mask_request_host", id="mask-host"
        ),
        pytest.param({"mask_request_host": ""}, "mask_request_host", id="mask-host-empty"),
        pytest.param({"https_ports": [3000]}, "https_ports", id="https-ports-list"),
        pytest.param({"https_ports": (443,)}, "https_ports", id="https-ports-tuple"),
    ],
)
async def test_ingress_options_are_refused_and_start_nothing(
    client, monkeypatch, target, network, label
):
    if target == "direct":
        monkeypatch.setenv("CUA_E2B_ON", "direct:http://1.2.3.4:5")
    template = "my-template" if target == "fork" else "linux"
    with pytest.raises(InvalidArgumentException, match="ingress proxy.*token gate") as exc:
        await AsyncSandbox.create(template, network=network)
    assert label in str(exc.value)
    assert client.started == [] and client.late_egress == [] and _records() == []
    assert _backend.get_backend()._direct_claims == {}


async def test_unset_or_default_ingress_options_are_accepted(client):
    for net in (
        {"allow_public_traffic": True},
        {"mask_request_host": None},
        {"https_ports": []},
        {"https_ports": None},
    ):
        await AsyncSandbox.create("linux", network=net)
    await AsyncSandbox.create("my-template", network={"allow_public_traffic": True})
    assert len(client.started) == 5


# -- new VMs -------------------------------------------------------------------


async def test_a_new_vm_is_created_without_a_network(client):
    for options in ({"allow_internet_access": False}, {"network": {"deny_out": [ALL_TRAFFIC]}}):
        sb = await AsyncSandbox.create("linux", **options)
        call, sent = client.started.pop()
        assert (call, sent.network, sent.egress) == ("create", "none", None)
        assert sb._allow_internet is False
    assert client.late_egress == []


async def test_a_new_vm_is_created_with_its_egress_rules(client):
    sb = await AsyncSandbox.create("linux", network=ALLOW_SOME)
    [(call, sent)] = client.started
    assert (call, sent.network) == ("create", None)
    assert (sent.egress.allow, sent.egress.deny) == (["1.1.1.1"], [ALL_TRAFFIC])
    assert sb._allow_internet is False and sb._egress == {
        "allow": ["1.1.1.1"],
        "deny": [ALL_TRAFFIC],
    }
    partial = await AsyncSandbox.create("linux", network=DENY_SOME)
    assert client.started[-1][1].egress.deny == ["10.0.0.0/8"]
    assert partial._allow_internet is True
    assert client.late_egress == []  # part of the create, never set on a running guest


async def test_rules_an_older_sdk_could_only_set_late_are_refused(client, monkeypatch):
    monkeypatch.setattr(_backend, "_HAS_EGRESS", False)
    with pytest.raises(InvalidArgumentException, match="Upgrade `cua`"):
        await AsyncSandbox.create("linux", network=DENY_SOME)
    assert client.started == [] and client.late_egress == []
    await AsyncSandbox.create("linux", allow_internet_access=False)  # that one it can do
    assert client.started[0][1].network == "none"


async def test_an_unlisted_checkpoint_never_becomes_an_online_sandbox(client):
    """When checkpoints cannot be listed the name is taken for an image, and
    the restriction goes with it."""

    async def fail():
        raise RuntimeError("no checkpoints here")

    client.checkpoints = fail
    await AsyncSandbox.create("my-template", allow_internet_access=False)
    [(call, sent)] = client.started
    assert (call, sent.network) == ("create", "none")


# -- switches that are not booleans --------------------------------------------


@pytest.mark.parametrize("value", [0, "false", "False", ""])
@pytest.mark.parametrize("key", ["allow_internet_access", "allow_public_traffic"])
async def test_a_switch_that_is_not_a_boolean_is_refused(client, key, value):
    """As by e2b's API. `0` or `"false"` once left the traffic it was to stop on."""
    with pytest.raises(SandboxException, match=f"{key}.*boolean"):
        await AsyncSandbox.create("linux", network={key: value})
    assert client.started == [] and _records() == []


async def test_an_update_with_a_switch_that_is_not_a_boolean_is_refused(client):
    sb = await AsyncSandbox.create("linux")
    for update in (sb.update_network, lambda n: AsyncSandbox.update_network(sb.sandbox_id, n)):
        with pytest.raises(SandboxException, match="allow_internet_access.*boolean"):
            await update({"allow_internet_access": "false"})
    assert client.late_egress == []

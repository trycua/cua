"""The meta-package surface of `cua` without the optional extras installed."""

from __future__ import annotations

import importlib.util
import sys

import pytest

import cua


@pytest.mark.skipif(
    importlib.util.find_spec("cua_sandbox") is not None, reason="cua-sandbox is installed"
)
def test_sandbox_falls_back_to_the_native_handle_without_the_extra():
    assert cua.Sandbox is cua.SandboxHandle
    # Without the extra, Image is the SDK's canonical-reference helper.
    from cua.images import Image

    assert cua.Image is Image


def test_unknown_names_still_raise_attribute_error():
    with pytest.raises(AttributeError):
        cua.definitely_not_a_name  # noqa: B018


def test_sandbox_refs_parse_qualify_and_carry_candidates():
    # One ref scheme: qualified ids round-trip, legacy spellings parse.
    for ref in ("local:box", "cloud:box", "direct:10.0.0.5:3211", "relay:0123abcd4567ef89"):
        assert cua.parse_sandbox_ref(ref).id == ref
    legacy = cua.parse_sandbox_ref("space://cloud/box")
    assert (legacy.location, legacy.name, legacy.id) == ("cloud", "box", "cloud:box")
    assert cua.parse_sandbox_ref("url:h:1").id == "direct:h:1"
    bare = cua.parse_sandbox_ref("box")
    assert (bare.location, bare.id) == (None, "box")
    with pytest.raises(cua.CuaError.InvalidArgument):
        cua.parse_sandbox_ref("moon:x")
    # local= narrows a bare name.
    assert cua.qualify_sandbox_ref("box") == "box"
    assert cua.qualify_sandbox_ref("box", True) == "local:box"
    assert cua.qualify_sandbox_ref("box", False) == "cloud:box"
    with pytest.raises(cua.CuaError.InvalidArgument):
        cua.qualify_sandbox_ref("cloud:box", True)
    # The typed ambiguity error lists the qualified candidates.
    e = cua.CuaError.AmbiguousSandbox('"box" names 2 sandboxes; use one of: local:box, cloud:box')
    assert isinstance(e, cua.CuaError)
    assert e.candidates == ["local:box", "cloud:box"]


def test_listing_and_lookup_use_refs(tmp_path):
    c = cua.embedded(
        state_dir=str(tmp_path / "sandboxes"),
        spaces_home=str(tmp_path / "cua"),
    )
    import asyncio

    async def go():
        sbx = c.sandboxes()
        # A cloud ref parses, but Cua Cloud has ended; a bare name searches
        # what is configured.
        with pytest.raises(cua.CuaError.Unsupported, match="Cua Cloud has ended"):
            await sbx.get("cloud:nope")
        with pytest.raises(cua.CuaError.NotFound):
            await sbx.get("nope")
        with pytest.raises(cua.CuaError.InvalidArgument):
            await sbx.get("moon:x")

    asyncio.run(go())


@pytest.mark.parametrize("name", ["Sandbox", "Image", "Shell"])
def test_a_broken_cua_sandbox_is_reported_not_hidden(monkeypatch, tmp_path, name):
    """An installed cua-sandbox that fails to import is not "not installed"."""
    package = tmp_path / "cua_sandbox"
    package.mkdir()
    (package / "__init__.py").write_text("import a_dependency_that_is_missing\n")
    for module in [m for m in sys.modules if m.split(".")[0] == "cua_sandbox"]:
        monkeypatch.delitem(sys.modules, module)
    monkeypatch.syspath_prepend(str(tmp_path))
    with pytest.raises(ModuleNotFoundError) as error:
        getattr(cua, name)
    assert error.value.name == "a_dependency_that_is_missing"

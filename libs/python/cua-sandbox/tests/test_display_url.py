"""``Sandbox.get_display_url()`` on SDK-backed sandboxes: the cua-spacesd
viewer link when the sandbox runs cua-spacesd, else the page of a declared
legacy web display service (local loopback). Fakes only; nothing is started."""

from __future__ import annotations

from types import SimpleNamespace

import pytest
from cua_sandbox._sdk import native
from cua_sandbox.transport.env import (
    EnvTransport,
    display_service_name,
    novnc_page_url,
)


class _Service:
    def __init__(self, url: str) -> None:
        self._url = url
        self.public_calls = 0

    async def url(self) -> str:
        return self._url

    async def public_url(self, ttl_seconds=None, label=None):
        self.public_calls += 1
        return SimpleNamespace(url=self._url.replace("127.0.0.1", "share.example") + "?t=abc")


VIEWER = "http://127.0.0.1:40999/viewer/#ticket=abc"


class _Handle:
    def __init__(self, services: dict, urls: dict, viewer=None) -> None:
        self._services = services
        self._urls = urls
        self._viewer = viewer
        self.asked: list[str] = []
        self.viewer_calls = 0

    async def viewer_url(self, options=None):
        self.viewer_calls += 1
        if isinstance(self._viewer, BaseException):
            raise self._viewer
        if self._viewer is None:
            raise AssertionError("viewer_url must not be called")
        return SimpleNamespace(url=self._viewer, expires_at_unix=1_900_000_000)

    def info(self):
        return SimpleNamespace(services=self._services, endpoints={})

    def service(self, name: str):
        self.asked.append(name)
        return _Service(self._urls[name])


async def _never():
    raise AssertionError("the display URL must not open cua-spacesd")


def test_display_service_preference_and_raw_rfb_is_skipped():
    assert display_service_name({"env": 3211, "novnc": 6080, "web": 8080}) == "novnc"
    assert display_service_name({"vnc": 6080}) is None
    assert display_service_name({"novnc": 5901}) is None
    assert display_service_name({"novnc": 5901, "web": 8080}) == "web"
    assert display_service_name({"display": None}) == "display"
    assert display_service_name({"env": 3211}) is None


def test_novnc_page_url_shapes():
    assert (
        novnc_page_url("http://127.0.0.1:40123")
        == "http://127.0.0.1:40123/vnc.html?autoconnect=1&resize=scale"
    )
    # A gateway route keeps its prefix and the websocket follows it.
    routed = novnc_page_url("https://gw.example/api/svc/ns/box/novnc/?sig=xyz")
    assert routed.startswith("https://gw.example/api/svc/ns/box/novnc/vnc.html?sig=xyz&")
    assert "autoconnect=1" in routed and "resize=scale" in routed
    assert "path=api%2Fsvc%2Fns%2Fbox%2Fnovnc%2Fwebsockify%3Fsig%3Dxyz" in routed
    # Already a page: unchanged.
    page = "http://127.0.0.1:1/vnc.html?autoconnect=1"
    assert novnc_page_url(page) == page


@pytest.mark.parametrize(
    "base", ["http://share.example:40123/?t=abc", "http://share.example:40123?t=abc"]
)
def test_novnc_page_url_carries_a_signed_query_into_the_websocket(base):
    # A public share link at the root carries its token in the query. The page
    # gets it (noVNC loads), and the websocket must inherit it or the signed
    # URL refuses the connection and the display never comes up.
    url = novnc_page_url(base)
    assert url.startswith("http://share.example:40123/vnc.html?t=abc&")
    assert "autoconnect=1" in url and "resize=scale" in url
    assert "path=websockify%3Ft%3Dabc" in url


@pytest.mark.parametrize(
    ("base", "expected_path", "expected_token"),
    [
        # Only a path= query: it shadows noVNC's own, so no extra path= is added.
        ("http://share.example:40123/?path=evil", None, None),
        # path= alongside a real signed-URL token: the token is preserved, path= isn't.
        ("http://share.example:40123/?path=evil&t=abc", "websockify?t=abc", ("t", "abc")),
        # A gateway prefix and a stale path= together.
        (
            "https://gw.example/api/svc/ns/box/novnc/?path=evil&sig=xyz",
            "api/svc/ns/box/novnc/websockify?sig=xyz",
            ("sig", "xyz"),
        ),
    ],
)
def test_novnc_page_url_drops_a_stale_path_query_param(base, expected_path, expected_token):
    # noVNC reserves ``path`` for its websocket endpoint; URLSearchParams.get
    # returns the first value. A caller's ``path=...`` left on the page URL
    # would shadow the websocket path this function sets, leaving the display
    # unable to connect.
    from urllib.parse import parse_qs, urlsplit

    url = novnc_page_url(base)
    assert "evil" not in url
    params = parse_qs(urlsplit(url).query)
    if expected_path is None:
        assert "path" not in params
    else:
        assert params["path"] == [expected_path]
    if expected_token is not None:
        key, value = expected_token
        assert params[key] == [value]


@pytest.mark.asyncio
@pytest.mark.parametrize("share", [False, True])
async def test_spacesd_sandbox_returns_the_viewer_link(share):
    handle = _Handle({"env": 3211}, {}, viewer=VIEWER)
    transport = EnvTransport(
        env_factory=_never, native_sandbox=handle, vnc_url="vnc://127.0.0.1:5901"
    )
    assert await transport.get_display_url(share=share) == VIEWER
    assert handle.viewer_calls == 1 and handle.asked == []


@pytest.mark.asyncio
async def test_viewer_wins_over_a_legacy_display_service():
    handle = _Handle({"env": 3211, "novnc": 6080}, {"novnc": "http://x"}, viewer=VIEWER)
    transport = EnvTransport(env_factory=_never, native_sandbox=handle)
    assert await transport.get_display_url() == VIEWER
    assert handle.asked == []


@pytest.mark.asyncio
async def test_no_spacesd_falls_back_to_the_legacy_display_service():
    handle = _Handle(
        {"env": 3211, "novnc": 6080},
        {"novnc": "http://127.0.0.1:40123"},
        viewer=native().CuaError.SpacesdNotAvailable("no spacesd"),
    )
    transport = EnvTransport(
        env_factory=_never, native_sandbox=handle, vnc_url="vnc://127.0.0.1:5901"
    )
    url = await transport.get_display_url()
    assert url == "http://127.0.0.1:40123/vnc.html?autoconnect=1&resize=scale"
    assert handle.asked == ["novnc"]


@pytest.mark.asyncio
async def test_viewer_errors_other_than_no_spacesd_propagate():
    handle = _Handle({"env": 3211}, {}, viewer=RuntimeError("boom"))
    transport = EnvTransport(env_factory=_never, native_sandbox=handle)
    with pytest.raises(RuntimeError, match="boom"):
        await transport.get_display_url()


@pytest.mark.asyncio
async def test_legacy_image_share_uses_the_public_url():
    handle = _Handle({"novnc": 6080}, {"novnc": "http://127.0.0.1:40123"})
    transport = EnvTransport(env_factory=_never, native_sandbox=handle)
    url = await transport.get_display_url(share=True)
    assert url.startswith("http://share.example:40123/vnc.html?t=abc&autoconnect=1")


@pytest.mark.asyncio
async def test_without_spacesd_or_a_display_service_the_vnc_address_is_used():
    handle = _Handle({"ssh": 22}, {})
    transport = EnvTransport(
        env_factory=_never, native_sandbox=handle, vnc_url="vnc://127.0.0.1:5901"
    )
    assert await transport.get_display_url() == "vnc://127.0.0.1:5901"


@pytest.mark.asyncio
async def test_no_display_points_at_cua_spacesd():
    transport = EnvTransport(env_factory=_never, native_sandbox=_Handle({"ssh": 22}, {}))
    with pytest.raises(NotImplementedError) as info:
        await transport.get_display_url()
    message = str(info.value)
    assert "cua-spacesd" in message and "3211" in message
    assert "novnc" not in message.lower() and "6080" not in message
    assert "EnvTransport" not in message

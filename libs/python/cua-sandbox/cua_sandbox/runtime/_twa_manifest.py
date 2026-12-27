"""Validate the ``twa-manifest.json`` handed to Bubblewrap.

Bubblewrap renders these fields into Groovy (``build.gradle``), Java and XML,
several of them without escaping, and then runs Gradle on the host. The values
come from a website's web manifest, so each field is checked against an
allowlist here, after ``_bw_init.js`` has applied the same rules.
"""

from __future__ import annotations

import re
import unicodedata
from typing import Any, Callable, Iterable
from urllib.parse import urlsplit

#: The Bubblewrap release whose templates these rules were written against.
BUBBLEWRAP_VERSION = "1.28.1"

_URL_CHARS = re.compile(r"[A-Za-z0-9._~/?#&=%+:@,()!*-]+")
_HOST = re.compile(r"[a-z0-9.-]+(:[0-9]{1,5})?")
_COLOR = re.compile(r"#[0-9a-fA-F]{6}")
_PACKAGE_ID = re.compile(r"[a-zA-Z][a-zA-Z0-9_]*(\.[a-zA-Z][a-zA-Z0-9_]*)+")
_VERSION_NAME = re.compile(r"[A-Za-z0-9._-]+")
_PROTOCOL = re.compile(r"[a-z][a-z0-9+]*")
_ACCEPT = re.compile(
    r"\.[A-Za-z0-9._-]+|[A-Za-z0-9*][A-Za-z0-9*.+_-]*/[A-Za-z0-9*][A-Za-z0-9*.+_-]*"
)
_TEXT_FORBIDDEN = frozenset("'\"\\$`{}<>")

#: Names a development server has on the host or inside the emulator.
_LOCAL_HOSTS = frozenset({"localhost", "127.0.0.1", "10.0.2.2", "10.0.3.2"})

_DISPLAY = {
    "standalone",
    "minimal-ui",
    "fullscreen",
    "fullscreen-sticky",
    "browser",
    "tabbed",
    "window-controls-overlay",
}
_ORIENTATION = {
    "default",
    "any",
    "natural",
    "landscape",
    "portrait",
    "portrait-primary",
    "portrait-secondary",
    "landscape-primary",
    "landscape-secondary",
}
_CLIENT_MODE = {"", "auto", "focus-existing", "navigate-existing", "navigate-new"}


class UnsafeManifestError(ValueError):
    """A web manifest value that must not reach Bubblewrap's templates."""


def _fail(field: str, value: Any, expected: str) -> None:
    raise UnsafeManifestError(f"Unsafe web manifest field {field}: {value!r} is not {expected}")


def _origin(url: str) -> str:
    """``scheme://host[:port]`` of an https URL, or an http one of a local host."""
    try:
        parts = urlsplit(url)
        host, port = parts.hostname or "", parts.port
    except ValueError:
        return ""
    if parts.scheme != "https" and not (parts.scheme == "http" and host in _LOCAL_HOSTS):
        return ""
    if "@" in parts.netloc or not _HOST.fullmatch(host):
        return ""
    default = {"https": 443, "http": 80}[parts.scheme]
    return f"{parts.scheme}://{host}" + (f":{port}" if port not in (None, default) else "")


def _matches(pattern: re.Pattern[str], expected: str) -> Callable[[str, Any], None]:
    def check(field: str, value: Any) -> None:
        if not isinstance(value, str) or not pattern.fullmatch(value):
            _fail(field, value, expected)

    return check


def _one_of(allowed: set[str]) -> Callable[[str, Any], None]:
    def check(field: str, value: Any) -> None:
        if not isinstance(value, str) or value not in allowed:
            _fail(field, value, f"one of {sorted(allowed)}")

    return check


def _boolean(field: str, value: Any) -> None:
    if not isinstance(value, bool):
        _fail(field, value, "a boolean")


def _integer(field: str, value: Any) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        _fail(field, value, "a non-negative integer")


def _empty(field: str, value: Any) -> None:
    if value not in ([], {}, {"enabled": False}):
        _fail(field, value, "empty")


def _text(field: str, value: Any) -> None:
    if (
        not isinstance(value, str)
        or not value.strip()
        or any(c in _TEXT_FORBIDDEN or unicodedata.category(c) in ("Cc", "Zl", "Zp") for c in value)
    ):
        _fail(field, value, "printable text without quotes, backslashes, $, `, {}, or <>")


def _remote_url(field: str, value: Any) -> None:
    if not isinstance(value, str) or not _URL_CHARS.fullmatch(value) or not _origin(value):
        _fail(field, value, "an https URL without special characters")


def _object(field: str, value: Any, rules: dict[str, Callable[[str, Any], None]]) -> None:
    if not isinstance(value, dict):
        _fail(field, value, "an object")
    for key, item in value.items():
        if key not in rules:
            _fail(f"{field}.{key}", item, "a known field")
        rules[key](f"{field}.{key}", item)


def _list_of(check: Callable[[str, Any], None]) -> Callable[[str, Any], None]:
    def check_list(field: str, value: Any) -> None:
        if not isinstance(value, list):
            _fail(field, value, "a list")
        for index, item in enumerate(value):
            check(f"{field}[{index}]", item)

    return check_list


def _objects(rules: dict[str, Callable[[str, Any], None]]) -> Callable[[str, Any], None]:
    return lambda field, value: _object(field, value, rules)


_package_id = _matches(_PACKAGE_ID, "an Android package ID such as com.example.app")


def validate_manifest_url(url: str) -> None:
    """Refuse a manifest URL that is not plain https (http for a local server)."""
    _remote_url("manifest_url", url)


def validate_package_id(package_id: str) -> None:
    _package_id("packageId", package_id)


def validate_twa_manifest(manifest: Any, trusted_urls: Iterable[str]) -> None:
    """Raise :class:`UnsafeManifestError` unless every field is known and safe.

    App URLs must be absolute paths or share an origin with ``trusted_urls``.
    """
    origins = {_origin(url) for url in trusted_urls} - {""}

    def app_url(field: str, value: Any) -> None:
        if (
            not isinstance(value, str)
            or not _URL_CHARS.fullmatch(value)
            or not (
                (value.startswith("/") and not value.startswith("//")) or _origin(value) in origins
            )
        ):
            _fail(field, value, "an absolute path or same-origin https URL")

    def path(field: str, value: Any) -> None:
        app_url(field, value)
        if not value.startswith("/"):
            _fail(field, value, "an absolute path")

    def accept(field: str, value: Any) -> None:
        check = _matches(_ACCEPT, "a MIME type or file extension")
        (_list_of(check) if isinstance(value, list) else check)(field, value)

    def signing_key(field: str, value: Any) -> None:
        # Set by us from the caller's keystore arguments, not by the website.
        if not isinstance(value, dict):
            _fail(field, value, "an object")

    color = _matches(_COLOR, "a #RRGGBB color")
    share_params = _objects(
        {
            "title": _text,
            "text": _text,
            "url": _text,
            "files": _list_of(_objects({"name": _text, "accept": accept})),
        }
    )
    rules: dict[str, Callable[[str, Any], None]] = {
        "packageId": _package_id,
        "host": _matches(_HOST, "a hostname"),
        "name": _text,
        "launcherName": _text,
        "display": _one_of(_DISPLAY),
        "displayOverride": _list_of(_one_of(_DISPLAY)),
        "orientation": _one_of(_ORIENTATION),
        "themeColor": color,
        "themeColorDark": color,
        "navigationColor": color,
        "navigationColorDark": color,
        "navigationDividerColor": color,
        "navigationDividerColorDark": color,
        "backgroundColor": color,
        "startUrl": path,
        "fullScopeUrl": app_url,
        "webManifestUrl": app_url,
        "manifestUrl": app_url,
        "iconUrl": _remote_url,
        "maskableIconUrl": _remote_url,
        "monochromeIconUrl": _remote_url,
        "shortcuts": _list_of(
            _objects(
                {
                    "name": _text,
                    "shortName": _text,
                    "url": app_url,
                    "chosenIconUrl": _remote_url,
                    "chosenMaskableIconUrl": _remote_url,
                    "chosenMonochromeIconUrl": _remote_url,
                }
            )
        ),
        "shareTarget": _objects(
            {
                "action": app_url,
                "method": _one_of({"GET", "POST", "get", "post"}),
                "enctype": _one_of({"application/x-www-form-urlencoded", "multipart/form-data"}),
                "params": share_params,
            }
        ),
        "protocolHandlers": _list_of(
            _objects({"protocol": _matches(_PROTOCOL, "a URL scheme"), "url": app_url})
        ),
        "fileHandlers": _list_of(_objects({"actionUrl": app_url, "mimeTypes": accept})),
        "launchHandlerClientMode": _one_of(_CLIENT_MODE),
        "appVersion": _matches(_VERSION_NAME, "a version name"),
        "appVersionName": _matches(_VERSION_NAME, "a version name"),
        "appVersionCode": _integer,
        "minSdkVersion": _integer,
        "splashScreenFadeOutDuration": _integer,
        "enableNotifications": _boolean,
        "enableSiteSettingsShortcut": _boolean,
        "isChromeOSOnly": _boolean,
        "isMetaQuest": _boolean,
        "generatorApp": _matches(_VERSION_NAME, "an application name"),
        "fallbackType": _one_of({"customtabs", "webview"}),
        "signingKey": signing_key,
        # Never derived from a web manifest, and able to add code to the build.
        "features": _empty,
        "alphaDependencies": _empty,
        "additionalTrustedOrigins": _empty,
        "fingerprints": _empty,
        "retainedBundles": _empty,
    }
    _object("twa-manifest", manifest, rules)
    for required in ("packageId", "host", "name", "launcherName", "startUrl"):
        if required not in manifest:
            _fail(required, None, "present")

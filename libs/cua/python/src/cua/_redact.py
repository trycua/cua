"""Keeps secrets out of `str()` of the SDK's records.

The generated `__str__` prints every field, so logging the options of a create
call would log its token. The fields themselves keep their values.
"""

from __future__ import annotations

import copy
from typing import Any

from . import _native

# Class -> the fields that hold a secret, or a map whose values may.
SECRET_FIELDS: dict[str, tuple[str, ...]] = {
    "AgentMcpServer": ("env",),
    "AgentRunMcpServer": ("headers", "env"),
    "AgentRunOptions": ("env",),
    "BuildImageConfig": ("env",),
    "BuildOptions": ("build_args",),
    "BuildStep.ENV": ("vars",),
    "CloudTarget": ("token",),
    "Container": ("env",),
    "DeviceEnrollment": ("code",),
    "DriveStorageUpdate": ("secret_access_key",),
    "HttpHeader": ("value",),
    "HttpResponse": ("headers",),
    "ImageBuild": ("env",),
    "McpConfig": ("headers",),
    "MediaBridge": ("ws_url", "ticket", "open_media_response_json"),
    "PairingCode": ("code", "url", "install_sh", "install_powershell"),
    "PersistentAgentOptions": ("env",),
    "PoolCreateOptions": ("env",),
    "PublicUrl": ("url",),
    "RegistrySecret.BASIC": ("password",),
    "SandboxCreateOptions": ("token", "env"),
    "ServiceEndpoint": ("headers",),
    "SpaceAgentOptions": ("env",),
    "SpaceCreateOptions": ("env",),
    "SpaceServiceDef": ("env",),
    "SpaceStreamTicket": ("ws_url", "ticket"),
    "SpacesdCommand": ("env",),
    "SpacesdHttpHeader": ("value",),
    "SpacesdHttpRequest": ("headers",),
    "SpacesdHttpResponse": ("headers",),
    "ViewerLink": ("url",),
}


def _mask(value: Any) -> Any:
    if isinstance(value, dict):
        return dict.fromkeys(value, "***")
    if isinstance(value, (list, tuple)):
        return ["***"] * len(value)
    return "***" if value else value


def _redact(cls: Any, fields: tuple[str, ...]) -> None:
    plain = cls.__str__

    def __str__(self: Any) -> str:
        shown = copy.copy(self)
        for field in fields:
            setattr(shown, field, _mask(getattr(self, field)))
        return str(plain(shown))

    cls.__str__ = __str__


def install() -> None:
    for name, fields in SECRET_FIELDS.items():
        cls: Any = _native
        for part in name.split("."):
            cls = getattr(cls, part)
        _redact(cls, fields)

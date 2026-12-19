"""Opt-in caller gate for external website task tools, such as a Pomerado MCP integration.

Nothing here changes Cua Driver. The caller decides, per request, whether an
explicitly granted external task tool runs instead of its ordinary Driver
steps, and what to do with the receipt. Driver stays the fallback and the
authority for its own actions; its sessions, refs, and permissions never
transfer to the external tool.
"""
from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable, Iterable, Mapping
from dataclasses import dataclass, field
from typing import Any, Literal
from urllib.parse import urlsplit

Authority = Literal["read", "write"]

# Outcome kinds:
#   completed - the external tool ran and its receipt checked out.
#   fallback  - the caller takes its ordinary Cua Driver path.
#   reconcile - effects may have happened; observe independently first. Do not
#               retry the external tool and do not fall back blindly.
OutcomeKind = Literal["completed", "fallback", "reconcile"]

# Receipt statuses an adapter maps the external tool's result onto. Anything
# else is treated as an invalid receipt.
REFUSAL_STATUSES = frozenset(
    {
        "site_changed",
        "ambiguous_target",
        "invalid_parameters",
        "auth_required",
        "stale_procedure",
    }
)

_DEFAULT_PORTS = {"http": 80, "https": 443}


def normalize_origin(url: str) -> str:
    """Return the exact web origin (scheme://host[:port]) of an http(s) URL."""
    parts = urlsplit(url)
    scheme = parts.scheme.lower()
    if scheme not in _DEFAULT_PORTS or not parts.hostname:
        raise ValueError(f"not an http(s) origin: {url!r}")
    host = parts.hostname.lower()
    if ":" in host:
        host = f"[{host}]"
    port = parts.port
    if port is None or port == _DEFAULT_PORTS[scheme]:
        return f"{scheme}://{host}"
    return f"{scheme}://{host}:{port}"


@dataclass(frozen=True)
class TaskGrant:
    """One explicit grant: this external tool may run this task on this origin."""

    origin: str
    task: str
    capability: str  # the external MCP tool name
    authority: Authority = "read"

    def __post_init__(self) -> None:
        object.__setattr__(self, "origin", normalize_origin(self.origin))
        if self.authority not in ("read", "write"):
            raise ValueError(f"unknown authority: {self.authority!r}")
        if not self.task or not self.capability:
            raise ValueError("task and capability are required")


@dataclass(frozen=True)
class TaskRequest:
    url: str  # where the caller's own fresh Driver observation says it is
    task: str
    authority: Authority
    arguments: Mapping[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class Outcome:
    kind: OutcomeKind
    code: str
    route: str  # "external:<capability>" or "cua-driver"
    grant: TaskGrant | None = None
    receipt: Any = None
    error: BaseException | None = None


def _driver(code: str, grant: TaskGrant | None = None, **extra: Any) -> Outcome:
    return Outcome("fallback", code, "cua-driver", grant, **extra)


class TaskToolGate:
    """Routes a request to an external task tool only under an exact grant.

    With no grants (the default) every request falls back to Cua Driver and
    the external tool is never called.
    """

    def __init__(self, grants: Iterable[TaskGrant] = ()) -> None:
        self._grants = tuple(grants)

    def select(self, request: TaskRequest) -> tuple[TaskGrant | None, str]:
        try:
            origin = normalize_origin(request.url)
        except ValueError:
            return None, "not_granted"
        matches = [g for g in self._grants if g.origin == origin and g.task == request.task]
        if not matches:
            return None, "not_granted"
        for grant in matches:
            if grant.authority == request.authority:
                return grant, "granted"
        return None, "authority_not_granted"

    async def dispatch(
        self,
        request: TaskRequest,
        call_tool: Callable[[str, Mapping[str, Any]], Awaitable[Any]],
        *,
        timeout_s: float | None = None,
    ) -> Outcome:
        """Call the granted tool at most once and classify its receipt."""
        grant, code = self.select(request)
        if grant is None:
            return _driver(code)

        external = f"external:{grant.capability}"
        try:
            receipt = await asyncio.wait_for(
                call_tool(grant.capability, dict(request.arguments)), timeout_s
            )
        except asyncio.CancelledError:
            raise
        except Exception as error:  # includes TimeoutError
            code = "timeout" if isinstance(error, (asyncio.TimeoutError, TimeoutError)) else "tool_error"
            if grant.authority == "write":
                return Outcome("reconcile", "possibly_committed", external, grant, error=error)
            return _driver(code, grant, error=error)

        return _classify(grant, external, receipt)


def _classify(grant: TaskGrant, external: str, receipt: Any) -> Outcome:
    def refuse(code: str) -> Outcome:
        # A write that did not finish cleanly may still have landed.
        if grant.authority == "write":
            return Outcome("reconcile", code, external, grant, receipt)
        return _driver(code, grant, receipt=receipt)

    if not isinstance(receipt, Mapping):
        return refuse("invalid_receipt")

    effects = receipt.get("effects")
    if not isinstance(effects, list):
        # Without a declared effect list, nothing proves the tool did not write.
        return Outcome("reconcile", "unknown_write_effect", external, grant, receipt)
    if grant.authority == "read" and effects:
        return Outcome("reconcile", "unknown_write_effect", external, grant, receipt)

    try:
        final_origin = normalize_origin(str(receipt.get("origin", "")))
    except ValueError:
        return refuse("invalid_receipt")
    if final_origin != grant.origin:
        return refuse("unexpected_origin")
    if receipt.get("task") != grant.task:
        return refuse("invalid_receipt")

    status = receipt.get("status")
    if status == "ok":
        return Outcome("completed", "ok", external, grant, receipt)
    if status in REFUSAL_STATUSES:
        return refuse(status)
    return refuse("invalid_receipt")

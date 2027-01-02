# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Metrics from a Claude Code `--output-format stream-json --verbose` log.

The runner stores each stdout line as ``<epoch_ms>\\t<json>`` (a bare JSON line is accepted
too) so tool latency can be measured from one clock for both arms. Only counts, names,
timings, usage and error text are copied into the summary; tool inputs, tool results and
screen content are not.
"""

from __future__ import annotations

import json
import re
import statistics
from collections import Counter
from pathlib import Path
from typing import Any, Iterable

from codex_events import CUA_CLASSES

# Tool-name suffix -> action class for the Cua Driver MCP surface (shared with the Codex pilot).
# The Codex computer-use arm exposes `js` / `js_reset` only; its calls are classed by what the
# JS source calls on the `cua` object (see CUA_REPL_CALL).
CUA_REPL_CLASSES = {
    "click": "click",
    "doubleClick": "click",
    "rightClick": "click",
    "typeText": "type",
    "type": "type",
    "pressKey": "key",
    "press": "key",
    "hotkey": "key",
    "scroll": "scroll",
    "drag": "drag",
    "setValue": "set_value",
    "getApp": "observe",
    "getAppState": "observe",
    "listApps": "observe",
    "screenshot": "observe",
    "snapshot": "observe",
}
CUA_REPL_CALL = re.compile(r"\.(%s)\s*\(" % "|".join(CUA_REPL_CLASSES))

RATE_LIMIT_TEXT = re.compile(
    r"rate.?limit|usage limit|limit reached|\b429\b|too many requests|quota|"
    r"reached your .*limit|out of extra usage|credit balance|resets? (at|in|on)",
    re.IGNORECASE,
)
OVERLOAD_TEXT = re.compile(
    r"overloaded|\b(500|502|503|504|529)\b|internal server error|service unavailable|"
    r"api error|temporarily unavailable|timed? ?out|econnreset|socket hang up",
    re.IGNORECASE,
)
AUTH_TEXT = re.compile(
    r"authentication_error|invalid api key|please run /login|oauth token|"
    r"not logged in|invalid x-api-key|credentials",
    re.IGNORECASE,
)


def read_events(path: Path) -> list[dict[str, Any]]:
    """Read a stream log: ``<ms>\\t<json>`` lines or bare JSON lines. Adds ``_ms`` when stamped."""
    events: list[dict[str, Any]] = []
    if not path.exists():
        return events
    # Not splitlines(): it also splits at U+2028, U+2029 and U+0085, which JSON strings may hold.
    for raw in path.read_text("utf-8", "replace").split("\n"):
        raw = raw.strip()
        if not raw:
            continue
        stamp = None
        if not raw.startswith("{") and "\t" in raw:
            head, _, raw = raw.partition("\t")
            try:
                stamp = float(head)
            except ValueError:
                continue
        try:
            obj = json.loads(raw)
        except json.JSONDecodeError:
            continue  # a torn final line after a kill is not an error
        if isinstance(obj, dict):
            if stamp is not None:
                obj["_ms"] = stamp
            events.append(obj)
    return events


def strip_mcp(name: str) -> tuple[str | None, str]:
    """``mcp__server__tool`` -> (server, tool); a built-in name -> (None, name)."""
    if name.startswith("mcp__"):
        parts = name.split("__", 2)
        if len(parts) == 3:
            return parts[1], parts[2]
    return None, name


# Amendment 11: the cc-claude-cu-helper adapter (server "claude-cu-helper"), tools named like Claude's own
# background computer-use tools.
CU_HELPER_CLASSES = {
    "app_list_windows": "observe",
    "app_screenshot": "observe",
    "app_click": "click",
    "app_type": "type",
    "app_key": "key",
    "app_scroll": "scroll",
    "app_drag": "drag",
    "app_hover": "other",  # like a buttonless driver click
}


# Adapter arms: agent-desktop (server "agentdesktop", one tool per CLI command) and the Browser Use macOS harness
# (server "browseruse", one `macos_harness` tool whose command string starts with the vendor subcommand).
AGENT_DESKTOP_CLASSES = {
    "snapshot": "observe",
    "find": "observe",
    "get": "observe",
    "is": "observe",
    "screenshot": "observe",
    "list_windows": "observe",
    "list_apps": "observe",
    "click": "click",
    "double_click": "click",
    "right_click": "click",
    "mouse_click": "click",
    "type": "type",
    "set_value": "set_value",
    "press": "key",
    "scroll": "scroll",
    "scroll_to": "scroll",
    "mouse_wheel": "scroll",
    "drag": "drag",
}
BROWSER_USE_CLASSES = {
    "get_app_state": "observe",
    "list_apps": "observe",
    "click": "click",
    "perform_secondary_action": "click",
    "type_text": "type",
    "paste": "type",
    "set_value": "set_value",
    "press_key": "key",
    "scroll": "scroll",
    "drag": "drag",
}


def tool_class(name: str, tool_input: dict[str, Any] | None = None) -> str:
    server, tool = strip_mcp(name)
    if server is None:
        return "builtin"
    if server == "claude-cu-helper":
        return CU_HELPER_CLASSES.get(tool, "other")
    if server == "agentdesktop":
        return AGENT_DESKTOP_CLASSES.get(tool, "other")
    if server == "browseruse":
        if tool != "macos_harness":
            return "observe" if tool == "view_screenshot" else "other"
        words = str((tool_input or {}).get("command") or "").replace("macos-harness", " ").split()
        classes = [BROWSER_USE_CLASSES.get(w) for w in words if w in BROWSER_USE_CLASSES]
        for preferred in ("drag", "click", "type", "key", "scroll", "set_value", "observe"):
            if preferred in classes:
                return preferred
        return "other"
    if tool in CUA_CLASSES:
        return CUA_CLASSES[tool]
    if tool == "js":
        source = str((tool_input or {}).get("code") or (tool_input or {}).get("source") or "")
        classes = [CUA_REPL_CLASSES[m] for m in CUA_REPL_CALL.findall(source)]
        for preferred in ("drag", "click", "type", "key", "scroll", "set_value", "observe"):
            if preferred in classes:
                return preferred
        return "other"
    return "other"


def quota_from_event(event: dict[str, Any]) -> dict[str, Any] | None:
    """Normalise one ``rate_limit_event`` into utilisation numbers and a status."""
    if event.get("type") != "rate_limit_event":
        return None
    info = event.get("rate_limit_info") or {}
    windows = info.get("unifiedWindows") or {}

    def util(key: str) -> float | None:
        value = (windows.get(key) or {}).get("utilization")
        return float(value) if isinstance(value, (int, float)) else None

    def reset(key: str) -> float | None:
        value = (windows.get(key) or {}).get("resetsAt")
        return float(value) if isinstance(value, (int, float)) else None

    five, seven = util("five_hour"), util("seven_day")
    kind = info.get("rateLimitType")
    if kind == "five_hour" and five is None and isinstance(info.get("utilization"), (int, float)):
        five = float(info["utilization"])
    if kind == "seven_day" and seven is None and isinstance(info.get("utilization"), (int, float)):
        seven = float(info["utilization"])
    resets_at = info.get("resetsAt")
    return {
        "status": info.get("status"),
        "type": kind,
        "five_hour": five,
        "seven_day": seven,
        "five_hour_resets_at": reset("five_hour"),
        "seven_day_resets_at": reset("seven_day"),
        "resets_at": float(resets_at) if isinstance(resets_at, (int, float)) else None,
        "is_using_overage": bool(info.get("isUsingOverage", False)),
    }


def _usage_of(message: dict[str, Any]) -> dict[str, int]:
    usage = message.get("usage") or {}
    return {
        "input": int(usage.get("input_tokens") or 0),
        "output": int(usage.get("output_tokens") or 0),
        "cache_read": int(usage.get("cache_read_input_tokens") or 0),
        "cache_write": int(usage.get("cache_creation_input_tokens") or 0),
    }


def _text_of(content: Any) -> str:
    if isinstance(content, str):
        return content
    parts: list[str] = []
    if isinstance(content, list):
        for block in content:
            if isinstance(block, dict) and block.get("type") == "text":
                parts.append(str(block.get("text", "")))
    return "\n".join(parts)


TOOL_SETUP_PATTERNS = [
    (name, re.compile(r"\b" + words.replace(" ", "[ _-]") + r"\b", re.I))
    for name, words in [
        ("screencapture", "could not create image from window"),
        ("permissions_pending", "permissions pending"),
        ("screen_recording", "screen recording permission denied"),
        ("accessibility", "accessibility permission denied"),
        ("tcc", "tcc permission denied"),
        ("daemon_not_running", "Cua Driver daemon is not running"),
        ("helper_exited", "helper exited during"),
    ]
]


BATCH_TOOLS = ("run_steps", "run_script")


def batching_summary(uses: dict[str, dict[str, Any]]) -> dict[str, Any]:
    """How many Cua tool calls were batch calls (``run_steps`` / ``run_script``) versus single calls.

    ``mcp_calls`` counts every call to an MCP tool of the arm's server. ``batch_calls`` counts the batch ones and
    ``single_calls`` the rest. ``steps_in_batches`` is the number of driver actions the batch calls carried:
    exact for ``run_steps`` (the length of ``steps``), a static count of ``cua`` API calls in the source for
    ``run_script`` (``script_inner_calls_est``, loops count once). ``actions_total`` = single calls + steps in batches
    and ``batched_action_share`` = steps in batches / actions_total, the share of driver actions that rode in a batch.
    """
    single = steps_calls = script_calls = steps_inner = script_inner = 0
    for use in uses.values():
        server, tool = strip_mcp(use["name"])
        if server is None:
            continue
        inp = use.get("input") or {}
        if tool == "run_steps":
            steps_calls += 1
            steps = inp.get("steps")
            steps_inner += len(steps) if isinstance(steps, list) else 0
        elif tool == "run_script":
            script_calls += 1
            source = str(inp.get("script") or inp.get("code") or inp.get("source") or "")
            script_inner += len(CUA_REPL_CALL.findall(source))
        else:
            single += 1
    batch = steps_calls + script_calls
    actions = single + steps_inner + script_inner
    return {
        "mcp_calls": single + batch,
        "single_calls": single,
        "batch_calls": batch,
        "run_steps_calls": steps_calls,
        "run_script_calls": script_calls,
        "steps_in_run_steps": steps_inner,
        "script_inner_calls_est": script_inner,
        "actions_total": actions,
        "batched_action_share": round((steps_inner + script_inner) / actions, 4) if actions else None,
        "batch_call_share": round(batch / (single + batch), 4) if single + batch else None,
    }


def summarize(events: Iterable[dict[str, Any]]) -> dict[str, Any]:
    """Counts, usage, cost, errors and quota state from one trial's stream."""
    events = list(events)
    init: dict[str, Any] = {}
    result: dict[str, Any] | None = None
    uses: dict[str, dict[str, Any]] = {}
    results: dict[str, dict[str, Any]] = {}
    per_message: dict[str, dict[str, int]] = {}
    message_order: list[str] = []
    quota_events: list[dict[str, Any]] = []
    tool_setup_failure = None
    control_requests = 0
    api_retries: list[dict[str, Any]] = []
    stamps: list[float] = []
    for event in events:
        kind = event.get("type")
        if "_ms" in event:
            stamps.append(event["_ms"])
        if kind == "system" and event.get("subtype") == "init":
            init = event
        elif kind == "system" and event.get("subtype") in ("api_retry", "api_error"):
            api_retries.append(
                {
                    k: event.get(k)
                    for k in (
                        "subtype",
                        "error",
                        "error_status",
                        "attempt",
                        "max_retries",
                        "retry_delay_ms",
                    )
                    if k in event
                }
            )
        elif kind == "assistant":
            message = event.get("message") or {}
            message_id = message.get("id") or f"anon-{len(message_order)}"
            if message_id not in per_message:
                message_order.append(message_id)
            per_message[message_id] = _usage_of(
                message
            )  # the last chunk of a message carries the final usage
            for block in message.get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_use":
                    uses[block["id"]] = {
                        "name": block.get("name", "?"),
                        "input": block.get("input") or {},
                        "ms": event.get("_ms"),
                        "turn": len(message_order),
                    }
        elif kind == "user":
            for block in (event.get("message") or {}).get("content") or []:
                if isinstance(block, dict) and block.get("type") == "tool_result":
                    if block.get("is_error") and tool_setup_failure is None:
                        text = _text_of(block.get("content"))
                        for name, pattern in TOOL_SETUP_PATTERNS:
                            if pattern.search(text):
                                tool_setup_failure = {"pattern": name, "message": text[:300]}
                                break
                    results[block.get("tool_use_id", "")] = {
                        "is_error": bool(block.get("is_error")),
                        "ms": event.get("_ms"),
                        "text": _text_of(block.get("content"))[:300]
                        if block.get("is_error")
                        else "",
                    }
        elif kind == "rate_limit_event":
            q = quota_from_event(event)
            if q:
                quota_events.append(q)
        elif kind == "control_request":
            control_requests += 1
        elif kind == "result":
            result = event

    by_name: Counter[str] = Counter()
    by_class: Counter[str] = Counter()
    errors_by_name: Counter[str] = Counter()
    latencies: dict[str, list[float]] = {}
    mcp_total = builtin_total = failed = 0
    for tool_id, use in uses.items():
        name = use["name"]
        by_name[name] += 1
        server, _ = strip_mcp(name)
        cls = tool_class(name, use["input"])
        by_class[cls] += 1
        if server is None:
            builtin_total += 1
        else:
            mcp_total += 1
        res = results.get(tool_id)
        if res and res["is_error"]:
            failed += 1
            errors_by_name[name] += 1
        if res and use.get("ms") is not None and res.get("ms") is not None and server is not None:
            latencies.setdefault(cls, []).append(res["ms"] - use["ms"])
    latency = {
        cls: {
            "n": len(vals),
            "median": round(statistics.median(vals), 1),
            "p90": round(sorted(vals)[min(len(vals) - 1, int(0.9 * len(vals)))], 1),
        }
        for cls, vals in latencies.items()
    }

    summed = {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}
    for usage in per_message.values():
        for key, value in usage.items():
            summed[key] += value
    tokens = dict(summed)
    token_source = "per_message_sum"
    cost: float | None = None
    stats: dict[str, Any] = {}
    if result:
        usage = _usage_of(result)
        if any(usage.values()):
            tokens = usage
            token_source = "result"
        if isinstance(result.get("total_cost_usd"), (int, float)):
            cost = float(result["total_cost_usd"])
        stats = {
            "duration_ms": result.get("duration_ms"),
            "duration_api_ms": result.get("duration_api_ms"),
            "num_turns": result.get("num_turns"),
            "stop_reason": result.get("stop_reason"),
            "terminal_reason": result.get("terminal_reason"),
            "subtype": result.get("subtype"),
            "is_error": bool(result.get("is_error")),
            "api_error_status": result.get("api_error_status"),
            "permission_denials": len(result.get("permission_denials") or []),
            "model_usage": result.get("modelUsage"),
        }
    first_call = (
        per_message[message_order[0]]
        if message_order
        else {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}
    )
    baseline_prompt_tokens = (
        first_call["input"] + first_call["cache_read"] + first_call["cache_write"]
    )

    tools = list(init.get("tools") or [])
    mcp_tools = [t for t in tools if t.startswith("mcp__")]
    summary = {
        "tool_setup_failure": tool_setup_failure,
        "has_init": bool(init),
        "has_result": result is not None,
        "init": {
            "tools_builtin": sorted(t for t in tools if not t.startswith("mcp__")),
            "mcp_tool_count": len(mcp_tools),
            "mcp_tools": sorted(mcp_tools),
            "mcp_servers": init.get("mcp_servers") or [],
            "skills": init.get("skills") or [],
            "plugins": [
                p.get("name") if isinstance(p, dict) else p for p in (init.get("plugins") or [])
            ],
            "agents": init.get("agents") or [],
            "slash_command_count": len(init.get("slash_commands") or []),
            "model": init.get("model"),
            "permission_mode": init.get("permissionMode"),
            "claude_code_version": init.get("claude_code_version"),
            "cwd": init.get("cwd"),
            "memory_paths": init.get("memory_paths"),
            # Deferral shows up as a ToolSearch tool in the built-in list plus MCP tools absent from it.
            "tool_search_available": "ToolSearch" in tools,
        },
        "mcp_deferred": ("ToolSearch" in tools) and not mcp_tools,
        "turns": len(message_order),
        "api_calls": len(message_order),
        "tool_calls": {
            "total": len(uses),
            "mcp": mcp_total,
            "builtin": builtin_total,
            "by_name": dict(by_name),
            "by_class": dict(by_class),
            "failed": failed,
            "failed_by_name": dict(errors_by_name),
        },
        "batching": batching_summary(uses),
        "action_latency_ms": latency,
        "tokens": tokens,
        "token_source": token_source,
        "tokens_summed_messages": summed,
        "baseline_prompt_tokens": baseline_prompt_tokens,
        "total_cost_usd": cost,
        "result": stats,
        "final_text": str((result or {}).get("result") or "")[:2000],
        "quota_events": quota_events,
        "quota_last": quota_events[-1] if quota_events else None,
        "control_requests": control_requests,
        "api_retries": api_retries,
        "first_ms": stamps[0] if stamps else None,
        "last_ms": stamps[-1] if stamps else None,
    }
    return summary


def classify_failure(
    summary: dict[str, Any], stderr_text: str = "", returncode: int | None = None
) -> dict[str, Any]:
    """Name the kind of failure, if any: ``rate_limit``, ``overloaded``, ``auth``, ``mcp_start``,
    ``harness_crash`` or ``None``. Also returns a reset epoch when the message carries one."""
    result = summary.get("result") or {}
    text = " ".join([summary.get("final_text") or "", stderr_text or ""])
    status = result.get("api_error_status")
    out: dict[str, Any] = {"kind": None, "message": "", "reset_epoch": None}
    quota = summary.get("quota_last") or {}
    rejected = [q for q in summary.get("quota_events", []) if q.get("status") == "rejected"]
    if rejected:
        last = rejected[-1]
        out.update(
            kind="rate_limit",
            message=f"rate_limit_event rejected ({last.get('type')})",
            reset_epoch=last.get("resets_at"),
            window=last.get("type"),
        )
        return out
    errored = result.get("is_error") or (
        summary.get("has_result") is False and returncode not in (0, None)
    )
    if result.get("is_error") or errored:
        if status == 429 or RATE_LIMIT_TEXT.search(text):
            out.update(kind="rate_limit", message=text.strip()[:300])
            epoch = re.search(r"\|(\d{10})\b", text)
            if epoch:
                out["reset_epoch"] = float(epoch.group(1))
            elif quota.get("resets_at"):
                out["reset_epoch"] = quota["resets_at"]
            return out
        if (
            status in (500, 502, 503, 504, 529)
            or OVERLOAD_TEXT.search(text)
            and result.get("is_error")
        ):
            out.update(kind="overloaded", message=text.strip()[:300])
            return out
        if status in (401, 403) or AUTH_TEXT.search(text):
            out.update(kind="auth", message=text.strip()[:300])
            return out
    if summary.get("tool_setup_failure"):
        out.update(kind="tool_setup", **summary["tool_setup_failure"])
        return out
    servers = (summary.get("init") or {}).get("mcp_servers") or []
    bad = [
        s for s in servers if isinstance(s, dict) and s.get("status") not in ("connected", "ready")
    ]
    if bad:
        out.update(kind="mcp_start", message="mcp server not connected: " + json.dumps(bad)[:300])
        return out
    if not summary.get("has_init"):
        out.update(kind="harness_crash", message=(stderr_text or "no init event")[:300])
        return out
    return out

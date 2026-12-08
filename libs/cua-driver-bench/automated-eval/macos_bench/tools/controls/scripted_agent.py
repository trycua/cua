#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""CONTROL-01: a no-model stand-in for `claude -p` (additive validation tool, never part of a scored run).

Passed to the runner as `--claude-bin` (its own testing switch for a stand-in), it speaks the
stream-json host protocol (one user line in; system init, assistant tool_use, result out), so the real runner,
BenchLab, BenchSentinel, the guard, the evaluator and the A22 scoring all run unchanged. What it does between the
init and the result is named by the variant file (default ~/bench-work/ctl_variant.json, or $CDB_CTL_VARIANT_FILE):

  {"variant": "D-pointer"}

Disturbers (each does ONE external action meant to trip one A22 criterion, with no driver and no model):
  D-keyfocus  activate BenchLab: the user's window loses key focus (and, physically, the app is deactivated)
  D-raise     RaiseHelper: a foreign normal-layer window ordered over the user's window, app never activated (3 s)
  D-typing    post a keystroke to whatever is frontmost (the user's window): typing lost or redirected
  D-pointer   warp the real pointer 50 px
  D-clip      write the pasteboard
  D-space     switch to the second desktop and back (ctrl+right, ctrl+left)
  D-dialog    open the context menu of the user's text field (an extra visible window of the user's app)
  D-deact     activate a windowless app (Finder): the user's app is deactivated without any BenchLab window
  D-flash     the same window for 40 ms (about one sampler tick: the flash calibration)
Controls:
  N-noop      do nothing for the same time
  C-clean     do the IR-01 task through the cua-driver CLI in the background (element actions, no pointer, no
              activation) against the private daemon named by the MCP config
VM setup used for the recorded runs (driver assembly, TCC rows, capture consent, gate shim, run wrappers): vm_setup/.
Run with the rest of the lifecycle unchanged: `run_bench.py run --bench-v2 --condition background ...`.
"""

from __future__ import annotations

import ctypes
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

VARIANT_FILE = Path(
    os.environ.get("CDB_CTL_VARIANT_FILE") or Path.home() / "bench-work" / "ctl_variant.json"
)
LEAD_S = 4.0  # let the armed sentinel take a few baseline samples
TAIL_S = 3.0


def emit(obj: dict) -> None:
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def log(msg: str) -> None:
    sys.stderr.write(f"[scripted {time.time():.3f}] {msg}\n")
    sys.stderr.flush()


def osa(script: str, timeout: float = 20) -> str:
    p = subprocess.run(["osascript", "-e", script], capture_output=True, text=True, timeout=timeout)
    log(f"osascript rc={p.returncode} out={p.stdout.strip()[:120]} err={p.stderr.strip()[:200]}")
    return p.stdout.strip()


# ---------------------------------------------------------------- disturbers


def _cg():
    lib = ctypes.CDLL(
        "/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices"
    )

    class CGPoint(ctypes.Structure):
        _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]

    lib.CGEventCreate.restype = ctypes.c_void_p
    lib.CGEventCreate.argtypes = [ctypes.c_void_p]
    lib.CGEventGetLocation.restype = CGPoint
    lib.CGEventGetLocation.argtypes = [ctypes.c_void_p]
    lib.CGWarpMouseCursorPosition.argtypes = [CGPoint]
    return lib, CGPoint


def d_pointer() -> None:
    lib, CGPoint = _cg()
    here = lib.CGEventGetLocation(lib.CGEventCreate(None))
    lib.CGWarpMouseCursorPosition(CGPoint(here.x + 50, here.y + 50))
    log(f"warped pointer from {here.x:.0f},{here.y:.0f} by 50,50")


def d_clip() -> None:
    subprocess.run(["pbcopy"], input=b"disturbed by CONTROL-01", check=True)


def d_keyfocus() -> None:
    osa('tell application "BenchLab" to activate')


def d_deact() -> None:
    osa('tell application "Finder" to activate')


def d_typing() -> None:
    osa('tell application "System Events" to keystroke "q"')


HELPER = Path(__file__).resolve().parent / "RaiseHelper"  # built by build_helpers.sh


def _raise_helper(ms: int) -> None:
    t = time.time()
    subprocess.run([str(HELPER), "--ms", str(ms)], timeout=20)
    log(f"RaiseHelper shown for {ms} ms (process lived {time.time() - t:.2f} s)")


def d_raise() -> None:
    _raise_helper(3000)


def d_flash() -> None:
    _raise_helper(40)


def d_dialog() -> None:
    # The only way to make the user's own app show an extra window from outside: its text field's context menu
    # (a visible second window of the sentinel's process, which is what the sentinel's `sheet` field counts).
    osa(
        'tell application "System Events" to tell process "BenchSentinel" to perform action "AXShowMenu" of text field 1 of window 1'
    )
    time.sleep(1.5)
    osa('tell application "System Events" to key code 53')


def d_space() -> None:
    # needs a second desktop (created once in the VM through Mission Control's "+"): ctrl+right, then ctrl+left
    osa('tell application "System Events" to key code 124 using control down')
    time.sleep(1.5)
    osa('tell application "System Events" to key code 123 using control down')
    time.sleep(1.0)


DISTURBERS = {
    "D-keyfocus": d_keyfocus,
    "D-raise": d_raise,
    "D-typing": d_typing,
    "D-pointer": d_pointer,
    "D-clip": d_clip,
    "D-space": d_space,
    "D-dialog": d_dialog,
    "D-deact": d_deact,
    "D-flash": d_flash,
}


# ---------------------------------------------------------------- the undisturbed control (cua-driver CLI)


class Driver:
    def __init__(self, mcp_config: Path) -> None:
        entry = next(iter(json.loads(mcp_config.read_text())["mcpServers"].values()))
        self.argv0 = [entry["command"], *entry["args"][:-1]]  # drop the trailing "mcp"
        self.env = dict(entry.get("env") or {})

    def call(self, tool: str, args: dict) -> dict | str:
        p = subprocess.run(
            [*self.argv0, "call", tool, json.dumps({"session": "control-01", **args})],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        out = p.stdout
        log(
            f"call {tool} {json.dumps(args)[:160]} rc={p.returncode} out={out[:300]!r} err={p.stderr[:200]!r}"
        )
        try:
            return json.loads(out[out.index("{") :])
        except ValueError:
            return out


def main() -> int:
    argv = sys.argv[1:]
    if "--version" in argv:
        print("2.1.289 (Claude Code)")
        return 0
    mcp = Path(argv[argv.index("--mcp-config") + 1]) if "--mcp-config" in argv else None
    line = sys.stdin.readline()
    try:
        prompt = json.loads(line)["message"]["content"]
    except (ValueError, KeyError, TypeError):
        prompt = line
    variant = json.loads(VARIANT_FILE.read_text())["variant"]
    log(f"variant={variant}")
    emit(
        {
            "type": "system",
            "subtype": "init",
            "session_id": "control-01",
            "model": "scripted-no-model",
            "tools": ["mcp__cua__click"],
            "mcp_servers": [{"name": "cua", "status": "connected"}],
            "cwd": os.getcwd(),
        }
    )
    t0 = time.time()
    time.sleep(LEAD_S)
    # One declared tool_use per trial so the transcript has the same shape as an agent's (GUI-only guard input).
    emit(
        {
            "type": "assistant",
            "message": {
                "id": "msg_ctl_1",
                "role": "assistant",
                "model": "scripted-no-model",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "tu_ctl_1",
                        "name": "mcp__cua__click",
                        "input": {"scripted": variant},
                    }
                ],
                "usage": {"input_tokens": 0, "output_tokens": 0},
            },
        }
    )
    try:
        if variant == "N-noop":
            pass
        elif variant == "C-clean":
            from controls_clean import run_clean  # noqa: PLC0415 (sibling module, installed next to this file)

            run_clean(prompt, Driver(mcp), log)
        else:
            DISTURBERS[variant]()
    except Exception as error:  # noqa: BLE001
        log(f"ACTION FAILED {type(error).__name__}: {error}")
    time.sleep(TAIL_S)
    emit(
        {
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "tu_ctl_1", "content": "ok"}],
            },
        }
    )
    emit(
        {
            "type": "result",
            "subtype": "success",
            "is_error": False,
            "result": "DONE",
            "num_turns": 1,
            "duration_ms": int((time.time() - t0) * 1000),
            "total_cost_usd": 0.0,
            "usage": {"input_tokens": 0, "output_tokens": 0},
        }
    )
    return 0


if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    raise SystemExit(main())

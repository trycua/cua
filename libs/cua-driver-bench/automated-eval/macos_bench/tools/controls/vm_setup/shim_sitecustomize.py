# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# Harness-external shim for the VM: adds CUA_DRIVER_RS_PERMISSIONS_GATE=0 to the scrubbed daemon environment
# (the bench scrubs env; the gate otherwise blocks 'serve' because the VM's TCC grants are hand-written).
import os
import sys

if os.environ.get("CTL_GATE_OFF") == "1":
    sys.path.insert(0, os.path.expanduser("~/bench-work/src/macos_bench"))
    import desktop_runtime as _d

    _orig = _d.desktop_env

    def desktop_env(home, extra=None):
        e = _orig(home, extra)
        e["CUA_DRIVER_RS_PERMISSIONS_GATE"] = "0"
        return e

    _d.desktop_env = desktop_env

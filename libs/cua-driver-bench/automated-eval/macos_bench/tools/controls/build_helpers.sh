#!/bin/zsh
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# CONTROL-01: build the disturber helper next to the scripts (needs xcrun swiftc; VM only)
cd "$(dirname "$0")" && xcrun swiftc -O RaiseHelper.swift -o RaiseHelper && codesign --force --sign - RaiseHelper && echo built
xcrun swiftc -O GestureHelper.swift -o GestureHelper && codesign --force --sign - GestureHelper && echo built-gesture
xcrun swiftc -O DisplayHelper.swift -o DisplayHelper && codesign --force --sign - DisplayHelper && echo built-display
xcrun swiftc -O WindowHelper.swift -o WindowHelper && codesign --force --sign - WindowHelper && echo built-window
xcrun swiftc -O DndFixture.swift -o DndFixture && codesign --force --sign - DndFixture && echo built-dnd

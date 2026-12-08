#!/bin/zsh
# CONTROL-01: build the disturber helper next to the scripts (needs xcrun swiftc; VM only)
cd "$(dirname "$0")" && xcrun swiftc -O RaiseHelper.swift -o RaiseHelper && codesign --force --sign - RaiseHelper && echo built

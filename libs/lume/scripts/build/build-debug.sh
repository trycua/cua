#!/bin/sh

# A failed step must not go on to sign and ship what an earlier build left.
set -e

# Get the directory where this script is located
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

# Navigate to the lume root directory (two levels up from scripts/build/)
LUME_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"

cd "$LUME_DIR"

swift build --product lume
# macOS kills an ad-hoc signed binary that has the restricted
# com.apple.vm.networking entitlement, so use the local entitlements.
codesign --force --entitlements resources/lume.local.entitlements --sign - .build/debug/lume

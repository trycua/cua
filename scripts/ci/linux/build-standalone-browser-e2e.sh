#!/usr/bin/env bash
# Build one Linux bundle for all X11 browsers. The Electron launcher needs
# the adjacent .bin, shared libraries and resources, including their modes.
set -euo pipefail
[ "$(ulimit -Sn)" = unlimited ] || [ "$(ulimit -Sn)" -ge 10240 ] || ulimit -Sn 10240 2>/dev/null || ulimit -Sn "$(ulimit -Hn)" 2>/dev/null || true # nofile-limit

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
archive="$(realpath "${1:?usage: build-standalone-browser-e2e.sh OUTPUT.tar}")"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

cd "$repo_root/libs/cua-driver/rust"
release="${CARGO_TARGET_DIR:-target}/release"
mkdir "$stage/driver"
# CD supplies the release build with both portal features directly to each shard.
# Never pick up a binary from the build cache in that mode.
if [[ "${CUA_E2E_BROWSER_DRIVER_FROM_CD:-0}" != 1 ]]; then
  cargo build --locked --release -p cua-driver --features portal-input,portal-capture
  install -m755 "$release/cua-driver" "$stage/driver/cua-driver"
fi
cargo build --locked --release -p cua-driver-testkit --bin cua-e2e-report
# Use Cargo's exact hashed executable, even with old builds in target/release/deps.
test_exe="$(cargo test --locked --release -p cua-driver-e2e --features portal-input,portal-capture \
  --test standalone_browser_behavior_test --no-run --message-format=json,json-render-diagnostics |
  jq -er 'select(.reason == "compiler-artifact" and .target.name == "standalone_browser_behavior_test" and .executable) | .executable')"

CUA_E2E_FRESH_FIXTURE_STATE=1 ../tests/fixtures/apps/cross-platform/electron/build.sh
sentinel=test-apps/harness-electron/CuaTestHarness.Electron
if [[ ! -x "$sentinel" || ! -x "$sentinel.bin" ]]; then
  echo "Missing Electron sentinel" >&2
  exit 1
fi

install -Dm755 "$test_exe" "$stage/tests/standalone_browser_behavior_test"
install -Dm755 "$release/cua-e2e-report" "$stage/report/cua-e2e-report"
tar -cf "$archive" -C "$stage" driver tests report -C "$PWD" test-apps/harness-electron

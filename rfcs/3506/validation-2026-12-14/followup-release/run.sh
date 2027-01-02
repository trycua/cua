#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=${REPRO_ROOT:?set REPRO_ROOT to the isolated reproduction root}
binary=$root/releases/latest/unpacked/cua-driver
for n in 1 2 3 4 5; do
  run=$here/run-$n
  mkdir "$run"
  sha256sum "$binary" | tee "$run/binary.sha256"
  test "$(sha256sum "$binary" | cut -d' ' -f1)" = f7f11e99f6b9a0bdae3f4485449128426229197698e772ac7801f7afbfb87632
  git -C "$root/worktree" rev-parse HEAD > "$run/source-head.txt"
  podman image inspect localhost/cua-kwin-target-helper-test-driverlib:latest > "$run/image.json"
  podman run --rm --network none -e LANG=C.UTF-8 -e GDK_BACKEND=wayland -e PYTHONDONTWRITEBYTECODE=1 \
    -v "$root/worktree/libs/cua-driver/kwin-target-helper:/helper:ro" \
    -v "$here:/followup:ro" -v "$run:/output:rw" \
    -v "$binary:/driver/cua-driver:ro" \
    localhost/cua-kwin-target-helper-test-driverlib:latest \
    dbus-run-session -- bash /followup/session.sh > "$run/session.log" 2>&1
  echo "completed run $n"
done

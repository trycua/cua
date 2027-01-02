#!/usr/bin/env bash
# Exercise the host helper without starting a VM or touching the host's run store.
set -euo pipefail
helper="$(cd "$(dirname "${BASH_SOURCE[0]}")/../scripts" && pwd)/verify-macos.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export HOME="$tmp" PATH="$tmp:$PATH" CUA_LUME_E2E_RUNS="$tmp/runs"
export LUME_E2E="$tmp/lume-e2e"
printf '#!/bin/sh\necho Darwin\n' > "$tmp/uname"
cat > "$LUME_E2E" <<'EOF'
#!/bin/sh
printf '%s\n' lume-e2e "$@" >> "$HOME/calls"
EOF
chmod +x "$tmp/uname" "$LUME_E2E"

src="$tmp/clean checkout"
git init -q "$src"
git -C "$src" -c user.name=Test -c user.email=test@example.invalid commit -q --allow-empty -m fixture
sha="$(git -C "$src" rev-parse HEAD)"

status=0
"$helper" --source "$src" full --standalone-browser 2>"$tmp/error" || status=$?
if [[ $status != 2 || -e "$tmp/calls" ]]; then
  echo "Expected the removed option to be rejected before calling lume-e2e (exit $status)" >&2
  exit 1
fi
grep -q '^usage:' "$tmp/error"
if grep -q -- '--standalone-browser' "$tmp/error"; then
  echo "Usage still advertises the removed option" >&2
  exit 1
fi

"$helper" --source "$src" full
diff -u - "$tmp/calls" <<EOF
lume-e2e
--doctor
lume-e2e
--source
$src
--sha
$sha
EOF

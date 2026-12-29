#!/usr/bin/env bash
# Download the Cua Driver installer scripts that cua.ai serves into <dir>, and
# fail unless each one is byte for byte a version recently on main. The website
# proxies main with a few minutes of caching, so the current version or one just
# before it is expected; anything else was not reviewed and must not run.
#
# Usage: fetch_branded_installers.sh <dir>   (from a trycua/cua checkout)
set -euo pipefail

dir="${1:?usage: fetch_branded_installers.sh <dir>}"
base_url="${CUA_BRANDED_BASE_URL:-https://cua.ai/driver}"
main="refs/remotes/origin/main"
scripts=libs/cua-driver/scripts

git fetch --quiet --no-tags --depth=50 --filter=blob:none origin "+refs/heads/main:$main"
mkdir -p "$dir"

failed=0
# install.sh and install.ps1 fetch the other three from cua.ai when they run.
for name in install.sh install.ps1 _install-rust.sh _install-common.sh _install-common.psm1; do
  curl -fsSL --retry 5 --retry-delay 2 --retry-all-errors --connect-timeout 20 \
    -o "$dir/$name" "$base_url/$name"
  # --no-filters: hash the served bytes, without line-ending conversion.
  served="$(git hash-object --no-filters "$dir/$name")"
  matched=""
  while read -r commit; do
    if [ "$(git rev-parse --verify --quiet "$commit:$scripts/$name" || true)" = "$served" ]; then
      matched="$commit"
      break
    fi
  done < <(git rev-list "$main")
  if [ -n "$matched" ]; then
    echo "$name: matches main at $matched"
  else
    echo "::error::$base_url/$name (git blob $served) is not a recent version of $scripts/$name on main" >&2
    rm -f "$dir/$name"
    failed=1
  fi
done
exit "$failed"

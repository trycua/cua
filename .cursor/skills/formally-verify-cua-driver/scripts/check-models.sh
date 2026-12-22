#!/usr/bin/env bash
# Run every TLA+ model in models.tsv with TLC and compare each result with its
# expected one. Exit 0 only when every row matches.
#   check-models.sh            all rows
#   check-models.sh session    rows whose config path contains "session"
# Needs Python 3.9+ and Java 11+ on PATH (or JAVA=...). Downloads tla2tools.jar v1.7.4 once
# into $TLA2TOOLS_CACHE (default ~/.cache/cua-driver-tla) and checks its sha256.
set -euo pipefail
SKILL="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FILTER="${1:-}"
JAVA="${JAVA:-java}"
JAR_VERSION=1.7.4
JAR_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
CACHE="${TLA2TOOLS_CACHE:-$HOME/.cache/cua-driver-tla}"
JAR="${TLA2TOOLS:-$CACHE/tla2tools-$JAR_VERSION.jar}"

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
if [[ ! -f "$JAR" ]]; then
  mkdir -p "$(dirname "$JAR")"
  curl -fsSL -o "$JAR.part" \
    "https://github.com/tlaplus/tlaplus/releases/download/v$JAR_VERSION/tla2tools.jar"
  mv "$JAR.part" "$JAR"
fi
[[ "$(sha256 "$JAR")" == "$JAR_SHA256" ]] || { echo "tla2tools.jar sha256 mismatch: $JAR" >&2; exit 2; }

exec python3 -I "$SKILL/scripts/check_models.py" "$JAVA" "$JAR" "$FILTER"

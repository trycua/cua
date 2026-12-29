# shellcheck shell=bash
# Sourced via BASH_ENV only by rust-cache. Its two seed lookups use
# "timeout SECONDS gh ...". Keep the same bounds without installing Homebrew.
if ! command -v timeout >/dev/null; then
  timeout() {
    python3 -c '
import subprocess
import sys

try:
    sys.exit(subprocess.call(sys.argv[2:], timeout=int(sys.argv[1])))
except subprocess.TimeoutExpired:
    sys.exit(124)
' "$@"
  }
fi

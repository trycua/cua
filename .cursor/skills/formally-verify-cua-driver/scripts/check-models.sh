#!/usr/bin/env bash
# Optional argument selects configs by substring. Keep the runner offline.
set -euo pipefail
exec python3 -I -u "$(dirname "${BASH_SOURCE[0]}")/check_models.py" "${1:-}"

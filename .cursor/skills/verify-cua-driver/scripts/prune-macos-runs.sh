#!/usr/bin/env bash
# Retention for the lume-e2e wrapper's run store (see ../macos-lume.md).
#
# Every collected run (it has result.json and no run.lock) loses source.tar,
# which `git archive` rebuilds from its SHA, and evidence.tar when the
# extracted evidence/ is present, so one copy of the evidence remains.
# A collected run whose result.json is older than the retention age keeps only
# result.json, unless an open trycua/cua pull request or issue cites it: its
# SHA is an open PR head, or an open PR or issue body names its run dir, full
# SHA or 7-character short SHA. When GitHub cannot be read, no run is pruned
# for age. A run that holds run.lock or has no result.json is never touched.
set -euo pipefail
usage() {
  echo 'usage: prune-macos-runs.sh [--dry-run] [--days N] [RUNS_DIR]' >&2
  exit 2
}
DRY_RUN=0
DAYS="${CUA_LUME_E2E_RETENTION_DAYS:-7}"
RUNS=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) DRY_RUN=1; shift ;;
    --days) [[ $# -ge 2 ]] || usage; DAYS="$2"; shift 2 ;;
    -*) usage ;;
    *) [[ -z "$RUNS" ]] || usage; RUNS="$1"; shift ;;
  esac
done
[[ "$DAYS" =~ ^[0-9]+$ ]] || usage
RUNS="${RUNS:-$HOME/.local/share/cua-lume-e2e/runs}"
REPO="${CUA_LUME_E2E_REPO:-trycua/cua}"
if [[ ! -d "$RUNS" ]]; then
  echo "prune: no run store at $RUNS"
  exit 0
fi

remove() {
  if (( DRY_RUN )); then
    echo "would remove $1"
  else
    rm -rf -- "$1"
    echo "removed $1"
  fi
}

# Text that keeps an old run: open PR heads and open PR and issue bodies.
citations=""
citations_ok=0
if command -v gh >/dev/null 2>&1 \
  && prs="$(gh pr list --repo "$REPO" --state open --limit 1000 --json headRefOid,body \
    --jq '.[] | .headRefOid, .body' 2>/dev/null)" \
  && issues="$(gh issue list --repo "$REPO" --state open --limit 1000 --json body \
    --jq '.[].body' 2>/dev/null)"; then
  citations="$prs"$'\n'"$issues"
  citations_ok=1
else
  echo "prune: cannot list open $REPO pull requests and issues with gh; no run is pruned for age" >&2
fi

cited() {
  local run_dir="$1" sha
  sha="$(jq -r '.sha // empty' "$run_dir/result.json" 2>/dev/null || true)"
  grep -qF -- "$(basename "$run_dir")" <<<"$citations" && return 0
  [[ -n "$sha" ]] || return 1
  grep -qF -- "$sha" <<<"$citations" && return 0
  [[ ${#sha} -ge 7 ]] && grep -qwF -- "${sha:0:7}" <<<"$citations"
}

for run_dir in "$RUNS"/*/; do
  run_dir="${run_dir%/}"
  [[ -d "$run_dir" && ! -L "$run_dir" ]] || continue
  # A running or uncollected run is left alone.
  [[ -e "$run_dir/run.lock" || ! -f "$run_dir/result.json" ]] && continue
  if (( citations_ok )) && [[ -n "$(find "$run_dir/result.json" -mtime +"$DAYS")" ]] \
    && ! cited "$run_dir"; then
    for entry in "$run_dir"/* "$run_dir"/.[!.]* "$run_dir"/..?*; do
      [[ -e "$entry" || -L "$entry" ]] || continue
      [[ "$(basename "$entry")" == result.json ]] || remove "$entry"
    done
    continue
  fi
  [[ -e "$run_dir/source.tar" ]] && remove "$run_dir/source.tar"
  if [[ -e "$run_dir/evidence.tar" && -d "$run_dir/evidence" ]] \
    && [[ -n "$(ls -A "$run_dir/evidence")" ]]; then
    remove "$run_dir/evidence.tar"
  fi
done
exit 0

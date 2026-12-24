#!/usr/bin/env bash
# Driver records a pending status before dispatch, then checks it once after
# verifying the archives. Only that gate may defer. Publication must recheck
# the same green status ID and full digest. See cua_driver_staging.py.
#
# Spaces retains its own bounded wait and explicit break-glass inputs.
# Usage: require_staging_smoke.sh <component> <sha> [--defer]
set -euo pipefail

component="${1:?component}"
sha="${2:?sha}"
if [[ "$component" == cua-driver ]]; then
  mode=require
  if [[ "${3:-}" == --defer ]]; then mode=gate; fi
  exec python3 "$(dirname "$0")/cua_driver_staging.py" "$mode" "$sha"
fi
repo="${GITHUB_REPOSITORY:?}"
summary="${GITHUB_STEP_SUMMARY:-/dev/null}"

if [ "${SKIP_STAGING_GATE:-false}" = true ]; then
  if [ -z "${SKIP_REASON// }" ]; then
    echo "::error title=Staging gate::skip_staging_gate needs a reason (skip_staging_reason)"
    exit 1
  fi
  msg="STAGING GATE BYPASSED for $component at $sha by ${GITHUB_ACTOR:-unknown}: $SKIP_REASON"
  echo "::error title=BREAK-GLASS::$msg"
  echo "### :rotating_light: $msg" >> "$summary"
  exit 0
fi

context="staging-smoke/$component"
max_age=$(( ${MAX_AGE_HOURS:-336} * 3600 ))
# The smoke is started by the tag run (request_staging_smoke.sh) and takes a
# while, so a missing or pending status is waited for up to WAIT_MINUTES
# (default 0 = check once). A failed or errored status, a stale one or one
# without a digest still fails at once.
deadline=$(( $(date -u +%s) + ${WAIT_MINUTES:-0} * 60 ))
while :; do
  # Newest status per context first (combined status API).
  row="$(gh api "repos/$repo/commits/$sha/status" --paginate \
    --jq ".statuses[] | select(.context == \"$context\") | [.state, .updated_at, .description, .target_url] | @tsv" \
    | head -n1 || true)"
  state=missing
  if [ -n "$row" ]; then
    IFS=$'\t' read -r state updated desc url <<<"$row"
  fi
  case "$state" in
    success) break ;;
    missing|pending)
      if [ "$(date -u +%s)" -ge "$deadline" ]; then
        if [ "$state" = missing ]; then
          echo "::error title=Staging gate::no '$context' status on $sha. Run the staging smoke for this commit first."
        else
          echo "::error title=Staging gate::'$context' on $sha is still pending ($url)"
        fi
        exit 1
      fi
      echo "Waiting for '$context' on $sha ($state); next check in 60 s"
      sleep 60
      ;;
    *)
      echo "::error title=Staging gate::'$context' on $sha is '$state', not success ($url)"
      exit 1
      ;;
  esac
done
age=$(( $(date -u +%s) - $(date -u -d "$updated" +%s) ))
if [ "$age" -gt "$max_age" ]; then
  echo "::error title=Staging gate::'$context' on $sha is stale ($updated)"
  exit 1
fi
case "$desc" in
  *sha256:*) ;;
  *) echo "::error title=Staging gate::'$context' on $sha has no artifact digest in its description"; exit 1 ;;
esac
echo "Staging smoke green for $component at $sha: $desc ($url)"
echo "Staging gate: $component $sha green ($desc) $url" >> "$summary"

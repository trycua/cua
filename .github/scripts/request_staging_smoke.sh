#!/usr/bin/env bash
# Starts the staging smoke for a release candidate (CUA-1993). Sends a
# repository_dispatch of type cua-release-candidate to trycua/cloud, whose
# spaces-staging-smoke workflow runs the smoke and posts the commit status
# "staging-smoke/<component>" that require_staging_smoke.sh waits for.
#
#   GH_TOKEN=<contents:write on trycua/cloud> request_staging_smoke.sh <component> <sha>
#
# Dispatch errors fail the request job. Driver requires its success before
# the one-shot gate. Spaces can also receive a smoke from the cloud poller.
set -uo pipefail

component="${1:?component}"
sha="${2:?sha}"
summary="${GITHUB_STEP_SUMMARY:-/dev/null}"

if [ -z "${GH_TOKEN:-}" ]; then
  echo "::error title=Staging smoke::no token for trycua/cloud (the release app could not mint one: is it installed on trycua/cloud with contents:write?); start the smoke by hand: gh workflow run spaces-staging-smoke.yml -R trycua/cloud -f component=$component -f sha=$sha"
  exit 1
fi
if gh api repos/trycua/cloud/dispatches \
    -f event_type=cua-release-candidate \
    -f "client_payload[component]=$component" \
    -f "client_payload[sha]=$sha" >/dev/null; then
  echo "Requested the staging smoke for $component at $sha" | tee -a "$summary"
else
  echo "::error title=Staging smoke::could not send the cua-release-candidate dispatch to trycua/cloud (the release app needs contents:write there); start the smoke by hand: gh workflow run spaces-staging-smoke.yml -R trycua/cloud -f component=$component -f sha=$sha"
  exit 1
fi

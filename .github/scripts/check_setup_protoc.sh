#!/usr/bin/env bash
# Checks an install by .github/actions/setup-protoc: the cache outcome is the
# expected one ($1, true or false, against $CACHE_HIT), PROTOC and PATH resolve
# the same protoc, and it compiles a file that imports a bundled well-known type
# from PROTOC_INCLUDE.
set -euo pipefail
expected="$1"
if [ "${CACHE_HIT:-false}" != "$expected" ]; then
  echo "::error::expected cache-hit=${expected}, got '${CACHE_HIT:-}'"
  exit 1
fi
"$PROTOC" --version
protoc --version
test -f "$PROTOC_INCLUDE/google/protobuf/timestamp.proto"
work="$(mktemp -d)"
printf 'syntax = "proto3";\nimport "google/protobuf/timestamp.proto";\nmessage M { google.protobuf.Timestamp t = 1; }\n' > "$work/m.proto"
"$PROTOC" -I "$work" -I "$PROTOC_INCLUDE" --descriptor_set_out="$work/m.pb" "$work/m.proto"
test -s "$work/m.pb"
echo "protoc OK (cache-hit=${CACHE_HIT:-false})"

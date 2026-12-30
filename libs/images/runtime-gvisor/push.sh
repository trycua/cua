#!/usr/bin/env bash
# Pushes the disks build.sh wrote to ghcr.io/trycua/runtime-gvisor as OCI
# artifacts: one manifest per arch (<tag>-<arch>, a single gzip raw-disk
# layer) and an index (<tag>). Tags are written once and never moved (no
# floating tag: the SDK pins each arch's layer digest in cua-vmm's
# managed.rs), so check-tag-safety.sh refuses a re-push of a different disk.
# Both arches' disks must be in OUT_DIR: nothing is pushed otherwise, because
# an index without one of them could never be corrected. A run that stopped
# halfway can be repeated: an arch already published with the same disk is kept.
#
#   libs/images/runtime-gvisor/push.sh 0.1.0-rc1 out/
#
# Needs oras, jq and a registry login (oras login ghcr.io, or REGISTRY_CONFIG).
# Prints each arch's layer digest and size for managed.rs.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
# shellcheck source=versions.env
. "$here/versions.env"

tag="${1:?usage: push.sh TAG OUT_DIR}"
out="${2:?usage: push.sh TAG OUT_DIR}"
repo="${REPO:-ghcr.io/trycua/runtime-gvisor}"
case "$tag" in
"$RUNTIME_VERSION" | "$RUNTIME_VERSION"-rc[0-9]*) ;;
*) echo "tag must be $RUNTIME_VERSION or $RUNTIME_VERSION-rcN (versions.env)" >&2; exit 2 ;;
esac
cfg=()  # expanded with ${cfg[@]+...}: bash 3.2 (macOS) calls an empty array unbound
[ -n "${REGISTRY_CONFIG:-}" ] && cfg=(--registry-config "$REGISTRY_CONFIG")

for arch in arm64 amd64; do
    file="runtime-gvisor-$RUNTIME_VERSION-$arch.raw.gz"
    [ -f "$out/$file" ] || { echo "no $arch disk in $out ($file): nothing was pushed" >&2; exit 2; }
    (cd "$out" && shasum -a 256 -c "$file.sha256" >/dev/null)
done
"$root/scripts/images/check-tag-safety.sh" "$repo:$tag"

# Both arch tags are checked before anything is pushed.
todo=()
for arch in arm64 amd64; do
    ref="$repo:$tag-$arch" rc=0
    digest="sha256:$(cut -d' ' -f1 "$out/runtime-gvisor-$RUNTIME_VERSION-$arch.raw.gz.sha256")"
    said="$("$root/scripts/images/check-tag-safety.sh" "$ref" 2>&1)" || rc=$?
    if [ "$rc" = 0 ]; then
        todo+=("$arch")
    elif [ "$rc" = 1 ] && [ "$(oras manifest fetch ${cfg[@]+"${cfg[@]}"} "$ref" | jq -r '[.layers[].digest] | join(" ")')" = "$digest" ]; then
        said="kept    $ref (already this disk)"
    else
        echo "$said" >&2
        exit "$rc"
    fi
    echo "$said" >&2
done

children=()
for arch in arm64 amd64; do
    file="runtime-gvisor-$RUNTIME_VERSION-$arch.raw.gz"
    digest="sha256:$(cut -d' ' -f1 "$out/$file.sha256")"
    [[ " ${todo[*]-} " != *" $arch "* ]] || (cd "$out" && oras push ${cfg[@]+"${cfg[@]}"} "$repo:$tag-$arch" \
        --artifact-type application/vnd.trycua.runtime.v1 \
        --annotation "org.opencontainers.image.source=https://github.com/trycua/cua" \
        --annotation "org.opencontainers.image.version=$tag" \
        --annotation "org.opencontainers.image.description=Cua built-in Linux runtime VM disk (Colima $COLIMA_VERSION, gVisor $GVISOR_VERSION)" \
        --annotation "ai.cua.runtime.arch=$arch" \
        --annotation "ai.cua.runtime.gvisor=$GVISOR_VERSION" \
        --annotation "ai.cua.runtime.colima=$COLIMA_VERSION" \
        "$file:application/vnd.trycua.runtime.disk.raw.v1+gzip" >/dev/null)
    children+=("$repo:$tag-$arch")
    size="$(wc -c < "$out/$file" | tr -d ' ')"
    echo "$arch layer $digest size $size"
done
oras manifest index create ${cfg[@]+"${cfg[@]}"} "$repo:$tag" "${children[@]}" \
    --annotation "org.opencontainers.image.source=https://github.com/trycua/cua" >/dev/null
echo "pushed $repo:$tag (${children[*]})"

#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-Apache-2.0
# Install just crane from the pinned upstream Linux release. Check the
# archive against the reviewed digest before reading even its tar headers.
set -euo pipefail

version=v0.20.6
case "$(uname -m)" in
    x86_64)
        arch=x86_64
        asset=263755504
        sha=c1d593d01551f2c9a3df5ca0a0be4385a839bd9b86d4a76e18d7b17d16559127 ;;
    aarch64|arm64)
        arch=arm64
        asset=263755497
        sha=fc0515857bc38e4ddd2d37a5ab03fb5959449c7b2d4ad759bcc1174ac0cad91b ;;
    *) echo "Unsupported crane architecture" >&2; exit 1 ;;
esac
dir="${1:-${RUNNER_TEMP:?}/crane-bin}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
url="https://github.com/google/go-containerregistry/releases/download/$version/go-containerregistry_Linux_$arch.tar.gz"
fetch=(curl -fsSL --retry 3 --retry-all-errors --connect-timeout 10 --max-time 60 -o "$tmp/archive")
"${fetch[@]}" "$url" || "${fetch[@]}" -H 'Accept: application/octet-stream' \
    "https://api.github.com/repos/google/go-containerregistry/releases/assets/$asset"
echo "$sha  $tmp/archive" | sha256sum --check
tar -xzf "$tmp/archive" -C "$tmp" crane
install -Dm755 "$tmp/crane" "$dir/crane"
if [[ $# == 0 && -n "${GITHUB_PATH:-}" ]]; then echo "$dir" >> "$GITHUB_PATH"; fi

#!/usr/bin/env bash
# Install gVisor's runsc (checksum-verified) and register it as a docker
# runtime on a CI runner. Idempotent. Needs sudo; never run on a laptop.
#
# The release and the SHA-512 of its tarball are pinned per arch here, the same
# ones as libs/images/runtime-gvisor/versions.env. A checksum published next to
# the file proves nothing: whoever can replace one can replace both.
#
# GVISOR_VERSION selects another release, never "latest", and then
# GVISOR_SHA512 must give the SHA-512 of its gvisor.tar.bz2 for this arch.
set -euo pipefail
if docker info --format '{{json .Runtimes}}' 2>/dev/null | grep -q '"runsc"'; then
    echo "runsc already registered"; exit 0
fi
default_version=20260921.0
version="${GVISOR_VERSION:-$default_version}"
arch="$(uname -m)"
case "$arch" in
    x86_64) sha=7c899979bed334f0987888c41e545cede8e1f7e67a257978c8de244c3867e32bc30d08491e9af36720273c502acd01d8d86c9844ebcbe125790c43fe6bdf563e ;;
    aarch64) sha=9438f926b8fadee8c0b8c5c2c954cfc957618acd5d9e1d669e442a9366412dd8794e210b9ce8c7a880a49c8ee9f4f040943a11edae00893d2b22ca844c61de93 ;;
    *) echo "no pinned gVisor for $arch" >&2; exit 1 ;;
esac
[[ "$version" =~ ^[0-9]{8}\.[0-9]+$ ]] || {
    echo "GVISOR_VERSION=$version is not a pinned release (want YYYYMMDD.N, not latest)" >&2; exit 1; }
if [ "$version" != "$default_version" ]; then
    sha="${GVISOR_SHA512:-}"
fi
[[ "$sha" =~ ^[0-9a-f]{128}$ ]] || {
    echo "gVisor $version needs GVISOR_SHA512, the SHA-512 of its gvisor.tar.bz2 for $arch" >&2; exit 1; }
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$work/gvisor.tar.bz2" \
    "https://storage.googleapis.com/gvisor/releases/release/$version/$arch/gvisor.tar.bz2"
echo "$sha  $work/gvisor.tar.bz2" | sha512sum -c -
tar -xjf "$work/gvisor.tar.bz2" -C "$work" runsc containerd-shim-runsc-v1
sudo install -m 0755 "$work/runsc" /usr/local/bin/runsc
sudo install -m 0755 "$work/containerd-shim-runsc-v1" /usr/local/bin/containerd-shim-runsc-v1
sudo /usr/local/bin/runsc install
sudo systemctl restart docker
/usr/local/bin/runsc --version | sed -n 1p
docker info --format '{{json .Runtimes}}'

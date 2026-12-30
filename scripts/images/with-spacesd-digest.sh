#!/usr/bin/env bash
# Run an image build command, adding the verified digest of the cua-spacesd
# release it takes:
#
#   with-spacesd-digest.sh SOURCE VERSION ARCH COMMAND...
#
# With SOURCE=release, COMMAND gets `--build-arg CUA_SPACESD_SHA256=<digest>`
# for the linux/ARCH archive; the Dockerfiles refuse a release they do not pin
# without it. With any other SOURCE, COMMAND runs unchanged.
#
# The digest comes from the release's SHA256SUMS, and only after its keyless
# Sigstore bundle proves that cd-cua-spacesd.yml of trycua/cua wrote it while
# running at the tag cua-spacesd-v<VERSION>. Another workflow, branch, tag or
# repository does not verify, and there is no unsigned fallback.
set -euo pipefail

die() { echo "with-spacesd-digest: $*" >&2; exit 1; }

[ $# -ge 4 ] || { echo "usage: with-spacesd-digest.sh SOURCE VERSION ARCH COMMAND..." >&2; exit 2; }
source="$1" version="$2" arch="$3"
shift 3
[ "$source" = release ] || exec "$@"

version="${version#cua-spacesd-v}"
version="${version#v}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    die "spacesd_version=$version is not a pinned release (want X.Y.Z, not latest)"
case "$arch" in
    amd64) asset=cua-spacesd-linux-x86_64.tar.gz ;;
    arm64) asset=cua-spacesd-linux-aarch64.tar.gz ;;
    *) die "no cua-spacesd release for $arch" ;;
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
https_get() {
    curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 \
        --retry 5 --retry-all-errors --retry-delay 2 -o "$1" "$2"
}

# The digests are those of cosign's signed cosign_checksums.txt; move them with
# the version. .github/scripts/fetch_static_spacesd.sh pins the same release.
cosign_version=3.1.7
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) cosign=cosign-linux-amd64 sha=51c91de4d1a42872db0067b48518175e8cb08f6c1d53c21bdc8cb1c552f53afe ;;
    Linux-aarch64) cosign=cosign-linux-arm64 sha=c84ae4e7cf6e53144927a255cc74f160d737d916332d2e78eec681ec33b90977 ;;
    Darwin-arm64) cosign=cosign-darwin-arm64 sha=b631fe3891235e5359c0564b789b958862b36cb16ef476954caac7e57c150522 ;;
    *) die "no pinned cosign for $(uname -s)-$(uname -m)" ;;
esac
https_get "$work/cosign" "https://github.com/sigstore/cosign/releases/download/v$cosign_version/$cosign" ||
    die "cannot download cosign $cosign_version"
echo "$sha  $work/cosign" | shasum -a 256 -c - >&2 || die "$cosign $cosign_version does not match its pinned SHA-256"
chmod 0755 "$work/cosign"

tag="cua-spacesd-v$version"
for name in SHA256SUMS SHA256SUMS.sigstore.json; do
    https_get "$work/$name" "https://github.com/trycua/cua/releases/download/$tag/$name" ||
        die "cannot download $name of $tag"
done
"$work/cosign" verify-blob --bundle "$work/SHA256SUMS.sigstore.json" \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    --certificate-identity "https://github.com/trycua/cua/.github/workflows/cd-cua-spacesd.yml@refs/tags/$tag" \
    "$work/SHA256SUMS" >&2 || die "SHA256SUMS of $tag has no valid Sigstore signature from its release workflow"
digest="$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1 }' "$work/SHA256SUMS")"
[[ "$digest" =~ ^[0-9a-f]{64}$ ]] || die "SHA256SUMS of $tag does not have one digest for $asset"
echo "with-spacesd-digest: $asset of $tag is $digest" >&2
"$@" --build-arg "CUA_SPACESD_SHA256=$digest"

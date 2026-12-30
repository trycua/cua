"""Release files the builder downloads inside a guest: pinned to one version and
one SHA-256 here, and checked against it before they are unpacked.

A digest published next to a file proves nothing about it: whoever can replace
the file can replace the digest. So the expected digests are part of this
package, and a guest never asks the network for them.
"""

from __future__ import annotations

#: POSIX shell function: ``fetch_verified URL SHA256 FILE`` downloads URL to FILE
#: and fails unless its content has that SHA-256. FILE belongs in a directory
#: from ``mktemp -d``, so nobody else can change it after the check.
FETCH_VERIFIED_SH = r"""fetch_verified() {
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 5 -o "$3" "$1" || return 1
    if command -v sha256sum >/dev/null 2>&1; then
        got="$(sha256sum <"$3")" || return 1
    elif command -v shasum >/dev/null 2>&1; then
        got="$(shasum -a 256 <"$3")" || return 1
    else
        echo "cannot check $1: neither sha256sum nor shasum is installed" >&2
        return 1
    fi
    got="${got%% *}"
    if [ -z "$got" ] || [ "$got" != "$2" ]; then
        echo "$1: SHA-256 $got is not the pinned $2; not installing it" >&2
        return 1
    fi
}
"""

UV_VERSION = "0.12.19"

#: SHA-256 of ``uv-<target>.tar.gz``, from the ``.sha256`` files of the release:
#: https://github.com/astral-sh/uv/releases/tag/0.12.19. Update them with
#: ``UV_VERSION``. The Linux builds are the static ones, which run on glibc and
#: musl guests alike.
UV_SHA256 = {
    "x86_64-unknown-linux-musl": "db7278c9f57981338fddff1fb250e11964bc0a4fafcb9eed8303fdb117dc067b",
    "aarch64-unknown-linux-musl": "ad8d8448a2ff642ba62c2f684d7dd22a03f8eb3fc9918c2c3e8ec975f4ed6710",
    "x86_64-apple-darwin": "cb5fa57bafe68fc0fb94b17f06bee0b0b9a7feb94ccbd110445afa0696e39273",
    "aarch64-apple-darwin": "a9a8df1eedeb192f2e47e40e2faabfb387db4b850209118786d42f89dde3e0ba",
}

#: Puts ``uv`` on the PATH of a Linux or macOS guest, installing it into
#: ``~/.local/bin`` when the guest has none. Commands appended to it run only if
#: that worked.
INSTALL_UV_SH = (
    r"""set -e
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
"""
    + FETCH_VERIFIED_SH
    + r"""if ! command -v uv >/dev/null 2>&1; then
    (
        case "$(uname -s)-$(uname -m)" in
            Linux-x86_64|Linux-amd64) target=x86_64-unknown-linux-musl sha256=__LINUX_X86_64__ ;;
            Linux-aarch64|Linux-arm64) target=aarch64-unknown-linux-musl sha256=__LINUX_AARCH64__ ;;
            Darwin-x86_64) target=x86_64-apple-darwin sha256=__MACOS_X86_64__ ;;
            Darwin-arm64) target=aarch64-apple-darwin sha256=__MACOS_AARCH64__ ;;
            *) echo "no uv is pinned for $(uname -s) $(uname -m)" >&2; exit 1 ;;
        esac
        work="$(mktemp -d "${TMPDIR:-/tmp}/cua-uv.XXXXXX")"
        trap 'rm -rf "${work:?}"' EXIT
        fetch_verified "https://github.com/astral-sh/uv/releases/download/__VERSION__/uv-$target.tar.gz" \
            "$sha256" "$work/uv.tar.gz"
        tar -xzf "$work/uv.tar.gz" -C "$work" "uv-$target/uv" "uv-$target/uvx"
        mkdir -p "$HOME/.local/bin"
        install -m 0755 "$work/uv-$target/uv" "$work/uv-$target/uvx" "$HOME/.local/bin/"
    )
fi
""".replace("__VERSION__", UV_VERSION)
    .replace("__LINUX_X86_64__", UV_SHA256["x86_64-unknown-linux-musl"])
    .replace("__LINUX_AARCH64__", UV_SHA256["aarch64-unknown-linux-musl"])
    .replace("__MACOS_X86_64__", UV_SHA256["x86_64-apple-darwin"])
    .replace("__MACOS_AARCH64__", UV_SHA256["aarch64-apple-darwin"])
)

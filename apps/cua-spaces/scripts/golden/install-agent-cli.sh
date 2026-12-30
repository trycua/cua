#!/bin/bash
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

# install-agent-cli.sh — install the coding-agent CLI that runs inside a Space.
#
# A Space is only useful if an agent can actually run in it. The CLI is the
# binary; the *credentials* arrive separately by teleport (`teleport_app
# claude-code`), so nothing here logs in and nothing identity-bearing is baked.
#
# Without this the image looks complete and then fails at the last moment with
#   run-agent.sh: line 7: exec: claude: not found
# which is only visible once you try a real run.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=_verify.sh
. "$HERE/_verify.sh"
# shellcheck source=golden-pins.env
. "$HERE/golden-pins.env"

say()  { printf '\033[1;36m==> %s\033[0m\n' "$*"; }
fail() { echo "$*" >&2; exit 1; }

BIN="$HOME/.local/bin"
# The layout of Claude Code's own native install: one file per version, and a
# symlink on PATH. seed-tcc.sh resolves the grant target through that symlink.
VERSIONS="$HOME/.local/share/claude/versions"
WORK="$(mktemp -d)" || exit 1
trap 'rm -rf "$WORK"' EXIT

say "Installing Claude Code $CLAUDE_CODE_VERSION"
# A self-contained build. No sudo, no Node, and nothing written outside $HOME.
fetch_verified "$CLAUDE_CODE_URL" "$CLAUDE_CODE_SHA256" "$WORK/claude" || exit 1
verify_apple_signature "$WORK/claude" "$CLAUDE_CODE_TEAM" "$CLAUDE_CODE_IDENTIFIER" || exit 1
mkdir -p "$BIN" "$VERSIONS" || exit 1
install -m 755 "$WORK/claude" "$VERSIONS/$CLAUDE_CODE_VERSION" || fail "could not install Claude Code"
ln -sf "$VERSIONS/$CLAUDE_CODE_VERSION" "$BIN/claude" || fail "could not link $BIN/claude"

got="$("$BIN/claude" --version 2>/dev/null | head -1)"
case "$got" in
  "$CLAUDE_CODE_VERSION "*) ;;
  *) fail "claude reports '${got:-nothing}', expected $CLAUDE_CODE_VERSION" ;;
esac

say "Installed: $got"
echo "  path: $BIN/claude"
echo
echo "Credentials are NOT baked: teleport them at runtime with"
echo "  teleport_app <space> claude-code"

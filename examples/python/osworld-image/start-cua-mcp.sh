#!/usr/bin/env bash
# Expose `cua-driver mcp` (stdio) as MCP Streamable HTTP on port 3000, path /mcp,
# driving the OSWorld image's auto-login Xorg session (user `user`).
#
# Every request to /mcp needs `Authorization: Bearer <token>`. The service makes a
# random token at each boot and keeps it in its runtime directory (tmpfs, mode
# 0700), so no two VMs share one and the disk image never holds one. CORS stays
# off: no web page may call this service.
set -euo pipefail
TOKEN_FILE="${RUNTIME_DIRECTORY:?run by cua-driver-mcp.service}/token"
if [ ! -s "$TOKEN_FILE" ]; then
    # 256 bits as hex, written in one step so a reader never sees half a token.
    (umask 077; head -c 32 /dev/urandom | od -An -v -tx1 | tr -d ' \n' > "$TOKEN_FILE.new")
    [ "$(wc -c < "$TOKEN_FILE.new")" -eq 64 ] || { echo "could not create the MCP token" >&2; exit 1; }
    mv "$TOKEN_FILE.new" "$TOKEN_FILE"
fi
DISPLAY_NUM=""
for _ in $(seq 1 120); do
    SOCK=$(ls /tmp/.X11-unix/ 2>/dev/null | head -n 1 || true)
    if [ -n "$SOCK" ]; then DISPLAY_NUM=":${SOCK#X}"; break; fi
    sleep 1
done
export DISPLAY="${DISPLAY_NUM:-:0}"
export XAUTHORITY="${XAUTHORITY:-$HOME/.Xauthority}"
export PATH="/usr/local/bin:/opt/node/bin:$PATH"
# supergateway refuses to start when the key file is missing or empty.
exec /usr/local/bin/supergateway \
    --stdio "/usr/local/bin/cua-driver mcp" \
    --outputTransport streamableHttp --stateful --sessionTimeout 3600000 \
    --port 3000 --streamableHttpPath /mcp --healthEndpoint /healthz \
    --apiKeyFile "$TOKEN_FILE"

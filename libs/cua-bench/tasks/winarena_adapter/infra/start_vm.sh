#!/bin/bash

# Directory of QEMU's control socket (see ARGUMENTS in Dockerfile-WinArena)
if [ -L /run/cua-qmp ] || { [ -e /run/cua-qmp ] && [ ! -d /run/cua-qmp ]; }; then
    echo "ERROR: /run/cua-qmp must be a real directory" >&2
    exit 1
fi
install -d -m 0700 /run/cua-qmp || exit 1
chmod 0700 /run/cua-qmp || exit 1

/usr/bin/tini -s /run/entry.sh

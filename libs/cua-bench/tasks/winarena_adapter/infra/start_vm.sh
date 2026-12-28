#!/bin/bash

# Directory of QEMU's control socket (see ARGUMENTS in Dockerfile-WinArena)
install -d -m 0700 /run/cua-qmp || exit 1

/usr/bin/tini -s /run/entry.sh
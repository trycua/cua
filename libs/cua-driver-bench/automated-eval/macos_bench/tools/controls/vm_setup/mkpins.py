# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

import json
import sys
import os

X, version, mainsha, scriptsha = sys.argv[1:5]
W = os.path.expanduser("~/bench-work")
sys.path.insert(0, W + "/src/macos_bench")
import claude_arms as ca
from pathlib import Path

p = json.load(open(W + "/src/macos_bench/pins.json"))
p["cua_main"].update(
    note="bench-controls " + X,
    git_sha=None,
    version=version,
    version_string="cua-driver " + version,
    binary_sha256=mainsha,
    script_binary_sha256=scriptsha,
    skills_tree_sha256=ca.sha256_tree(Path(W + "/main-%s/cua-main/skills/cua-driver" % X)),
)
json.dump(p, open(W + "/pins-%s.json" % X, "w"), indent=1)
print("ok")

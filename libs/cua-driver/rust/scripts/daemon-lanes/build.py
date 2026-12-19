#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Build matched plain or instrumented daemons from committed source exports."""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
RUST = Path("libs/cua-driver/rust")
ROOT = HERE.parents[4]


def insert(path, before, code):
    text = path.read_text()
    if text.count(before) != 1:
        raise RuntimeError(f"Expected one injection point in {path}: {before!r}")
    path.write_text(text.replace(before, code + before))


def instrument(src):
    shutil.copy(HERE / "stats.rs", src)
    shutil.copy(HERE / "feed.rs", src / "live")
    insert(src / "main.rs", "fn main() -> std::process::ExitCode {", "mod stats;\n")
    insert(src / "main.rs", "    cua_driver_core::build_info::init(", "    stats::sample();\n")
    insert(src / "live/mod.rs", "mod camera;", "mod feed;\n")
    live = src / "live/mod.rs"
    hook = "feed::start(&mut live);"
    if "surface: Surface," in live.read_text():
        hook = "if matches!(surface, Surface::Live { .. }) { " + hook + " }"
    insert(live, "    transport::serve_io(", "    " + hook + "\n")
    # A deterministic, cancellable wait instead of platform input.
    # The request parser, admission, actor, Stop and replies are unchanged.
    insert(
        src / "live/transport.rs",
        "        Call::Turn(turn) => live.turn(",
        "        Call::Turn(t) if t.wait_ms == 500 => "
        "tokio::time::sleep(std::time::Duration::from_secs(2)).await,\n",
    )


def build(output, revision, probe, plain):
    if not plain and sys.platform != "linux":
        raise SystemExit("The replay probe and process counters require Linux and procfs.")
    output.mkdir(parents=True, exist_ok=True)
    ref = subprocess.check_output(
        ["git", "rev-parse", "--verify", f"{revision}^{{commit}}"], cwd=ROOT, text=True
    ).strip()
    env = dict(
        os.environ,
        CUA_DRIVER_GIT_SHA=ref,
        CARGO_PROFILE_RELEASE_LTO="off",
        CARGO_PROFILE_RELEASE_CODEGEN_UNITS="16",
    )
    target = Path(env.setdefault("CARGO_TARGET_DIR", str(ROOT / RUST / "target"))).resolve()
    env["CARGO_TARGET_DIR"] = str(target)
    print(f"Building {ref} in {target}", flush=True)
    with tempfile.TemporaryDirectory(dir=output) as directory:
        tree = Path(directory)
        # Export only driver sources. External path dependencies are read from
        # the checkout, which must match the measured dependency revisions.
        subprocess.run(
            [
                "git",
                "diff",
                "--quiet",
                ref,
                "--",
                "libs/cua/crates",
                "libs/cua/Cargo.toml",
                "libs/cua-driver/contract",
                "libs/cua-driver/wayland-helper",
                "libs/cua-driver/kwin-target-helper",
                "libs/cua-driver/hyprland-plugin",
            ],
            check=True,
            cwd=ROOT,
        )
        with subprocess.Popen(
            ["git", "archive", ref, str(RUST)], cwd=ROOT, stdout=subprocess.PIPE
        ) as archive:
            subprocess.run(["tar", "-x", "-C", tree], stdin=archive.stdout, check=True)
            if archive.wait():
                raise RuntimeError("git archive failed")
        (tree / "libs/cua").symlink_to(ROOT / "libs/cua")
        for name in ("wayland-helper", "contract", "kwin-target-helper", "hyprland-plugin"):
            (tree / RUST.parent / name).symlink_to(ROOT / RUST.parent / name)
        crate = tree / RUST / "crates/cua-driver"
        src = crate / "src"
        # Git archives carry the commit's mtime. Always rebuild both changed
        # crates, even when alternating older/newer source in one Cargo target.
        (src / "main.rs").touch()
        (crate.parent / "cua-driver-core/src/lib.rs").touch()
        args = [
            "cargo",
            "build",
            "--locked",
            "--release",
            "-p",
            "cua-driver",
            "--features",
            "experimental-realtime",
        ]
        # Never replace target/release/cua-driver with the synthetic fixture.
        binary = "cua-driver" if plain else "lane-daemon"
        if not plain:
            instrument(src)
            shutil.copy(src / "main.rs", src / "lane_daemon.rs")
            with (crate / "Cargo.toml").open("a") as manifest:
                manifest.write('\n[[bin]]\nname = "lane-daemon"\npath = "src/lane_daemon.rs"\n')
        args.extend(["--bin", binary])
        if probe:
            shutil.copy(HERE / "probe.rs", src)
            with (crate / "Cargo.toml").open("a") as manifest:
                manifest.write('\n[[bin]]\nname = "lane-probe"\npath = "src/probe.rs"\n')
            args.extend(["--bin", "lane-probe"])
        subprocess.run(args, cwd=tree / RUST, env=env, check=True)
        shutil.copy(target / "release" / binary, output / "cua-driver")
        if probe:
            shutil.copy(target / "release/lane-probe", output)
        (output / "revision").write_text(ref + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision")
    parser.add_argument("output", type=Path)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--probe", action="store_true", help="also build the dual-protocol consumer")
    group.add_argument("--plain", action="store_true", help="no instrumentation, for idle runs")
    args = parser.parse_args()
    build(args.output.resolve(), args.revision, args.probe, args.plain)

#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Linux daemon comparison. Keep raw samples and alternate the order of each pair."""

import argparse
import contextlib
import hashlib
import json
import math
import os
import platform
import select
import socket
import subprocess
import tempfile
import time
from pathlib import Path

clock = time.monotonic_ns
CALL = {"name": "get_config", "arguments": {}}


@contextlib.contextmanager
def start(*args, **kwargs):
    p = subprocess.Popen(args, **kwargs)
    try:
        yield p
    finally:
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=4)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()


def checked(reply):
    if "result" not in reply or reply["result"].get("isError"):
        raise RuntimeError(reply)
    return reply["result"]


def config(reply):
    value = checked(reply)
    if not isinstance(value.get("structuredContent"), dict):
        raise RuntimeError(f"unexpected get_config result: {value}")


def line(obj):
    return json.dumps(obj, separators=(",", ":")).encode() + b"\n"


def mcp(proxy, method="tools/call", params=CALL):
    command = line({"jsonrpc": "2.0", "method": method, "params": params, "id": 1})
    start_ns = clock()
    proxy.stdin.write(command)
    proxy.stdin.flush()
    if not select.select([proxy.stdout], [], [], 10)[0]:
        raise TimeoutError("MCP response")
    reply = json.loads(proxy.stdout.readline())
    elapsed = clock() - start_ns
    if reply.get("id") != 1:
        raise RuntimeError("mismatched MCP receipt")
    if method == "tools/call" and params == CALL:
        config(reply)
    else:
        checked(reply)
    return elapsed


def uds(path):
    stream = socket.socket(socket.AF_UNIX)
    stream.settimeout(10)
    stream.connect(path)
    return stream


def direct_mcp(driver, env):
    return start(
        driver,
        "mcp",
        "--direct",
        "--legacy-mcp",
        "--no-overlay",
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    )


def counters(file):
    samples = [[int(x) for x in row.split()] for row in file.read_text().splitlines()]
    return [sample for sample in samples if len(sample) == 6]


def metered_calls(proc, files, count):
    # Bracket the *entire* batch with samples taken while the process is
    # idle on each side. No estimates based on partial request counts.
    for _ in range(50):
        mcp(proc)
    ready = clock()
    time.sleep(0.25)
    begin = clock()
    timings = []
    for i in range(count):
        time.sleep(max(0, (begin + i * 5_000_000 - clock()) / 1e9))
        timings.append(mcp(proc))
    end = clock()
    time.sleep(0.25)
    stats = {}
    for file in files:
        samples = counters(file)
        first = max((row for row in samples if ready < row[0] < begin), default=None)
        last = min((row for row in samples if row[0] > end), default=None)
        if first is None or last is None:
            raise RuntimeError(f"no idle samples bracketing the {file.name} batch")
        stats[file.name] = [first, last]
    return timings, stats


def admission(proxy, driver, root, env, count):
    # Run each path alone. Count both processes for the socket-backed path.
    socket_calls, service = metered_calls(proxy, [root / "daemon", root / "proxy"], count)
    with direct_mcp(driver, dict(env, LANE_STATS=str(root / "direct"))) as direct:
        mcp(direct, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {}})
        calls, sdk = metered_calls(direct, [root / "direct"], count)
    return {"mcp": socket_calls, "direct": calls, "counters": {"mcp": service, "direct": sdk}}


def idle(path, proxy, native, driver, env, args):
    result = {"uds": [], "mcp": [], "ping": [], "direct": [], "cli": []}
    with contextlib.ExitStack() as stack:
        # Same SDK-owned stdio call, with neither socket nor packed tools.
        # This was the path that cloned the inventory twice on main.
        direct = stack.enter_context(direct_mcp(driver, env))
        mcp(direct, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {}})
        if native:
            stream = stack.enter_context(uds(path))
            reader = stack.enter_context(stream.makefile("rb"))
            stream.sendall(
                line(
                    {
                        "method": "session_begin",
                        "args": {"version": 1, "surface": {"kind": "tools", "text_only": False}},
                    }
                )
            )
            # Control-only consumer. recv() intentionally discards SCM_RIGHTS.
            if checked(json.loads(reader.readline()))["version"] != 1:
                raise ValueError("not a v1 session")
            stream.sendall(line({"jsonrpc": "2.0", "id": 0, "method": "initialize"}))
            checked(json.loads(reader.readline())["reply"])
            command = line({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": CALL})
        else:
            command = line(
                {
                    "method": "call",
                    "name": "get_config",
                    "args": {},
                    "observation_origin": "mcp_proxy",
                    "session_id": "bench",
                }
            )
        for i in range(args.samples + 50):
            t = clock()
            if native:
                stream.sendall(command)
                reply = json.loads(reader.readline())["reply"]
            else:
                with uds(path) as conn, conn.makefile("rb") as buf:
                    conn.sendall(command)
                    reply = json.loads(buf.readline())
            elapsed = clock() - t
            config(reply)
            tool = mcp(proxy)
            ping = mcp(proxy, "ping", {})
            local = mcp(direct)
            if i >= 50:
                result["uds"].append(elapsed)
                result["mcp"].append(tool)
                result["ping"].append(ping)
                result["direct"].append(local)
        # A separate cold process per call, including compatibility and
        # ownership setup, a real CLI tool invocation and process teardown.
        for i in range(args.cli_samples + 3):
            t = clock()
            proc = subprocess.run(
                [driver, "call", "get_config", "{}", "--socket", path],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                env=env,
                check=True,
                timeout=30,
            )
            elapsed = clock() - t
            if not proc.stdout.strip():
                raise RuntimeError("empty CLI answer")
            if i >= 3:
                result["cli"].append(elapsed)
    return result


def usage(file, begin, end):
    samples = [s for s in counters(file) if begin <= s[0] < end]
    first, last = samples[0], samples[-1]
    seconds = (last[0] - first[0]) / 1e9
    if seconds < (end - begin) / 1e9 - 0.5:
        raise RuntimeError(f"incomplete counter interval ({seconds}s)")
    return {
        "cpu_pct": (last[1] - first[1]) / 1e7 / seconds,
        "peak_rss_mib": max(s[2] for s in samples) / 1024,
        "alloc_s": (last[3] - first[3]) / seconds,
        "alloc_mib_s": (last[4] - first[4]) / 2**20 / seconds,
        "publish_fps": (last[5] - first[5]) / seconds,
    }


def loaded(probe, path, proxy, native, root, env, args):
    def failed_probe(stderr):
        # Preserve failed attempts without fabricating partial latency
        # samples. Finish the planned pairs, then fail the overall command.
        return {"failure": stderr.decode(errors="replace").strip() or "probe stopped early"}

    begin = clock() + 2_000_000_000
    end = begin + args.seconds * 1_000_000_000
    controls = []
    with start(
        probe,
        "native" if native else "legacy",
        path,
        str(begin),
        str(end),
        env["LANE_JPEG"],
        str(args.pause_ms),
        "continuous" if args.continuous else "interrupt",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=dict(env, LANE_STATS=str(root / "probe")),
    ) as client:
        deadline = begin
        while clock() < end:
            time.sleep(max(0, (deadline - clock()) / 1e9))
            if clock() >= end:
                break
            if client.poll() is not None:
                return failed_probe(client.communicate()[1])
            controls.append(mcp(proxy))
            deadline = max(deadline + 50_313_000, clock())
        output, errors = client.communicate(timeout=15)
        if client.returncode:
            return failed_probe(errors)
    result = json.loads(output)
    if bool(int(env["LANE_FPS"])) != bool(result["frame"]):
        raise RuntimeError("unexpected frame delivery")
    if bool(result["stop"]) == args.continuous or not controls or not result["ping"]:
        raise RuntimeError("no controls observed")
    result["mcp"] = controls
    result["usage"] = {
        role: usage(root / role, begin, end) for role in ("daemon", "proxy", "probe")
    }
    return result


@contextlib.contextmanager
def daemon_session(driver, fps=0, jpeg="", *, private_x11=False):
    with tempfile.TemporaryDirectory(prefix="lanes-") as d, contextlib.ExitStack() as stack:
        root = Path(d)
        path = str(root / "d.sock")
        env = dict(
            os.environ,
            HOME=d,
            XDG_STATE_HOME=d,
            XDG_CONFIG_HOME=d,
            XDG_CACHE_HOME=d,
            CUA_HOME=d,
            CUA_DRIVER_HOME=d,
            CUA_DRIVER_LOCAL_HOME=d,
            CUA_DRIVER_RS_HOME=d,
            DO_NOT_TRACK="1",
            RUST_LOG="error",
            CUA_DRIVER_RS_TELEMETRY_ENABLED="0",
            LANE_FPS=str(fps),
            LANE_JPEG=str(jpeg),
        )
        if not private_x11:
            for key in ("DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"):
                env.pop(key, None)
        daemon = stack.enter_context(
            start(
                driver,
                "serve",
                "--socket",
                path,
                "--no-permissions-gate",
                "--no-overlay",
                env=dict(env, LANE_STATS=str(root / "daemon")),
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
            )
        )
        for _ in range(1200):
            if daemon.poll() is not None:
                raise RuntimeError(f"daemon exited with {daemon.returncode}")
            if os.path.exists(path):
                break
            time.sleep(0.05)
        else:
            raise TimeoutError("daemon did not start")
        yield daemon, path, root, env


def measure(driver, native, fps, args, jpeg):
    with (
        daemon_session(driver, fps, jpeg) as (_, path, root, env),
        start(
            driver,
            "mcp",
            "--socket",
            path,
            env=dict(env, LANE_STATS=str(root / "proxy")),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        ) as proxy,
    ):
        mcp(proxy, "initialize", {"protocolVersion": "2024-11-05", "capabilities": {}})
        for _ in range(10):
            mcp(proxy)
        if args.idle:
            return idle(path, proxy, native, driver, env, args)
        if args.admission:
            return admission(proxy, driver, root, env, args.samples)
        return loaded(args.probe, path, proxy, native, root, env, args)


def percentiles(ns):
    ordered = sorted(ns)
    return [round(ordered[math.ceil(len(ns) * p / 100) - 1] / 1000, 1) for p in (50, 90, 99)]


def run(args):
    with tempfile.TemporaryDirectory(prefix="jpeg-") as d:
        jpeg = Path(d) / "source.jpg"
        if args.probe:
            subprocess.run([args.probe, "jpeg", jpeg, args.fixture], check=True)
        rates = args.rates if args.probe else [0]
        fixture = args.fixture if args.probe else ("idle" if args.idle else "admission")
        metadata = {
            "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "rates": rates,
            "continuous": args.continuous,
            "fixture": fixture,
            "rounds": args.rounds,
            "pause_ms": args.pause_ms,
            "host": platform.platform(),
            "duration": args.seconds if args.probe else 0,
            "idle": args.idle,
            "jpeg_bytes": jpeg.stat().st_size if jpeg.exists() else 0,
            "sha256": [
                hashlib.sha256(p.read_bytes()).hexdigest() for p in (args.main, args.candidate)
            ],
        }
        if args.probe:
            metadata["probe_sha256"] = hashlib.sha256(args.probe.read_bytes()).hexdigest()
            metadata["jpeg_sha256"] = hashlib.sha256(jpeg.read_bytes()).hexdigest()
        results = []
        for rnd in range(args.rounds):
            for fps in rates:
                for native in [False, True] if rnd % 2 == 0 else [True, False]:
                    label = "v1" if native else "main"
                    print(f"round {rnd + 1}, {label}, {fps} fps", flush=True)
                    result = measure(
                        args.candidate if native else args.main, native, fps, args, jpeg
                    )
                    results.append(dict(result, variant=label, fps=fps, round=rnd + 1))
                    args.output.write_text(json.dumps(dict(metadata, results=results)) + "\n")
                    if "failure" in result:
                        print(result, flush=True)
                        continue
                    print(
                        {
                            k: (len(v), percentiles(v))
                            for k, v in result.items()
                            if isinstance(v, list) and v
                        },
                        flush=True,
                    )
        if any("failure" in result for result in results):
            raise SystemExit("Probe failure recorded. Inspect the raw results before comparison.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("main", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("output", type=Path)
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--probe", type=Path)
    group.add_argument("--idle", action="store_true")
    group.add_argument("--admission", action="store_true", help="meter instrumented control calls")
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--samples", type=int, default=2000)
    parser.add_argument("--cli-samples", type=int, default=100)
    parser.add_argument(
        "--continuous",
        action="store_true",
        help="pings and get_config without invalidation by Stop",
    )
    parser.add_argument("--fixture", choices=["mixed", "noise"], default="mixed")
    parser.add_argument("--pause-ms", type=int, default=0)
    parser.add_argument("--seconds", type=int, default=30)
    parser.add_argument("--rates", type=int, nargs="+", default=[0, 30, 60])
    args = parser.parse_args()
    if args.rounds < 1 or args.seconds < 2 or args.samples < 1 or args.cli_samples < 0:
        parser.error("expected at least 1 round, 2 seconds and 1 sample")
    if not 0 <= args.pause_ms <= 400 or min(args.rates) < 0:
        parser.error("pause must be 0–400 ms and frame rates must be nonnegative")
    if not args.probe and (args.continuous or args.pause_ms):
        parser.error("continuous and pause require video replay")
    run(args)

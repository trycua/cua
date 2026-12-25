"""Run the selected EveryState checks and retain a separate log for each manifest row."""

import json
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

SKILL = Path(__file__).resolve().parents[1]
CRATES = SKILL.parents[2] / "libs/cua-driver/rust/crates"


def checker():
    override = os.environ.get("EVERYSTATE")
    path = shutil.which(override or "everystate")
    if path:
        return Path(path).absolute()
    if override:
        raise ValueError(f"EVERYSTATE is not executable: {override}")
    cache = Path.home() / ".cache/zstack"
    for path in sorted(cache.glob("everystate-*/bin/everystate"), reverse=True):
        if path.is_file() and os.access(path, os.X_OK):
            return path
    raise ValueError("EveryState is required. Set EVERYSTATE or put everystate on PATH.")


def rules(config, kind):
    # Include continuation lines and repeated declarations.
    fields = re.sub(r'\\\*[^\n]*|\(\*.*?\*\)|"(?:\\.|[^"\\])*"', " ", config, flags=re.S).split()
    collecting = False
    for field in fields:
        if field in kind:
            collecting = True
        elif field in {
            "SPECIFICATION",
            "INIT",
            "NEXT",
            "CONSTANT",
            "CONSTANTS",
            "INVARIANT",
            "INVARIANTS",
            "PROPERTY",
            "PROPERTIES",
            "CONSTRAINT",
            "CONSTRAINTS",
            "ACTION_CONSTRAINT",
            "ACTION_CONSTRAINTS",
            "SYMMETRY",
            "VIEW",
            "CHECK_DEADLOCK",
            "ALIAS",
        }:
            collecting = False
        elif collecting:
            yield field


def verdict(status, result, config):
    if (
        not isinstance(result, dict)
        or type(result.get("distinct")) is not int
        or result["distinct"] < 1
    ):
        return None
    outcome = (status, result.get("status"))
    name = result.get("name")
    trace = result.get("trace")
    if (
        outcome == (0, "ok")
        and type(result.get("queue")) is int
        and result["queue"] == 0
        and not name
        and not trace
    ):
        return "pass"
    if (
        not isinstance(trace, list)
        or not trace
        or name == "pass"
        or not all(isinstance(step, dict) and isinstance(step.get("state"), dict) for step in trace)
    ):
        return None
    if outcome == (12, "invariant") and name in rules(config, {"INVARIANT", "INVARIANTS"}):
        return name
    if outcome == (13, "liveness"):
        # Older EveryState versions omit the name. Only infer it when unambiguous.
        names = list(rules(config, {"PROPERTY", "PROPERTIES"}))
        if name in names:
            return name
        if name is None and len(names) == 1 and names[0] != "pass":
            return names[0]
    return None


def rows(selector):
    for number, row in enumerate((SKILL / "models.tsv").read_text().splitlines(), 1):
        if not row.strip() or row.startswith("#"):
            continue
        fields = row.split("\t")
        if (
            len(fields) != 3
            or not re.fullmatch(r"(?:[\w-]+/)?[\w-]+\.tla", fields[0])
            or not re.fullmatch(r"[\w-]+\.cfg", fields[1])
            or not fields[2].strip()
        ):
            raise ValueError(f"invalid models.tsv row {number}")
        spec, cfg, expected = fields
        if selector in cfg:
            crate, _, spec = spec.rpartition("/")
            directory = CRATES / crate / "models" if crate else SKILL / "models"
            yield number, directory / spec, directory / cfg, expected


def run(command, directory, stream, timeout):
    # EVERYSTATE can be a wrapper. Stop the whole process group on timeout.
    with subprocess.Popen(
        command, cwd=directory, stdout=stream, stderr=subprocess.STDOUT, start_new_session=True
    ) as process:
        try:
            return process.wait(timeout=timeout)
        finally:
            if process.returncode is None:
                os.killpg(process.pid, signal.SIGKILL)


def main(selector):
    try:
        binary = checker()
        timeout = float(os.environ.get("EVERYSTATE_SECONDS") or "300")
        if not math.isfinite(timeout) or timeout <= 0:
            raise ValueError("EVERYSTATE_SECONDS must be positive")
        selected = list(rows(selector))
    except ValueError as error:
        print(error, file=sys.stderr)
        return 2
    if not selected:
        print(f"no row in models.tsv matches '{selector}'", file=sys.stderr)
        return 2
    output = Path(tempfile.mkdtemp(prefix="cua-driver-models.")).resolve()
    failed = False
    for number, spec, cfg, expected in selected:
        log = output / f"{number}-{cfg.stem}.out"
        command = [binary, "-json", "-workers", "1", "-config", cfg.name, spec.name]
        try:
            with log.open("wb") as stream:
                config = cfg.read_text()
                if not spec.is_file():
                    raise FileNotFoundError(spec)
                status = run(command, spec.parent, stream, timeout)
            result = json.loads(log.read_bytes())
            actual = verdict(status, result, config)
            detail = actual or f"inconclusive (exit {status})"
        except (subprocess.TimeoutExpired, OSError, ValueError) as error:
            actual, detail = None, str(error)
            with log.open("a") as stream:
                print(detail, file=stream)
        if actual == expected:
            print(f"ok    {cfg.name:36} {actual:16} {result['distinct']} states ({log.name})")
        else:
            print(f"FAIL  {cfg.name} expected {expected} got {detail} ({log})")
            failed = True
    print(f"EveryState output: {output}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))

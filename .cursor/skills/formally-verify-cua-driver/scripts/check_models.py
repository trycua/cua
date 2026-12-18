"""Run the selected TLC checks and retain a separate log for each manifest row."""

import math
import os
import re
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

SKILL = Path(__file__).resolve().parents[1]
CRATES = SKILL.parents[2] / "libs/cua-driver/rust/crates"
# TLC 1.7.4 exits with 12 for a safety violation and 13 for liveness.
INVARIANT = re.compile(r"Error: Invariant (\w+) is violated(?:\.| by the initial state:)")
SUMMARY = "Model checking completed. No error has been found."
TEMPORAL = "Error: Temporal properties were violated."


def rules(config, kind):
    # TLC doesn't identify a violated temporal property. Require exactly one
    # in the config, including continuation lines and repeated declarations.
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


def verdict(status, log, config):
    if not re.search(r"^Finished in .+ at \([^)]+\)\s*\Z", log, re.M):
        return None
    outcomes = []
    for line in log.splitlines():
        if line == SUMMARY:
            outcomes.append((0, "pass"))
        elif match := INVARIANT.fullmatch(line):
            if match[1] == "pass" or match[1] not in rules(config, {"INVARIANT", "INVARIANTS"}):
                return None
            outcomes.append((12, match[1]))
        elif line == TEMPORAL:
            names = list(rules(config, {"PROPERTY", "PROPERTIES"}))
            if len(names) != 1 or names[0] == "pass":
                return None
            outcomes.append((13, names[0]))
        elif line.startswith("Error:") and line not in {
            "Error: The behavior up to this point is:",
            "Error: The following behavior constitutes a counter-example:",
        }:
            return None
    if len(outcomes) == 1 and outcomes[0][0] == status:
        return outcomes[0][1]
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
    # JAVA can be a wrapper. Stop the whole process group on timeout.
    with subprocess.Popen(
        command, cwd=directory, stdout=stream, stderr=subprocess.STDOUT, start_new_session=True
    ) as process:
        try:
            return process.wait(timeout=timeout)
        finally:
            if process.returncode is None:
                os.killpg(process.pid, signal.SIGKILL)


def main(java, jar, selector):
    if "/" in java:
        java = os.path.abspath(java)
    try:
        timeout = float(os.environ.get("TLC_SECONDS") or "300")
        if not math.isfinite(timeout) or timeout <= 0:
            raise ValueError("TLC_SECONDS must be positive")
        selected = list(rows(selector))
    except ValueError as error:
        print(error, file=sys.stderr)
        return 2
    if not selected:
        print(f"no row in models.tsv matches '{selector}'", file=sys.stderr)
        return 2
    try:
        if run([java, "-version"], None, subprocess.DEVNULL, 15):
            print("Java 11+ is required (set JAVA=...)", file=sys.stderr)
            return 2
    except (subprocess.TimeoutExpired, OSError) as error:
        print(f"Java startup failed: {error}", file=sys.stderr)
        return 2
    output = Path(tempfile.mkdtemp(prefix="cua-driver-tla.")).resolve()
    failed = False
    for number, spec, cfg, expected in selected:
        key = f"{number}-{cfg.stem}"
        log = output / f"{key}.out"
        command = [
            java,
            "-XX:+UseParallelGC",
            "-cp",
            str(Path(jar).resolve()),
            "tlc2.TLC",
            "-workers",
            "1",
            "-metadir",
            str(output / f"{key}.states"),
            "-config",
            cfg.name,
            spec.name,
        ]
        try:
            with log.open("wb") as stream:
                config = cfg.read_text()
                if not spec.is_file():
                    raise FileNotFoundError(spec)
                status = run(command, spec.parent, stream, timeout)
            text = log.read_text(errors="replace")
            actual = verdict(status, text, config)
            detail = actual or f"inconclusive (exit {status})"
        except (subprocess.TimeoutExpired, OSError) as error:
            actual, detail = None, str(error)
            with log.open("a") as stream:
                print(detail, file=stream)
        if actual == expected:
            states = re.findall(r"(\d+) distinct states found", text)
            print(f"ok    {cfg.name:36} {actual:16} {states[-1] if states else '?'} states ({log.name})")
        else:
            print(f"FAIL  {cfg.name} expected {expected} got {detail} ({log})")
            failed = True
    print(f"TLC output: {output}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))

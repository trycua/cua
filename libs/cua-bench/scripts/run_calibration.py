#!/usr/bin/env python3
"""Run N simultaneous cb runs per task and report pass rates.

Usage:
    python scripts/run_calibration.py --tasks "154d0750,1625e97a" [--attempts 5] [--max-steps 1000]

Output:
    scripts/tasks/calibration_results.json
"""

import argparse
import json
import os
import re
import subprocess
import time
import uuid
from pathlib import Path

SCRIPT_DIR = Path(__file__).parent
TASKS_DIR = SCRIPT_DIR / "tasks"
CB = str(SCRIPT_DIR.parent / ".venv" / "bin" / "cb")
#: Where cb keeps its runs (cua_bench.cli.commands.run).
RUNS_DIR = (
    Path(os.environ.get("XDG_DATA_HOME", os.path.expanduser("~/.local/share")))
    / "cua-bench"
    / "runs"
)
OUTPUT_FILE = TASKS_DIR / "calibration_results.json"

#: Unique to this process. cb names every sandbox of the runs started here
#: "<CALIBRATION_ID>-<8 hex digits>" (cua_bench.sandboxes.NAME_PREFIX_ENV).
CALIBRATION_ID = f"cua-calibration-{uuid.uuid4().hex[:16]}"

#: The states of ``cb run list`` in which a run is not over.
ACTIVE = ("queued", "starting", "running")

MODELS = [
    ("claude", "anthropic/claude-opus-4-6"),
]


def load_env() -> None:
    env_file = SCRIPT_DIR.parent / ".env"
    if env_file.exists():
        for line in env_file.read_text().splitlines():
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, _, v = line.partition("=")
                os.environ[k.strip()] = v.strip()


def start_run(task_path: Path, model_id: str, max_steps: int) -> str:
    """Start one cb run dataset for a single task, return its run ID."""
    result = subprocess.run(
        [
            CB,
            "run",
            "dataset",
            str(task_path.parent),
            "--agent",
            "cua-agent",
            "--model",
            model_id,
            "--max-steps",
            str(max_steps),
            "--max-parallel",
            "5",
            "--task-filter",
            task_path.name,
        ],
        capture_output=True,
        text=True,
        env={**os.environ, "CUA_BENCH_SANDBOX_NAME_PREFIX": CALIBRATION_ID},
        cwd=str(SCRIPT_DIR.parent),
    )
    clean = re.sub(r"\x1b\[[0-9;]*m", "", result.stdout)
    for line in clean.splitlines():
        if "Run ID:" in line:
            return line.split("Run ID:")[-1].strip().split()[0]
    raise RuntimeError(f"No run ID in output:\n{result.stdout}\n{result.stderr}")


def calibration_container_ids() -> list[str]:
    """Full IDs of the containers of the sandboxes this calibration started.

    ``docker ps`` filters match substrings, so the name and the SDK's ownership
    label are compared here. Anything else, cua-* or not, is someone else's.
    """
    try:
        result = subprocess.run(
            [
                "docker",
                "ps",
                "-a",
                "--no-trunc",
                "--filter",
                "label=cua.sandbox=true",
                "--format",
                '{{.ID}}\t{{.Names}}\t{{.Label "cua.sandbox"}}',
            ],
            capture_output=True,
            text=True,
        )
    except OSError:  # no docker: nothing it could have left behind
        return []
    if result.returncode != 0:
        return []
    ours = re.compile(re.escape(CALIBRATION_ID) + r"-[0-9a-f]{8}")
    ids = []
    for line in result.stdout.splitlines():
        container_id, _, rest = line.partition("\t")
        name, _, label = rest.partition("\t")
        if (
            re.fullmatch(r"[0-9a-f]{64}", container_id)
            and ours.fullmatch(name)
            and label == "true"
        ):
            ids.append(container_id)
    return sorted(ids)


def remove_lingering_containers() -> None:
    """Remove the containers that this calibration's ended runs left behind."""
    ids = calibration_container_ids()
    if ids:
        subprocess.run(["docker", "stop", "--time", "10", *ids], capture_output=True)
        subprocess.run(["docker", "rm", "-f", *ids], capture_output=True)


def wait_for_runs(run_ids: list[str]) -> None:
    """Block until all run IDs reach a terminal state, then remove any containers they left."""
    pending = set(run_ids)
    print(f"    Waiting for {len(pending)} runs...", end="", flush=True)
    while pending:
        result = subprocess.run(
            [CB, "run", "list"],
            capture_output=True,
            text=True,
            cwd=str(SCRIPT_DIR.parent),
        )
        for run_id in list(pending):
            for line in result.stdout.splitlines():
                if run_id[:8] in line and not any(s in line for s in ACTIVE):
                    pending.discard(run_id)
        if pending:
            print(".", end="", flush=True)
            time.sleep(20)
    print(" done.")
    remove_lingering_containers()


def extract_score(run_id: str, task_id: str) -> float | None:
    """The reward cb recorded for a run, or None when it was never graded."""
    try:
        result = json.loads((RUNS_DIR / run_id / f"{task_id}_v0" / "result.json").read_text())
    except (OSError, ValueError):
        return None
    reward = result.get("reward") if isinstance(result, dict) else None
    return None if reward is None else float(reward)


def is_server_error(run_id: str, task_id: str) -> bool:
    """Return True if the run failed due to a remote 500/server error."""
    log = RUNS_DIR / run_id / f"{task_id}_v0" / "run.log"
    if not log.exists():
        return False
    text = log.read_text(errors="replace")
    return "500 Internal Server Error" in text or "InternalServerError" in text


def pass_rate(scores: list[float | None]) -> float | None:
    """The share of graded runs that solved the task; partial credit is not a pass.

    A run without a grade (None: its sandbox or grader broke) says nothing about
    the task, so it does not count as a failed attempt.
    """
    graded = [s for s in scores if s is not None]
    return sum(s >= 1.0 for s in graded) / len(graded) if graded else None


def print_summary(results: dict, task_ids: list[str], output: Path) -> None:
    """Print running summary table and flush results to disk."""
    print("\n=== Summary so far ===")
    print(f"{'Task':<12}" + "".join(f" {name:>10}" for name, _ in MODELS))
    print("-" * (12 + 11 * len(MODELS)))
    for task_id in task_ids:
        row = results[task_id]
        cells = []
        for model_name, _ in MODELS:
            rate = pass_rate(row.get(model_name, []))
            cells.append("pending" if rate is None else f"{rate:.0%}")
        print(f"{task_id:<12}" + "".join(f" {cell:>10}" for cell in cells))
    output.write_text(json.dumps(results, indent=2))
    print(f"(results written to {output})\n")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tasks", required=True, help="Comma-separated task IDs")
    parser.add_argument("--attempts", type=int, default=5, help="Simultaneous runs per model")
    parser.add_argument("--max-steps", type=int, default=1000)
    parser.add_argument("--output", type=Path, default=OUTPUT_FILE)
    args = parser.parse_args()

    load_env()
    try:
        calibrate(args)
    finally:
        remove_lingering_containers()


def calibrate(args: argparse.Namespace) -> None:
    task_ids = [t.strip() for t in args.tasks.split(",")]
    print(f"Tasks: {task_ids}")

    # results[task_id][model_name] = [score, ...]; None is a run without a grade
    results: dict[str, dict[str, list[float | None]]] = {
        tid: {m: [] for m, _ in MODELS} for tid in task_ids
    }

    for task_id in task_ids:
        task_path = TASKS_DIR / task_id
        if not task_path.exists():
            print(f"WARNING: {task_path} not found, skipping")
            continue

        print(f"\n=== Task: {task_id} ===")

        # Launch all models simultaneously
        model_run_ids: dict[str, list[str]] = {model_name: [] for model_name, _ in MODELS}
        for model_name, model_id in MODELS:
            print(f"  [{model_name}] Launching {args.attempts} simultaneous runs...")
            for i in range(args.attempts):
                try:
                    run_id = start_run(task_path, model_id, args.max_steps)
                    print(f"    [{model_name}] run {i+1}: {run_id}")
                    model_run_ids[model_name].append(run_id)
                except Exception as e:
                    print(f"    [{model_name}] run {i+1}: FAILED to start — {e}")

        # Wait for all runs across all models
        all_run_ids = [rid for rids in model_run_ids.values() for rid in rids]
        wait_for_runs(all_run_ids)

        # Retry any OpenAI runs that failed with a server 500 error
        retry_ids = []
        for model_name, model_id in MODELS:
            if model_name != "openai":
                continue
            for i, run_id in enumerate(model_run_ids[model_name]):
                if is_server_error(run_id, task_id):
                    print(f"    [openai] {run_id}: 500 server error — retrying...")
                    try:
                        new_id = start_run(task_path, model_id, args.max_steps)
                        print(f"    [openai] retry run: {new_id}")
                        model_run_ids[model_name][i] = new_id
                        retry_ids.append(new_id)
                    except Exception as e:
                        print(f"    [openai] retry FAILED to start — {e}")
        if retry_ids:
            wait_for_runs(retry_ids)

        # Extract scores per model
        for model_name, _ in MODELS:
            scores = []
            for run_id in model_run_ids[model_name]:
                score = extract_score(run_id, task_id)
                scores.append(score)
                print(f"    [{model_name}] {run_id}: {score}")
            results[task_id][model_name] = scores
            rate = pass_rate(scores)
            graded = sum(score is not None for score in scores)
            print(
                f"  [{model_name}] pass rate: {'unknown' if rate is None else f'{rate:.0%}'} "
                f"({graded} of {args.attempts} attempts graded)"
            )

        print_summary(results, task_ids, args.output)


if __name__ == "__main__":
    main()

"""Benchmark runner functions for cua-bench.

This module provides programmatic interfaces for running benchmarks and
interactive environments, using the core gym interface (make, reset, step, evaluate).
"""

import asyncio
import fnmatch
import json
import math
import time
import uuid
from dataclasses import asdict, dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

from .core import Task, make
from .environment import Environment
from .types import Action, DoneAction


@dataclass
class BenchmarkResult:
    """Result of a benchmark run.

    Attributes:
        run_id: Unique identifier for this run
        task_results: List of individual task results
        total_tasks: Total number of tasks in the benchmark
        success_count: Number of successful tasks
        failed_count: Number of failed tasks
        avg_reward: Average reward across all tasks
        duration_seconds: Total duration of the benchmark
        output_dir: Output directory for results (if any)
    """

    run_id: str
    task_results: List[Dict[str, Any]]
    total_tasks: int
    success_count: int
    failed_count: int
    avg_reward: float
    duration_seconds: float
    output_dir: Optional[str] = None


@dataclass
class BenchmarkRunConfig:
    """Configuration captured with benchmark artifacts for replay/debugging."""

    dataset_path: str
    split: str = "train"
    max_steps: int = 100
    max_parallel: int = 4
    oracle: bool = False
    max_variants: Optional[int] = None
    task_filter: Optional[str] = None


@dataclass
class TaskResult:
    """Result of a single task execution.

    Attributes:
        task_path: Path to the task
        variant_id: Task variant index
        success: Whether the task succeeded
        reward: Reward from evaluation
        steps: Number of steps taken
        error: Error message if failed
    """

    task_path: str
    variant_id: int
    success: bool
    reward: float
    steps: int
    error: Optional[str] = None


def build_benchmark_manifest(
    result: BenchmarkResult,
    config: BenchmarkRunConfig,
    *,
    started_at: Optional[str] = None,
    completed_at: Optional[str] = None,
) -> Dict[str, Any]:
    """Build a replay-friendly manifest for a benchmark result."""
    failed_tasks = [task for task in result.task_results if not task.get("success", False)]
    manifest = {
        "schema_version": 1,
        "run_id": result.run_id,
        "manifest_created_at": _utc_now(),
        "started_at": started_at,
        "completed_at": completed_at,
        "config": asdict(config),
        "summary": {
            "total_tasks": result.total_tasks,
            "success_count": result.success_count,
            "failed_count": result.failed_count,
            "avg_reward": result.avg_reward,
            "duration_seconds": result.duration_seconds,
        },
        "tasks": result.task_results,
        "failed_tasks": failed_tasks,
        "replay": {
            "python_entrypoint": "cua_bench.run_benchmark",
            "requires_agent_fn": not config.oracle,
            "command": _build_replay_command(config),
        },
    }
    return manifest


def write_benchmark_artifacts(
    result: BenchmarkResult,
    output_dir: Path | str,
    config: BenchmarkRunConfig,
    *,
    started_at: Optional[str] = None,
    completed_at: Optional[str] = None,
) -> Tuple[Path, Path]:
    """Write manifest and failure index artifacts for a benchmark run.

    The files are intentionally plain JSON so failed computer-use runs can be
    shared, diffed, and replayed without parsing terminal logs.
    """
    output_path = Path(output_dir)
    output_path.mkdir(parents=True, exist_ok=True)
    manifest = build_benchmark_manifest(
        result,
        config,
        started_at=started_at,
        completed_at=completed_at,
    )
    manifest_path = output_path / "manifest.json"
    manifest_path.write_text(
        json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )

    failures_path = output_path / "failures.jsonl"
    with failures_path.open("w", encoding="utf-8") as f:
        for task in manifest["failed_tasks"]:
            f.write(json.dumps(task, sort_keys=True) + "\n")

    return manifest_path, failures_path


async def run_single_task(
    env_path: Path,
    task_index: int = 0,
    *,
    split: str = "train",
    agent_fn: Optional[Callable[[bytes, Task], Action]] = None,
    max_steps: int = 100,
    oracle: bool = False,
) -> TaskResult:
    """Run a single task using the gym interface.

    This function uses the core gym interface (make, reset, step, evaluate)
    to run a task with either an agent function or the oracle solver.

    Args:
        env_path: Path to the task environment directory
        task_index: Task variant index (default: 0)
        split: Dataset split (default: "train")
        agent_fn: Optional agent function that takes (screenshot, task_config)
                  and returns an Action. Required when oracle=False; otherwise the run fails closed after setup.
        max_steps: Maximum steps per task (default: 100)
        oracle: Run oracle/solver mode (default: False)

    Returns:
        TaskResult with execution results

    Example:
        # Run with oracle
        result = await run_single_task(Path("./task"), oracle=True)

        # Run with custom agent
        def my_agent(screenshot: bytes, task: Task) -> Action:
            return DoneAction()  # Simple agent that immediately finishes

        result = await run_single_task(Path("./task"), agent_fn=my_agent)
    """
    if type(max_steps) is not int or max_steps < 1:
        raise ValueError("max_steps must be a positive integer")

    env = None
    step_count = 0
    outcome = None

    try:
        # Create environment using gym interface
        env = make(str(env_path), split=split)
        env.max_steps = max_steps

        # Reset environment
        screenshot, task_cfg = await env.reset(task_id=task_index)

        if oracle:
            # Run oracle solver
            if env.solve_task_fn is not None:
                await env.solve()
                step_count = env.step_count
            else:
                outcome = TaskResult(
                    task_path=str(env_path),
                    variant_id=task_index,
                    success=False,
                    reward=0.0,
                    steps=0,
                    error="No solve_task_fn defined for oracle mode",
                )
                return outcome
        elif agent_fn is not None:
            # Run agent
            done = False
            while not done and step_count < max_steps:
                action = agent_fn(screenshot, task_cfg)
                screenshot = await env.step(action)
                step_count += 1
                done = isinstance(action, DoneAction)

        if not oracle and agent_fn is None:
            raise ValueError("No agent_fn supplied; task was not executed")

        # Evaluate
        if env.evaluate_task_fn is None:
            raise ValueError("Task has no evaluator")
        result = await env.evaluate()
        if isinstance(result, dict) and "reward" in result:
            values = [result["reward"]]
        elif isinstance(result, list) and result:
            values = result
        else:
            values = [result]
        for value in values:
            if not isinstance(value, (int, float)):
                raise ValueError("Evaluator reward must be numeric")
            if not math.isfinite(value) or not 0.0 <= value <= 1.0:
                raise ValueError("Evaluator reward must be finite and within [0, 1]")
        reward = float(values[0])

        outcome = TaskResult(
            task_path=str(env_path),
            variant_id=task_index,
            success=reward >= 0.5,  # Common threshold
            reward=reward,
            steps=step_count,
        )
        return outcome

    except Exception as e:
        outcome = TaskResult(
            task_path=str(env_path),
            variant_id=task_index,
            success=False,
            reward=0.0,
            steps=step_count,
            error=str(e),
        )
        return outcome
    finally:
        if env is not None:
            try:
                await env.close()
            except Exception as close_error:
                if outcome is not None:
                    outcome.success = False
                    outcome.reward = 0.0
                    detail = f"Environment cleanup failed: {close_error}"
                    outcome.error = f"{outcome.error}; {detail}" if outcome.error else detail


async def run_benchmark(
    dataset_path: Path,
    *,
    agent_fn: Optional[Callable[[bytes, Task], Action]] = None,
    max_steps: int = 100,
    max_parallel: int = 4,
    oracle: bool = False,
    max_variants: Optional[int] = None,
    task_filter: Optional[str] = None,
    split: str = "train",
    output_dir: Optional[Path | str] = None,
) -> BenchmarkResult:
    """Run a benchmark on a dataset using the gym interface.

    This function runs multiple tasks in parallel using the core gym interface
    (make, reset, step, evaluate).

    Args:
        dataset_path: Path to the dataset directory
        agent_fn: Optional agent function that takes (screenshot, task_config)
                  and returns an Action. Required if oracle=False.
        max_steps: Maximum steps per task (default: 100)
        max_parallel: Maximum parallel workers (default: 4)
        oracle: Run oracle/solver mode (default: False)
        max_variants: Maximum variants per task (optional)
        task_filter: Glob pattern to filter tasks (optional)
        split: Dataset split (default: "train")
        output_dir: Optional directory to write manifest.json and failures.jsonl

    Returns:
        BenchmarkResult with run statistics and task results

    Example:
        # Run oracle benchmark
        result = await run_benchmark(
            Path("./datasets/cua-bench-basic"),
            oracle=True,
            max_parallel=8,
        )
        print(f"Success rate: {result.success_count / result.total_tasks:.2%}")

        # Run with custom agent
        def random_agent(screenshot: bytes, task: Task) -> Action:
            import random
            return random.choice([
                ClickAction(x=random.randint(0, 1920), y=random.randint(0, 1080)),
                DoneAction(),
            ])

        result = await run_benchmark(
            Path("./datasets/my-dataset"),
            agent_fn=random_agent,
            max_parallel=4,
        )
    """
    if type(max_parallel) is not int or max_parallel < 1:
        raise ValueError("max_parallel must be a positive integer")
    if max_variants is not None and (type(max_variants) is not int or max_variants < 1):
        raise ValueError("max_variants must be a positive integer or None")
    if type(max_steps) is not int or max_steps < 1:
        raise ValueError("max_steps must be a positive integer")

    start_time = time.time()
    started_at = _utc_now()

    # Validate dataset path
    if not dataset_path.exists():
        raise FileNotFoundError(f"Dataset not found: {dataset_path}")

    # Discover tasks in dataset
    tasks: List[Path] = []
    if (dataset_path / "main.py").exists():
        tasks.append(dataset_path)
    else:
        for task_dir in sorted(dataset_path.iterdir()):
            if task_dir.is_dir() and (task_dir / "main.py").exists():
                tasks.append(task_dir)

    if not tasks:
        raise ValueError(f"No tasks found in dataset: {dataset_path}")

    # Apply task filter if specified
    if task_filter:
        tasks = [t for t in tasks if fnmatch.fnmatch(t.name, task_filter)]
        if not tasks:
            raise ValueError(f"No tasks match filter: {task_filter}")

    # Expand tasks to (task_path, variant_id) tuples
    task_variants: List[Tuple[Path, int]] = []
    for task_path in tasks:
        env = None
        try:
            env = make(str(task_path), split=split)
            if env.tasks_config_fn:
                variant_count = len(env.tasks_config_fn())
            else:
                variant_count = 1
        except Exception as exc:
            raise RuntimeError(f"Unable to discover variants for {task_path}") from exc
        finally:
            if env is not None:
                try:
                    await env.close()
                except Exception as exc:
                    raise RuntimeError(
                        f"Unable to close discovery environment for {task_path}"
                    ) from exc
        if variant_count < 1:
            raise ValueError(f"Invalid variant count for {task_path}: {variant_count!r}")
        if max_variants is not None:
            variant_count = min(variant_count, max_variants)

        for variant_id in range(variant_count):
            task_variants.append((task_path, variant_id))

    # Generate run ID
    run_id = f"run-{uuid.uuid4().hex[:8]}"

    # Run tasks with parallelism control
    semaphore = asyncio.Semaphore(max_parallel)

    async def run_with_semaphore(task_path: Path, variant_id: int) -> TaskResult:
        async with semaphore:
            return await run_single_task(
                task_path,
                task_index=variant_id,
                split=split,
                agent_fn=agent_fn,
                max_steps=max_steps,
                oracle=oracle,
            )

    # Create and run all tasks
    coroutines = [
        run_with_semaphore(task_path, variant_id) for task_path, variant_id in task_variants
    ]
    results = await asyncio.gather(*coroutines, return_exceptions=True)

    # Process results
    task_results: List[Dict[str, Any]] = []
    rewards: List[float] = []

    for result in results:
        if isinstance(result, Exception):
            task_results.append(
                {
                    "task_path": "unknown",
                    "variant_id": -1,
                    "success": False,
                    "reward": 0.0,
                    "steps": 0,
                    "error": str(result),
                }
            )
            rewards.append(0.0)
        else:
            task_results.append(
                {
                    "task_path": result.task_path,
                    "variant_id": result.variant_id,
                    "success": result.success,
                    "reward": result.reward,
                    "steps": result.steps,
                    "error": result.error,
                }
            )
            rewards.append(result.reward)

    # Calculate statistics
    success_count = sum(1 for r in task_results if r.get("success", False))
    failed_count = len(task_results) - success_count
    avg_reward = sum(rewards) / len(rewards) if rewards else 0.0
    duration_seconds = time.time() - start_time

    benchmark_result = BenchmarkResult(
        run_id=run_id,
        task_results=task_results,
        total_tasks=len(task_results),
        success_count=success_count,
        failed_count=failed_count,
        avg_reward=avg_reward,
        duration_seconds=duration_seconds,
        output_dir=str(output_dir) if output_dir else None,
    )
    if output_dir:
        write_benchmark_artifacts(
            benchmark_result,
            output_dir,
            BenchmarkRunConfig(
                dataset_path=str(dataset_path),
                split=split,
                max_steps=max_steps,
                max_parallel=max_parallel,
                oracle=oracle,
                max_variants=max_variants,
                task_filter=task_filter,
            ),
            started_at=started_at,
            completed_at=_utc_now(),
        )

    return benchmark_result


def _utc_now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def _build_replay_command(config: BenchmarkRunConfig) -> Optional[List[str]]:
    # The CLI cannot select a split or recover a Python callback. It also
    # treats commas in task filters as separators, unlike the SDK runner.
    if not config.oracle or config.split != "train" or "," in (config.task_filter or ""):
        return None
    command = ["cb", "run", "dataset", config.dataset_path, "--oracle"]
    if config.task_filter:
        command.extend(["--task-filter", config.task_filter])
    if config.max_variants is not None:
        command.extend(["--max-variants", str(config.max_variants)])
    command.extend(["--max-steps", str(config.max_steps)])
    command.extend(["--max-parallel", str(config.max_parallel)])
    return command


async def run_interactive(
    env_path: Path,
    task_index: int = 0,
    *,
    split: str = "train",
    headless: bool = False,
) -> Tuple[Environment, bytes, Task]:
    """Run an environment interactively using the gym interface.

    This function sets up an environment for interactive use, returning
    the environment instance, initial screenshot, and task configuration.

    Args:
        env_path: Path to the environment directory
        task_index: Task variant index (default: 0)
        split: Dataset split (default: "train")
        headless: Run in headless mode (default: False)

    Returns:
        Tuple of (env, screenshot, task_config)
        - env: Environment instance (caller should call env.close() when done)
        - screenshot: Initial screenshot bytes
        - task_config: Task configuration

    Example:
        env, screenshot, task_cfg = await run_interactive(Path("./task"))
        print(f"Task: {task_cfg.description}")

        # Execute actions...
        screenshot = await env.step(ClickAction(x=100, y=200))

        # Evaluate
        reward = await env.evaluate()
        print(f"Reward: {reward}")

        # Cleanup
        await env.close()
    """
    # Create environment
    env = make(str(env_path), split=split)
    env.headless = headless

    # Reset and get initial state
    screenshot, task_cfg = await env.reset(task_id=task_index)

    return env, screenshot, task_cfg

"""Evaluator dispatcher for WAA tasks.

Ties together getters (result/expected extraction) and metrics (comparison functions)
to produce evaluation scores.

This evaluator uses async getters that communicate with the VM via session.* methods
(HTTP calls to cua-computer-server), allowing evaluation to run in worker containers
rather than inside the VM.
"""

import logging
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional

from cua_bench.adapters.infeasible import has_agent_answer, reported_infeasible

# Import evaluator modules - async getters and metrics
from . import run_files
from .evaluators import metrics
from .evaluators.getters_async import get_async_getter
from .setup_controller import WAASetupController

logger = logging.getLogger("winarena.evaluator")


class SessionInterfaceWrapper:
    """Wrapper that provides a clean interface for async getters.

    Async getters expect methods like session.run_command(), session.read_bytes(), etc.
    This wrapper directly uses the session's methods (which call cua-computer-server via HTTP).
    """

    def __init__(self, session):
        """Initialize wrapper with cua-bench session.

        Args:
            session: cua-bench DesktopSession (e.g., RemoteDesktopSession)
        """
        self._session = session

    @property
    def run_dir(self) -> Path:
        """This run's private local directory."""
        return run_files.run_dir(self._session)

    def new_file(self, name: str) -> Path:
        """A new private local path called ``name``."""
        return run_files.new_file(self._session, name)

    async def run_command(self, command: str):
        """Execute a shell command on the VM; the getter judges its exit code."""
        return await self._session.run_command(command, check=False)

    async def read_bytes(self, path: str) -> Optional[bytes]:
        """A file of the VM as bytes; None if it does not exist."""
        return await self._if_present(self._session.read_bytes, path, self.file_exists)

    async def read_text(self, path: str) -> Optional[str]:
        """A file of the VM as text; None if it does not exist."""
        return await self._if_present(self._session.read_file, path, self.file_exists)

    async def file_exists(self, path: str) -> bool:
        """Check if a file exists on the VM."""
        return await self._session.file_exists(path)

    async def directory_exists(self, path: str) -> bool:
        """Check if a directory exists on the VM."""
        return await self._session.directory_exists(path)

    async def list_dir(self, path: str) -> Optional[List[str]]:
        """The contents of a directory of the VM; None if it does not exist."""
        return await self._if_present(self._session.list_dir, path, self.directory_exists)

    async def _if_present(self, read: Callable, path: str, exists: Callable) -> Any:
        """``read(path)``, or None if there is no ``path`` on a VM that answers."""
        try:
            return await read(path)
        except Exception:
            if await exists(path):
                raise
            # Some sessions also answer "does not exist" when the VM is gone.
            check_status = getattr(self._session, "check_status", None)
            if check_status is not None and not await check_status():
                raise
            return None

    async def get_accessibility_tree(self) -> Optional[Dict[str, Any]]:
        """Get the accessibility tree from the VM."""
        result = await self._session.get_accessibility_tree()
        if isinstance(result, dict) and "tree" in result:
            return result.get("tree")
        return result

    async def get_screen_size(self) -> Optional[Dict[str, int]]:
        """Get the VM screen size."""
        # Return session's configured dimensions
        return {
            "width": getattr(self._session, "_width", 1920),
            "height": getattr(self._session, "_height", 1080),
        }


class WAAEvaluationError(RuntimeError):
    """The task could not be graded. This is not a score of 0."""


class WAAEvaluator:
    """Dispatch WAA evaluation using async getters and metrics.

    This evaluator runs in the worker container and communicates with the VM
    via session.* methods (HTTP calls to cua-computer-server).

    Follows the WAA evaluation pattern:
    1. Run postconfig (setup operations before evaluation)
    2. Get result using async getter function
    3. Get expected using async getter function
    4. Call metric function with result and expected
    5. Return score

    A score only ever comes from a metric (or from output the agent did not
    produce, which is 0). Whatever keeps a metric from running raises
    ``WAAEvaluationError``.
    """

    def __init__(self, session):
        """Initialize evaluator.

        Args:
            session: cua-bench DesktopSession with VM communication methods
        """
        self._raw_session = session
        self.session = SessionInterfaceWrapper(session)

    async def evaluate(self, evaluator_config: Dict[str, Any]) -> float:
        """Execute evaluation and return score.

        Args:
            evaluator_config: Evaluator configuration from task JSON:
                - func: Metric function name(s)
                - result: Result getter config(s)
                - expected: Expected getter config(s)
                - options: Metric options
                - postconfig: Setup operations before evaluation
                - conj: Conjunction for multiple metrics ("and"/"or")

        Returns:
            Score between 0.0 and 1.0

        Raises:
            WAAEvaluationError: the task could not be graded
        """
        try:
            return await self._evaluate(evaluator_config)
        except WAAEvaluationError:
            raise
        except Exception as error:
            raise WAAEvaluationError(f"{type(error).__name__}: {error}") from error
        finally:
            run_files.release(self._raw_session)

    async def _evaluate(self, evaluator_config: Dict[str, Any]) -> float:
        func = evaluator_config.get("func")
        if not func:
            raise WAAEvaluationError("the task names no metric")

        # As in WAA, giving up is right for infeasible tasks and wrong for all others.
        gave_up = reported_infeasible(self._raw_session)
        if func == "infeasible":
            if not has_agent_answer(self._raw_session):
                raise WAAEvaluationError(
                    "the task is infeasible and the session has no agent answer to grade: "
                    "set session.final_answer, session.action_history or session.infeasible"
                )
            return float(gave_up)
        if gave_up:
            return 0.0

        postconfig = evaluator_config.get("postconfig", [])
        if postconfig:
            await WAASetupController(self._raw_session).setup(postconfig)

        funcs = func if isinstance(func, list) else [func]
        metric_funcs = [self._get_metric(name) for name in funcs]
        count = len(metric_funcs)
        results = self._per_metric(evaluator_config, "result", count)
        expecteds = self._per_metric(evaluator_config, "expected", count)
        options = self._per_metric(evaluator_config, "options", count)
        conj = evaluator_config.get("conj", "and")

        scores = []
        for metric, result, expected, option in zip(metric_funcs, results, expecteds, options):
            score = await self._score(metric, result, expected, option)
            # Early termination for conjunctions
            if conj == "and" and score == 0.0:
                return 0.0
            if conj == "or" and score == 1.0:
                return 1.0
            scores.append(score)
        return sum(scores) / len(scores) if conj == "and" else max(scores)

    @staticmethod
    def _per_metric(evaluator_config: Dict[str, Any], key: str, count: int) -> List[Dict[str, Any]]:
        """The ``key`` configuration of each metric; one that is not a list serves all."""
        value = evaluator_config.get(key) or {}
        if not isinstance(value, list):
            return [value] * count
        if len(value) != count:
            raise WAAEvaluationError(f"{count} metrics but {len(value)} {key!r} entries")
        return [entry or {} for entry in value]

    def _get_metric(self, func_name: str) -> Callable:
        """Get metric function by name."""
        metric = getattr(metrics, func_name, None)
        if metric is None:
            raise WAAEvaluationError(f"unknown metric {func_name!r}")
        return metric

    async def _get(self, config: Dict[str, Any]) -> Any:
        """The state a getter configuration describes (inline for type "rule")."""
        getter_type = config.get("type")
        if getter_type == "rule":
            return config.get("rules", {})
        getter = get_async_getter(getter_type)
        if getter is None:
            raise WAAEvaluationError(f"unknown getter {getter_type!r}")
        return await getter(self.session, config)

    async def _score(
        self,
        metric: Callable,
        result_config: Dict[str, Any],
        expected_config: Dict[str, Any],
        options: Dict[str, Any],
    ) -> float:
        """Evaluate a single metric."""
        states = []
        if result_config:
            result = await self._get(result_config)
            if result is None:
                logger.info("The state to grade does not exist: %s", result_config)
                return 0.0
            states.append(result)
        else:
            states.append(None)
        if expected_config:
            states.append(await self._get(expected_config))

        score = metric(*states, **options)
        if score is None:
            raise WAAEvaluationError(f"metric {metric.__name__} returned no score")
        return float(score)

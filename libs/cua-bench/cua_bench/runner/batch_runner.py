"""Run task variants on a Target, in parallel, in this process.

Every variant gets its own sandbox, its own log file and its own
``result.json``; ``Target.concurrency`` bounds how many run
at once.

Cancellation (Ctrl-C, ``cb run stop``) cancels the running variants; each
one's ``async with`` releases its sandbox on the way out.
"""

from __future__ import annotations

import asyncio
import json
import time
import traceback
from contextlib import asynccontextmanager, suppress
from dataclasses import dataclass, field, fields
from pathlib import Path
from typing import Any, Callable, Optional, Protocol

from ..sandboxes import Progress, explain_error, image_facts, open_sandbox
from ..targets import EnvSpec, Target, TargetError
from .episode import AgentOptions, discard_evidence, run_episode
from .output import routed_stdio, task_log


@dataclass
class Job:
    task_path: Path
    variant: int
    spec: EnvSpec
    session_id: str
    output_dir: Path
    #: Repeat index for --attempts (0 = the first; pass@k uses all of them).
    attempt: int = 0

    @property
    def name(self) -> str:
        suffix = f" a{self.attempt}" if self.attempt else ""
        return f"{self.task_path.name} v{self.variant}{suffix}"


#: Version of the ``result.json`` / ``summary.json`` layout. New keys are
#: additive only; a rename or removal bumps it.
RESULT_SCHEMA_VERSION = 2


@dataclass
class JobResult:
    """One variant's outcome: the cua-bench fields of its ``result.json``."""

    #: The session id (also the variant's log and trace key).
    session_id: str
    #: Task directory name.
    task: str
    #: Variant index (``--variant-id``).
    variant: int
    #: ``completed``, ``failed`` or ``cancelled``.
    status: str  # completed | failed | cancelled
    #: The mean of the evaluation's numbers (``true`` counts as 1), or ``null``
    #: when evaluation did not run.
    reward: Optional[float] = None
    #: What ``@cb.evaluate_task`` returned (commonly a list of floats).
    evaluation: Any = None
    #: The error message when the variant failed.
    error: Optional[str] = None
    #: Wall time of the variant in seconds.
    duration_s: float = 0.0
    #: Where it ran: ``local``, or the provider of ``--on``.
    on: str = "local"
    #: What ran it, ``<location>-<engine>`` (``local-gvisor``, ``local-qemu``,
    #: ``e2b-auto``).
    backend: str = ""
    #: The image as the task or ``--image`` named it.
    image: Optional[str] = None
    #: The variant's output directory.
    output_dir: str = ""
    #: Extra values the task or agent reported.
    extra: dict = field(default_factory=dict)
    # What ran (additive, schema_version 1): container|vm, the engine, the
    # image as requested/resolved, its variant (rootfs|containerdisk|lume),
    # the pinned repo@sha256 when the SDK reports it, and the architecture.
    #: ``container`` or ``vm``.
    kind: Optional[str] = None
    #: The engine (``gvisor``, ``runc``, ``qemu``, ``lume``) when one was
    #: chosen; ``None``: the SDK picked.
    runtime: Optional[str] = None
    #: The resolved image reference.
    image_ref: Optional[str] = None
    #: The image variant that ran: ``rootfs``, ``containerdisk`` or ``lume``.
    image_variant: Optional[str] = None
    #: The pinned ``repo@sha256:...`` when the SDK reports it.
    image_digest: Optional[str] = None
    #: Guest architecture, when known.
    arch: Optional[str] = None
    #: The ``--attempts`` repeat index (0 for the first).
    attempt: int = 0
    #: How many infrastructure retries (``--retries``) the variant took.
    retries: int = 0
    #: The sandbox's qualified ref (``local:<name>``), when known.
    sandbox: Optional[str] = None

    @property
    def ok(self) -> bool:
        return self.status == "completed"


class Reporter(Protocol):
    def plan(self, target: Target, jobs: list[Job]) -> None: ...
    def started(self, job: Job, index: int, total: int) -> None: ...
    def progress(self, job: Job, event: Progress) -> None: ...
    def finished(self, result: JobResult, index: int, total: int) -> None: ...


class NullReporter:
    def plan(self, target, jobs) -> None:  # noqa: D401
        pass

    def started(self, job, index, total) -> None:
        pass

    def progress(self, job, event) -> None:
        pass

    def finished(self, result, index, total) -> None:
        pass


StatusFn = Callable[[Job, str, dict], None]
EnvFactory = Callable[[str], Any]
Opener = Callable[..., Any]


def _default_env_factory(path: str) -> Any:
    from cua_bench import make

    return make(path)


def _sandbox_ref(sandbox: Any) -> Optional[str]:
    """``sb.id`` (the qualified ref every cua surface prints), else its name."""
    try:
        ref = getattr(sandbox, "id", None)
    except Exception:  # noqa: BLE001 - informational only
        ref = None
    ref = ref if isinstance(ref, str) and ref else None
    name = getattr(sandbox, "name", None)
    return ref or (name if isinstance(name, str) else None)


def _attach_session(sandbox: Any, spec: EnvSpec) -> Any:
    from cua_bench.computers.remote import RemoteDesktopSession

    return RemoteDesktopSession.attach(
        sandbox, os_type=spec.os_type, width=spec.width, height=spec.height
    )


@asynccontextmanager
async def _no_sandbox(spec: EnvSpec, target: Target, **_: Any):
    """Dataset tasks: nothing to start or release."""
    yield None


def _dataset_session(sandbox: Any, spec: EnvSpec) -> Any:
    from cua_bench.computers.dataset import DatasetSession

    return DatasetSession(width=spec.width, height=spec.height)


def environment_for(
    spec: EnvSpec,
    opener: Opener = open_sandbox,
    attach: Callable[[Any, EnvSpec], Any] = _attach_session,
) -> tuple[Opener, Callable[[Any, EnvSpec], Any]]:
    """How to open ``spec``'s environment and attach a session to it.

    ``opener`` and ``attach`` for a task with a sandbox. A dataset task opens
    nothing (its opener yields ``None``) and gets a ``DatasetSession``.
    """
    if spec.needs_sandbox:
        return opener, attach
    return _no_sandbox, _dataset_session


class BatchRunner:
    def __init__(
        self,
        target: Target,
        opts: AgentOptions,
        *,
        reporter: Optional[Reporter] = None,
        on_status: Optional[StatusFn] = None,
        opener: Opener = open_sandbox,
        env_factory: EnvFactory = _default_env_factory,
        attach: Callable[[Any, EnvSpec], Any] = _attach_session,
        retries: int = 0,
        retry_backoff_s: float = 2.0,
    ) -> None:
        self.target = target
        self.retries = max(0, int(retries))
        self.retry_backoff_s = retry_backoff_s
        self.opts = opts
        self.reporter = reporter or NullReporter()
        self.on_status = on_status
        self._opener = opener
        self._env_factory = env_factory
        self._attach = attach

    async def run(self, jobs: list[Job]) -> list[JobResult]:
        self.reporter.plan(self.target, jobs)
        semaphore = asyncio.Semaphore(self.target.concurrency)
        total = len(jobs)
        finished = 0

        async def one(index: int, job: Job) -> JobResult:
            nonlocal finished
            async with semaphore:
                self.reporter.started(job, index, total)
                result = await self.run_job(job)
            finished += 1
            self.reporter.finished(result, finished, total)
            return result

        with routed_stdio():
            tasks = [asyncio.create_task(one(i + 1, job)) for i, job in enumerate(jobs)]
            try:
                return list(await asyncio.gather(*tasks))
            except asyncio.CancelledError:
                for task in tasks:
                    task.cancel()
                # Let every variant run its cleanup (sandbox release) before leaving.
                await asyncio.gather(*tasks, return_exceptions=True)
                raise

    def _status(self, job: Job, status: str, **fields: Any) -> None:
        if self.on_status is not None:
            try:
                self.on_status(job, status, fields)
            except Exception:  # noqa: BLE001 - bookkeeping never fails a task
                pass

    async def run_job(self, job: Job) -> JobResult:
        """Run one variant; retry infrastructure failures up to ``retries`` times.

        A retry starts over in a fresh sandbox. Only failures before the agent
        started retry (sandbox start, connection, setup errors): once it has,
        another run would be a second attempt at the task. An agent failure, a
        grader error or a cancellation never retries.
        """
        retries = 0
        while True:
            result = await self._run_once(job, retries=retries)
            if not (getattr(result, "_retryable", False) and retries < self.retries):
                return result
            retries += 1
            delay = min(60.0, self.retry_backoff_s * 2 ** (retries - 1))
            with suppress(OSError), task_log(job.output_dir / "run.log"):
                print(f"\n↻ Retrying {job.name} ({retries}/{self.retries}) in {delay:.0f}s")
            await asyncio.sleep(delay)

    async def _run_once(self, job: Job, *, retries: int) -> JobResult:
        target, spec = self.target, job.spec
        result = JobResult(
            session_id=job.session_id,
            task=job.task_path.name,
            variant=job.variant,
            status="failed",
            on=target.on,
            backend=spec.backend(target.on),
            image=spec.image,
            output_dir=str(job.output_dir),
            kind=spec.kind,
            runtime=spec.runtime,
            image_ref=spec.image,
            image_variant=spec.image_variant,
            attempt=job.attempt,
            retries=retries,
        )
        from ..results import _now_utc

        result._started_at = _now_utc()  # type: ignore[attr-defined]
        result._setup_started = None  # type: ignore[attr-defined]
        result._timing = {}  # type: ignore[attr-defined]
        result._error_obj = None  # type: ignore[attr-defined]
        started = time.monotonic()
        try:
            await self._run_logged(job, result, started)
        except OSError as error:
            # Its directory or log cannot be written (a full disk, a file in the
            # way): this variant has failed, the others go on.
            result.status = "failed"
            result.error = explain_error(error, spec, target)
            result._error_obj = error  # type: ignore[attr-defined]
        self._finish(job, result, started)
        return result

    async def _run_logged(self, job: Job, result: JobResult, started: float) -> None:
        """Run the variant with its output in ``run.log`` and record the outcome."""
        from ..results import _now_utc

        target, spec = self.target, job.spec
        agent_started = False
        job.output_dir.mkdir(parents=True, exist_ok=True)
        # An earlier run in the same --output-dir (or the attempt being retried)
        # left its result here. If this one is killed, that must not pass for its own,
        # nor may the earlier trajectory, trace or agent logs if it fails before it
        # writes any.
        (job.output_dir / "result.json").unlink(missing_ok=True)
        discard_evidence(job.output_dir, job.variant)
        self._status(job, "starting")

        opener, attach = environment_for(spec, self._opener, self._attach)

        def on_progress(event: Progress) -> None:
            print(f"[sandbox] {event.stage}: {event.message}")
            self.reporter.progress(job, event)

        def on_agent_start() -> None:
            nonlocal agent_started
            agent_started = True

        with task_log(job.output_dir / "run.log"):
            print(f"== {job.name} on {target.on} ({result.backend}) ==")
            print(f"Image: {spec.image_label}")
            try:
                env = self._env_factory(str(job.task_path))
                result._setup_started = _now_utc()  # type: ignore[attr-defined]
                async with opener(spec, target, on_progress=on_progress) as sandbox:
                    result.sandbox = _sandbox_ref(sandbox)
                    facts = image_facts(sandbox, spec)
                    for key, value in facts.items():
                        setattr(result, key, value)
                    if facts["image_digest"]:
                        print(f"Image digest: {facts['image_digest']} ({facts['image_variant']})")
                    self._status(
                        job,
                        "running",
                        sandbox=result.sandbox,
                        **{k: v for k, v in facts.items() if v is not None},
                    )
                    session = attach(sandbox, spec)
                    try:
                        episode = await run_episode(
                            env,
                            job.variant,
                            self.opts,
                            job.output_dir,
                            session=session,
                            on_agent_start=on_agent_start,
                        )
                    finally:
                        await session.close()
                result.reward = episode.reward
                result.evaluation = episode.evaluation
                result._timing = episode.timing  # type: ignore[attr-defined]
                if episode.success:
                    result.status = "completed"
                    print(f"\n✓ Task {job.variant} completed successfully!")
                else:
                    result.error = f"agent failure: {episode.failure_mode}"
                    print(f"\n✗ Task failed: {result.error}")
            # One variant never stops the batch. Task code runs in this process,
            # so its sys.exit() arrives here too.
            except (Exception, SystemExit, asyncio.CancelledError) as error:  # noqa: BLE001
                # Task code may also raise CancelledError itself (it awaited
                # something it had cancelled); nobody cancelled the variant then.
                if (
                    isinstance(error, asyncio.CancelledError)
                    and asyncio.current_task().cancelling()
                ):
                    result.status = "cancelled"
                    result.error = "cancelled"
                    print("\n✗ Task cancelled (sandbox released)")
                    self._finish(job, result, started)
                    raise
                result.error = explain_error(error, spec, target)
                result._error_obj = error  # type: ignore[attr-defined]
                result._retryable = not (  # type: ignore[attr-defined]
                    agent_started or isinstance(error, TargetError)
                )
                traceback.print_exc()
                print(f"\n✗ Task failed: {result.error}")

    def _finish(self, job: Job, result: JobResult, started: float) -> None:
        from ..results import _now_utc, harbor_trial_fields

        result.duration_s = round(time.monotonic() - started, 2)
        # Not asdict(): it deep-copies the evaluation, which may hold anything.
        payload = {
            "schema_version": RESULT_SCHEMA_VERSION,
            **{f.name: getattr(result, f.name) for f in fields(result)},
        }
        # Harbor TrialResult fields, additive (harbor tooling reads them).
        payload.update(
            harbor_trial_fields(
                task=result.task,
                variant=result.variant,
                attempt=result.attempt,
                output_dir=result.output_dir,
                reward=result.reward,
                evaluation=result.evaluation,
                error=getattr(result, "_error_obj", None),
                started_at=getattr(result, "_started_at", None) or _now_utc(),
                finished_at=_now_utc(),
                setup_started=getattr(result, "_setup_started", None),
                timing=getattr(result, "_timing", {}) or {},
                agent_label=self.opts.label,
                model=self.opts.model,
            )
        )
        try:
            json.dumps(payload["evaluation"])
        except (TypeError, ValueError):
            payload["evaluation"] = repr(result.evaluation)
        try:
            (job.output_dir / "result.json").write_text(json.dumps(payload, indent=2))
        except OSError:
            pass
        update = {"reward": result.reward, "error": result.error}
        self._status(job, result.status, **{k: v for k, v in update.items() if v is not None})

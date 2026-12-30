"""One variant's trouble stays its own: the rest of the batch runs to the end."""

import asyncio
import json
from contextlib import asynccontextmanager
from types import SimpleNamespace

from cua_bench.runner import AgentOptions, BatchRunner, Job
from cua_bench.runner.output import routed_stdio, task_log
from cua_bench.targets import EnvSpec, Target


@asynccontextmanager
async def _opener(spec, target, on_progress=None):
    yield SimpleNamespace(name="sandbox")


class _Session:
    async def screenshot(self):
        raise NotImplementedError

    async def close(self):
        pass


def _runner(setups) -> BatchRunner:
    """Each task's ``@cb.setup_task`` is ``setups[<task directory name>]``."""

    def env(path):
        async def evaluate(task_cfg, session):
            return 1.0

        return SimpleNamespace(
            tasks_config_fn=lambda: [SimpleNamespace(description="d")],
            setup_task_fn=setups[path.rsplit("/", 1)[-1]],
            solve_task_fn=None,
            evaluate_task_fn=evaluate,
            tracing=SimpleNamespace(start=lambda: "id", record=lambda *a: None, _rows=[]),
        )

    return BatchRunner(
        Target(on="local", concurrency=2),
        AgentOptions(oracle=True),
        opener=_opener,
        env_factory=env,
        attach=lambda sandbox, spec: _Session(),
    )


def _jobs(tmp_path, *names):
    spec = EnvSpec(
        provider="native", image="registry.example/desktop:1", os_type="linux", kind="container"
    )
    return [
        Job(tmp_path / "tasks" / name, 0, spec, f"s-{name}", tmp_path / "out" / name)
        for name in names
    ]


async def _slow(task_cfg, session):
    await asyncio.sleep(0.05)


async def test_task_that_raises_cancelled_error_does_not_cancel_the_others(tmp_path):
    async def cancels_itself(task_cfg, session):
        helper = asyncio.create_task(asyncio.sleep(60))
        helper.cancel()
        await helper

    runner = _runner({"bad": cancels_itself, "good": _slow})
    bad, good = await runner.run(_jobs(tmp_path, "bad", "good"))
    assert (good.status, good.reward) == ("completed", 1.0)
    assert bad.status == "failed"
    assert "CancelledError" in bad.error
    assert json.loads((tmp_path / "out" / "bad" / "result.json").read_text())["status"] == "failed"


async def test_cancelling_the_batch_still_cancels_every_variant(tmp_path):
    started = asyncio.Event()

    async def hangs(task_cfg, session):
        started.set()
        await asyncio.sleep(60)

    batch = asyncio.create_task(_runner({"one": hangs}).run(_jobs(tmp_path, "one")))
    await started.wait()
    batch.cancel()
    results = await asyncio.gather(batch, return_exceptions=True)
    assert isinstance(results[0], asyncio.CancelledError)
    saved = json.loads((tmp_path / "out" / "one" / "result.json").read_text())
    assert saved["status"] == "cancelled"


async def test_unwritable_output_directory_fails_only_its_variant(tmp_path):
    (tmp_path / "out").mkdir()
    (tmp_path / "out" / "bad").write_text("a file where the variant's directory goes")
    runner = _runner({"bad": _slow, "good": _slow})
    bad, good = await runner.run(_jobs(tmp_path, "bad", "good"))
    assert (good.status, good.reward) == ("completed", 1.0)
    assert bad.status == "failed"
    assert "FileExistsError" in bad.error


async def test_log_that_cannot_be_reopened_does_not_stop_a_retry(tmp_path):
    log = tmp_path / "out" / "flaky" / "run.log"
    attempts = []

    async def loses_its_log(task_cfg, session):
        attempts.append(1)
        log.unlink()
        log.mkdir()
        raise ConnectionError("sandbox went away")

    runner = _runner({"flaky": loses_its_log, "good": _slow})
    runner.retries, runner.retry_backoff_s = 1, 0
    flaky, good = await runner.run(_jobs(tmp_path, "flaky", "good"))
    assert (good.status, good.reward) == ("completed", 1.0)
    assert (flaky.status, flaky.retries, len(attempts)) == ("failed", 1, 1)
    assert "IsADirectoryError" in flaky.error


async def test_background_task_may_print_after_its_variant_ended(tmp_path, capsys):
    release = asyncio.Event()

    async def background():
        await release.wait()
        print("late line", flush=True)

    with routed_stdio():
        with task_log(tmp_path / "run.log"):
            print("in time")
            late = asyncio.create_task(background())
            await asyncio.sleep(0)
        release.set()
        await late
    assert (tmp_path / "run.log").read_text() == "in time\n"
    assert "late line" in capsys.readouterr().out

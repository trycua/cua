"""Grader errors, lost requests and history bounds, on the server and the client."""

import asyncio
import subprocess
import sys
from unittest.mock import MagicMock

import numpy as np
import pytest
import requests
from cua_bench_rl.workers import worker_client, worker_server
from cua_bench_rl.workers.worker_client import CBEnvWorkerClient, WorkerRequestError
from urllib3.exceptions import MaxRetryError, NewConnectionError, ProtocolError
from worker_helpers import TOKEN, make_client, screenshot_b64

CLICK = "<|action_start|>click(500,500)<|action_end|>"
DONE = "<|action_start|>done()<|action_end|>"


class FakeEnv:
    def __init__(self, result):
        self.result = result
        self.closed = False

    async def reset(self, task_id=0):
        if self.result == "reset fails":
            raise RuntimeError("setup failed")
        return b"png", {"description": "task"}

    async def step(self, action):
        return b"png"

    async def evaluate(self):
        if isinstance(self.result, Exception):
            raise self.result
        return self.result

    async def close(self):
        self.closed = True


class TestServerGrader:
    @pytest.fixture
    def grade(self, monkeypatch, tmp_path, server_token):
        (tmp_path / "main.py").touch()
        monkeypatch.setenv("OSGYM_TASK_ROOTS", str(tmp_path))

        def run(result):
            monkeypatch.setattr(worker_server, "make", lambda path, split: FakeEnv(result))
            with make_client() as client:
                env_id = client.post("/reset", json={"env_path": str(tmp_path)}).json()["env_id"]
                body = {"env_id": env_id, "action": {"type": "DoneAction"}}
                response = client.post("/step", json=body)
                assert client.get("/health").json()["active_envs"] == 0
            assert response.status_code == 200
            return response.json()

        return run

    @pytest.mark.parametrize(
        "result,reward",
        [
            (0.0, 0.0),
            (1, 1.0),
            (True, 1.0),
            # The same rule as `cb run`, so training and benchmark scores agree.
            ([0.5, 1], 0.75),
            ([1.0, 0.0], 0.5),
            ({"reward": 0}, 0.0),
            ({"reward": 0, "score": 1}, 0.0),
            ({"score": 1}, 1.0),
            (np.float32(0.5), 0.5),
        ],
    )
    def test_reward(self, grade, result, reward):
        answer = grade(result)
        assert answer["reward"] == reward
        assert answer["done"] is True
        assert answer["grader_error"] is None

    @pytest.mark.parametrize(
        "result",
        [
            RuntimeError("boom"),
            None,
            [],
            {},
            {"score": "1"},
            "1.0",
            [None],
            float("nan"),
            [1.0, float("nan")],
            10**400,
        ],
    )
    def test_grader_error_is_not_a_zero_reward(self, grade, result):
        answer = grade(result)
        assert answer["reward"] is None
        assert answer["done"] is True
        assert answer["grader_error"]

    def test_failed_reset_closes_the_env(self, monkeypatch, tmp_path, server_token):
        (tmp_path / "main.py").touch()
        monkeypatch.setenv("OSGYM_TASK_ROOTS", str(tmp_path))
        env = FakeEnv("reset fails")
        monkeypatch.setattr(worker_server, "make", lambda path, split: env)
        with make_client() as client:
            assert client.post("/reset", json={"env_path": str(tmp_path)}).status_code == 500
            assert client.get("/health").json()["active_envs"] == 0
        assert env.closed

    async def test_overlapping_resets_leave_one_env(self, monkeypatch, tmp_path):
        """A client that retries a slow reset must not leak the first env."""
        monkeypatch.setenv("OSGYM_TASK_ROOTS", str(tmp_path))
        (tmp_path / "main.py").touch()
        monkeypatch.setattr(worker_server, "_reset_lock", asyncio.Lock())
        envs = []

        class SlowEnv(FakeEnv):
            async def reset(self, task_id=0):
                await asyncio.sleep(0.05)
                return b"png", {}

        def make(path, split):
            envs.append(SlowEnv(1.0))
            return envs[-1]

        monkeypatch.setattr(worker_server, "make", make)
        request = worker_server.ResetRequest(env_path=str(tmp_path))
        answers = await asyncio.gather(worker_server.reset(request), worker_server.reset(request))
        await asyncio.sleep(0)
        assert [env.closed for env in envs] == [True, False]
        assert worker_server.env_map[answers[1].env_id].env is envs[1]
        worker_server._release_env("all")
        await asyncio.sleep(0)

    @pytest.mark.parametrize("everything", [True, False])
    async def test_an_env_shut_down_during_its_reset_is_closed(
        self, monkeypatch, tmp_path, everything
    ):
        """A shutdown that lands before the env is stored must not leak its sandbox."""
        monkeypatch.setenv("OSGYM_TASK_ROOTS", str(tmp_path))
        (tmp_path / "main.py").touch()
        monkeypatch.setattr(worker_server, "_reset_lock", asyncio.Lock())
        started, resume = asyncio.Event(), asyncio.Event()

        class SlowEnv(FakeEnv):
            async def reset(self, task_id=0):
                started.set()
                await resume.wait()
                return b"png", {}

        env = SlowEnv(1.0)
        monkeypatch.setattr(worker_server, "make", lambda path, split: env)
        reset = asyncio.create_task(
            worker_server.reset(worker_server.ResetRequest(env_path=str(tmp_path)))
        )
        await started.wait()
        (env_id,) = worker_server.active_envs
        await worker_server.shutdown(
            worker_server.ShutdownRequest(env_id=None if everything else env_id)
        )
        resume.set()
        (answer,) = await asyncio.gather(reset, return_exceptions=True)
        await asyncio.sleep(0)
        kept = worker_server.env_map.pop(env_id, None)
        assert kept is None
        assert env.closed
        assert isinstance(answer, worker_server.HTTPException)
        assert answer.status_code == 503  # the client retries it, unlike a 4xx

    def test_a_released_env_id_never_reaches_a_later_env(self, monkeypatch, tmp_path, server_token):
        """A client that lost its env must not act on, grade or close another one."""
        monkeypatch.setenv("OSGYM_TASK_ROOTS", str(tmp_path))
        (tmp_path / "main.py").touch()
        envs = [FakeEnv(1.0), FakeEnv(1.0)]
        made = iter(envs)
        monkeypatch.setattr(worker_server, "make", lambda path, split: next(made))
        with make_client() as client:
            stale, current = (
                client.post("/reset", json={"env_path": str(tmp_path)}).json()["env_id"]
                for _ in range(2)
            )
            body = {"env_id": stale, "action": {"type": "DoneAction"}}
            assert client.post("/step", json=body).status_code == 404
            assert client.get("/screenshot", params={"env_id": stale}).status_code == 404
            client.post("/shutdown", json={"env_id": stale})
            assert client.get("/health").json()["active_envs"] == 1
            assert not envs[1].closed
            answer = client.post("/step", json={**body, "env_id": current}).json()
            assert answer["reward"] == 1.0


def answer(status=200, **body):
    response = requests.Response()
    response.status_code = status
    response.json = lambda: body
    return response


def reset_answer(**body):
    fields = {"screenshot": screenshot_b64(), "instruction": "Do it", "env_id": 0}
    return answer(**{**fields, **body})


def step_answer(status=200, color=(0, 0, 255), **body):
    fields = {"screenshot": screenshot_b64(color), "reward": 0.0, "done": False}
    return answer(status, **{**fields, **body})


def not_connected():
    reason = NewConnectionError(MagicMock(), "connection refused")
    return requests.ConnectionError(MaxRetryError(MagicMock(), "/step", reason))


@pytest.fixture
def worker(monkeypatch):
    """A client of a scripted worker: ``worker(*answers)`` answers in this order."""
    post = MagicMock()
    sleep = MagicMock()
    monkeypatch.setattr(worker_client.requests, "post", post)
    monkeypatch.setattr(worker_client.time, "sleep", sleep)

    def build(*answers, **config):
        post.side_effect = list(answers)
        client = CBEnvWorkerClient(
            {
                "server_url": "http://localhost:8001",
                "task_configs": [{"env_path": "./task"}],
                "max_step": 50,
                "max_hist": 10,
                "timeout": 300,
                "max_retries": 3,
                **config,
            }
        )
        client.post = post
        client.sleep = sleep
        return client

    return build


def paths(client):
    return [call.args[0].rsplit("/", 1)[1] for call in client.post.call_args_list]


class TestClientRequests:
    def test_every_request_has_timeouts_and_no_redirects(self, worker):
        client = worker(reset_answer(), step_answer(), connect_timeout=3, request_timeout=40)
        client.reset()
        client.step(CLICK)
        for call in client.post.call_args_list:
            assert call.kwargs["timeout"] == (3, 40)
            assert call.kwargs["allow_redirects"] is False

    def test_token_is_sent(self, worker, monkeypatch):
        def sent(client):
            client.reset()
            auth = client.post.call_args.kwargs["auth"]
            return auth(requests.Request("POST", "http://x").prepare()).headers["Authorization"]

        assert sent(worker(reset_answer(), token="explicit")) == "Bearer explicit"
        monkeypatch.setenv("OSGYM_WORKER_TOKEN", TOKEN)
        assert sent(worker(reset_answer())) == f"Bearer {TOKEN}"

    def test_reset_retries_with_backoff_then_gives_up(self, worker):
        client = worker(*[requests.ReadTimeout("slow")] * 10, retry_delay=1.0)
        with pytest.raises(WorkerRequestError, match="4 times"):
            client.reset()
        assert client.post.call_count == 4
        delays = [call.args[0] for call in client.sleep.call_args_list]
        assert len(delays) == 3
        assert all(2**i / 2 <= delay <= 2**i for i, delay in enumerate(delays))

    def test_backoff_is_capped(self, worker):
        client = worker(*[not_connected()] * 10, retry_delay=1.0, max_retries=9)
        with pytest.raises(WorkerRequestError):
            client.reset()
        assert max(call.args[0] for call in client.sleep.call_args_list) <= 30

    def test_reset_recovers(self, worker):
        client = worker(answer(503), not_connected(), reset_answer())
        assert client.reset()[0]["is_init"] is True

    @pytest.mark.parametrize("status", [400, 401, 403, 422])
    def test_refused_requests_are_not_retried(self, worker, status):
        client = worker(answer(status))
        with pytest.raises(WorkerRequestError, match="refused"):
            client.reset()
        client = worker(reset_answer(), answer(status))
        client.reset()
        with pytest.raises(WorkerRequestError, match="refused"):
            client.step(CLICK)

    def test_no_task_configs(self, worker):
        with pytest.raises(ValueError):
            worker(task_configs=[]).reset()

    @pytest.mark.parametrize(
        "failure",
        [
            requests.ReadTimeout("slow"),
            requests.ConnectionError(ProtocolError("Connection aborted.", ConnectionResetError())),
            answer(500),
            answer(502),
        ],
    )
    def test_step_that_may_have_run_is_not_repeated(self, worker, failure):
        client = worker(reset_answer(), failure, reset_answer())
        client.reset()
        ret, meta_info = client.step(CLICK)
        assert paths(client) == ["reset", "step"]
        assert ret["done"] is True
        assert ret["reward"] is None
        assert ret["error"].startswith("step failed")
        assert meta_info["uid"] == client.uid
        assert client.reset()[0]["is_init"] is True

    @pytest.mark.parametrize("failure", [not_connected(), requests.ConnectTimeout("no answer")])
    def test_step_that_was_never_sent_is_repeated(self, worker, failure):
        client = worker(reset_answer(), failure, failure, step_answer())
        client.reset()
        ret, _ = client.step(CLICK)
        assert paths(client) == ["reset", "step", "step", "step"]
        assert ret["error"] is None

    def test_step_connection_retries_are_bounded(self, worker):
        client = worker(reset_answer(), *[not_connected()] * 10)
        client.reset()
        assert client.step(CLICK)[0]["error"]
        assert paths(client) == ["reset"] + ["step"] * 4

    @pytest.mark.parametrize(
        "body",
        [{"done": None}, {"done": False}, {"reward": None}, {"screenshot": "bm90IGFuIGltYWdl"}],
    )
    def test_invalid_step_answer_ends_the_episode(self, worker, body):
        client = worker(reset_answer(), step_answer(**{"done": True, **body}))
        client.reset()
        ret, _ = client.step(DONE)
        assert ret["reward"] is None
        assert ret["error"].startswith("invalid step answer")

    def test_grader_error_has_no_reward(self, worker):
        client = worker(
            reset_answer(), step_answer(done=True, reward=None, grader_error="KeyError: x")
        )
        client.reset()
        ret, _ = client.step(DONE)
        assert (ret["reward"], ret["done"]) == (None, True)
        assert ret["error"] == "grader failed: KeyError: x"

    def test_hotkey_with_a_digit(self, worker):
        text, action = worker().check_and_fix_action("hotkey(ctrl,1)")
        assert text == "hotkey(ctrl,1)"
        assert action.keys == ["ctrl", "1"]


class TestModelOutput:
    """The action that reaches the env is the one the model wrote."""

    @pytest.mark.parametrize(
        "output,sent",
        [
            ("type(hello (world))", {"text": "hello (world)"}),
            ("type(a, b)", {"text": "a, b"}),
            ("type(123)", {"text": "123"}),
            ("type(line 1\nline 2)", {"text": "line 1\nline 2"}),
            ("key(1)", {"key": "1"}),
            ("click(500,500) (the button)", {"x": 50, "y": 50}),
            ("click(0,1000)", {"x": 0, "y": 100}),
            ("hotkey()", {"seconds": 1.0}),
            ("type()", {"seconds": 1.0}),
        ],
    )
    def test_action(self, worker, output, sent):
        client = worker(reset_answer(), step_answer())
        client.reset()
        client.img_w = client.img_h = 100
        client.step(f"<|action_start|>{output}<|action_end|>")
        action = client.post.call_args.kwargs["json"]["action"]
        assert {key: action.get(key) for key in sent} == sent

    @pytest.mark.parametrize(
        "call",
        [
            "click({},5)",
            "left_double(5,{})",
            "right_single({},5)",
            "drag(1,2,3,{})",
            "scroll({},5,up)",
        ],
    )
    def test_a_point_off_the_screen_waits(self, worker, call):
        """400 digits do not fit a float: scaling them must not end the env process."""
        for coordinate in ("9" * 400, "1001", "-1"):
            text, action = worker().check_and_fix_action(call.format(coordinate))
            assert (text, type(action).__name__) == ("wait()", "WaitAction")

    def test_multi_line_thought_is_kept(self, worker):
        client = worker()
        response = f"{client.think_start_token}one\ntwo{client.think_end_token}{CLICK}"
        assert "one\ntwo" in client.parse_response(response)[0]


class TestHistory:
    @pytest.mark.parametrize("max_hist", [1, 3])
    def test_max_hist_bounds_the_observation(self, worker, max_hist):
        steps = [step_answer(color=(i * 40, 0, 0)) for i in range(6)]
        client = worker(reset_answer(), *steps, max_hist=max_hist)
        last, _ = client.reset()
        for i in range(6):
            ret, _ = client.step(CLICK)
            assert ret["prev_obs"] == last["obs"]
            assert ret["obs"].count("<|vision_start|>") == min(i + 2, max_hist)
            assert ret["obs"].count("<|action_start|>") == min(i + 2, max_hist) - 1
            assert ret["obs"].startswith("Do it<|vision_start|>")
            assert ret["obs"].endswith("<|vision_end|>")
            last = ret
        assert len(client.prompt["steps"]) == 2 * max_hist - 1

    def test_max_hist_must_be_positive(self, worker):
        with pytest.raises(ValueError):
            worker(max_hist=0)


def test_import_prints_and_configures_nothing():
    """In a fresh interpreter: reloading the module here would break later tests."""
    code = """
import logging
level = logging.getLogger().level
from cua_bench_rl.workers import worker_client
assert worker_client.logger.level == logging.NOTSET
assert logging.getLogger().level == level
assert not hasattr(worker_client, "DEBUG")
"""
    result = subprocess.run(
        [sys.executable, "-c", code], capture_output=True, text=True, timeout=60
    )
    assert (result.returncode, result.stdout, result.stderr) == (0, "", "")


@pytest.mark.asyncio
async def test_a_sandbox_that_fails_to_close_is_reported(caplog):
    class StuckEnv:
        async def close(self):
            raise RuntimeError("provider refused the delete")

    await worker_server._close_env_async(StuckEnv())

    assert "provider refused the delete" in caplog.text

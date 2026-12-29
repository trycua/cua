"""What the replay buffer keeps: no failed episodes, one copy per screenshot, bounded bytes."""

import multiprocessing as mp
import queue
import sys
import threading
from types import ModuleType
from unittest.mock import MagicMock

import pytest

pytest.importorskip("torch")

from cua_bench_rl.workers import dataloader as dataloader_module  # noqa: E402
from cua_bench_rl.workers.dataloader import (  # noqa: E402
    MultiTurnDataloader,
    ReplayBuffer,
    env_worker_process,
)

IMAGE_SIZE = 1000


def image(name):
    return f"<|vision_start|>{name:A<{IMAGE_SIZE}}<|vision_end|>"


def add_episode(buffer, uid, n_steps, worker_id=0, reward=1.0, finish=True, error=None):
    """Add an episode whose observations carry its whole history."""
    obs = "task" + image(f"{uid}-0")
    observations = [obs]
    for i in range(1, n_steps + 1):
        prev_obs, obs = obs, obs + f"click{i}" + image(f"{uid}-{i}")
        observations.append(obs)
        done = finish and i == n_steps
        ret = {"prev_obs": prev_obs, "obs": obs, "action": f"click{i}", "is_init": False}
        ret |= {"done": done, "reward": reward if done else 0.0, "error": None}
        if done and error:
            ret |= {"reward": None, "error": error}
        buffer.add((worker_id, ret, {"uid": uid}))
    return observations


def test_each_screenshot_is_stored_once():
    buffer = ReplayBuffer()
    observations = add_episode(buffer, "e", 20)
    sizes = [len(obs) for obs in observations]
    assert sum(sizes) > 200 * IMAGE_SIZE
    assert buffer.stored_bytes < 25 * IMAGE_SIZE
    images = {
        id(segment)
        for _, ret, _ in buffer.ready_buffer
        for key in ("obs", "prev_obs")
        for segment in ret[key].segments[1::2]
    }
    assert len(images) == 21


def test_sample_returns_the_original_observations():
    buffer = ReplayBuffer()
    observations = add_episode(buffer, "e", 4)
    samples = sorted(buffer.sample(10), key=lambda item: len(item[1]["obs"]))
    assert [ret["obs"] for _, ret, _ in samples] == observations[1:]
    assert [ret["prev_obs"] for _, ret, _ in samples] == observations[:-1]


def test_byte_cap_drops_the_oldest_experiences():
    buffer = ReplayBuffer(max_bytes=20 * IMAGE_SIZE)
    for n in range(10):
        add_episode(buffer, f"e{n}", 5)
        assert buffer.stored_bytes <= buffer.max_bytes
    uids = [meta["uid"] for _, _, meta in buffer.ready_buffer]
    assert uids[-5:] == ["e9"] * 5
    assert "e0" not in uids


def test_byte_cap_bounds_an_ongoing_episode(caplog):
    buffer = ReplayBuffer(max_bytes=10 * IMAGE_SIZE, gamma=0.5)
    images = ["task" + image(i) for i in range(51)]
    for i in range(50):
        done = i == 49
        ret = {"prev_obs": images[i], "obs": images[i + 1], "done": done, "reward": float(done)}
        buffer.add((0, ret, {"uid": "long"}))
        assert buffer.stored_bytes <= buffer.max_bytes
    assert len(caplog.records) == 1
    rewards = [ret["reward"] for _, ret, _ in buffer.ready_buffer]
    assert 1 <= len(rewards) < 50
    assert rewards == [0.5**i for i in reversed(range(len(rewards)))]


def test_step_larger_than_the_cap_is_dropped():
    buffer = ReplayBuffer(max_bytes=IMAGE_SIZE)
    add_episode(buffer, "e", 1)
    assert (len(buffer), buffer.stored_bytes, buffer.episode_buffer) == (0, 0, {})


def test_capacity_and_outcome_mode_release_bytes():
    buffer = ReplayBuffer(capacity=2, only_keep_outcome=True)
    for n in range(5):
        add_episode(buffer, f"e{n}", 1)
    assert [meta["uid"] for _, _, meta in buffer.ready_buffer] == ["e3", "e4"]
    assert buffer.stored_bytes < 5 * IMAGE_SIZE
    buffer.clear()
    assert buffer.stored_bytes == 0


def test_failed_episode_is_dropped():
    buffer = ReplayBuffer()
    add_episode(buffer, "bad", 3, error="grader failed: boom")
    assert (len(buffer), buffer.stored_bytes, buffer.episode_buffer) == (0, 0, {})
    add_episode(buffer, "good", 3, reward=0.0)
    assert [ret["reward"] for _, ret, _ in buffer.ready_buffer] == [0.0] * 3


class ScriptedEnv:
    """Env client whose steps answer by action; runs inside the worker process."""

    def __init__(self, config):
        if config.get("broken"):
            raise ValueError("bad config")
        self.episodes = 0

    def reset(self):
        self.episodes += 1
        return {"obs": "start", "done": False, "is_init": True}, {"uid": f"e{self.episodes}"}

    def step(self, action):
        if action == "lost":
            return self.reset()
        if action == "raise":
            raise RuntimeError("worker unreachable")
        ret = {"prev_obs": "start", "obs": "next", "action": action, "is_init": False}
        ret |= {"done": action != "go", "reward": 1.0 if action == "win" else 0.0, "error": None}
        if action == "grader":
            ret |= {"reward": None, "error": "grader failed: boom"}
        return ret, {"uid": f"e{self.episodes}"}


@pytest.fixture
def loader(monkeypatch):
    monkeypatch.setattr(dataloader_module, "WORKER_POLL_INTERVAL", 0.2)
    loaders = []

    def build(**config):
        loader = MultiTurnDataloader(ScriptedEnv, [config], tokenizer=None, batch_size=1)
        loaders.append(loader)
        return loader

    yield build
    for loader in loaders:
        loader.close()


def run(loader, *actions):
    loader._gather_env_ret()
    for action in actions:
        loader._send_action(0, action, None)
        loader._gather_env_ret()


def test_loader_drops_failed_episodes_and_goes_on(loader):
    loader = loader()
    run(loader, "go", "grader", "ignored")
    assert len(loader.replay) == 0
    assert loader.replay.episode_buffer == {}
    assert loader.running_outcome_reward() == 0
    run_more = ["go", "win"]
    for action in run_more:
        loader._send_action(0, action, None)
        loader._gather_env_ret()
    assert len(loader.replay) == 2
    assert loader.running_outcome_reward() == pytest.approx(0.01)


def test_loader_drops_the_episode_of_a_lost_env(loader):
    loader = loader()
    run(loader, "go", "lost")
    assert loader.replay.episode_buffer == {}


def test_loader_reports_a_failed_worker(loader):
    with pytest.raises(RuntimeError, match="worker unreachable"):
        run(loader(), "raise")
    with pytest.raises(RuntimeError, match="bad config"):
        run(loader(broken=True))


def test_loader_reports_a_dead_worker(loader):
    loader = loader()
    run(loader)
    loader._workers[0].kill()
    loader._workers[0].join(timeout=5)
    with pytest.raises(RuntimeError, match="died"):
        loader._gather_env_ret()


@pytest.mark.parametrize("wait", [lambda loader: loader.sample_from_buffer(1), next])
def test_loader_does_not_wait_for_a_result_nobody_will_send(loader, wait):
    loader = loader()
    loader._gather_env_ret()
    loader._env_states[0].clear()
    errors = []

    def target():
        try:
            wait(loader)
        except RuntimeError as error:
            errors.append(str(error))

    waiter = threading.Thread(target=target, daemon=True)
    waiter.start()
    waiter.join(timeout=5)
    assert errors and "async_step" in errors[0]


def test_loader_refuses_a_sample_larger_than_the_buffer(loader):
    loader = loader()
    loader.replay.capacity = 2
    with pytest.raises(ValueError, match="replay capacity"):
        loader.sample_from_buffer(3)


def test_worker_process_function_reports_errors():
    results = mp.Queue()
    env_worker_process({"broken": True}, mp.Queue(), results, 3, ScriptedEnv)
    worker_id, ret, _ = results.get(timeout=5)
    assert worker_id == 3
    assert "bad config" in ret["worker_error"]


def test_image_prompts_keep_all_three_position_axes(monkeypatch):
    torch = pytest.importorskip("torch")
    axes = torch.arange(12).reshape(3, 4)
    verl = ModuleType("verl.models.transformers.qwen2_vl")
    verl.get_rope_index = lambda *args, **kwargs: axes
    for name in ("verl", "verl.models", "verl.models.transformers"):
        monkeypatch.setitem(sys.modules, name, ModuleType(name))
    monkeypatch.setitem(sys.modules, verl.__name__, verl)
    ids = torch.ones(1, 4, dtype=torch.long)
    monkeypatch.setattr(
        dataloader_module, "tokenize_and_postprocess_data", lambda **kwargs: (ids, ids)
    )

    loader = MultiTurnDataloader.__new__(MultiTurnDataloader)
    loader._is_multi_modal = True
    loader._tokenizer = loader._processor = MagicMock()
    loader._processor.image_processor.return_value = {"image_grid_thw": None}
    loader._max_prompt_length = 4
    (row,) = loader._preprocess_batch([(0, {"obs": "look"}, {})], False, use_prev_obs=False)
    assert torch.equal(row["position_ids"], axes)


def test_closing_after_an_episode_does_not_start_another():
    """A new episode here is a sandbox that nothing would ever step or release."""
    actions, results, envs = queue.Queue(), queue.Queue(), []

    def make_env(config):
        envs.append(ScriptedEnv(config))
        return envs[-1]

    actions.put((0, "win", None))
    actions.put((None, None, None))  # what close() sends
    worker = threading.Thread(
        target=env_worker_process, args=({}, actions, results, 0, make_env), daemon=True
    )
    worker.start()
    worker.join(timeout=5)

    assert not worker.is_alive()
    assert envs[0].episodes == 1

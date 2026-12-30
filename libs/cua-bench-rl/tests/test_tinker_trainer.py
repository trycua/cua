"""The Tinker trainer: batches, checkpoints, rewards, rollouts and the training loop.

CI installs neither tinker nor tinker_cookbook, so small fakes stand in for both.
"""

import json
import math
import os
import sys
import time
from types import ModuleType, SimpleNamespace

import pytest
from PIL import Image


class Prompt:
    """Stands in for tinker's ModelInput: a flat list of tokens."""

    def __init__(self, tokens):
        self.tokens = list(tokens)

    @property
    def length(self):
        return len(self.tokens)

    def append(self, chunk):
        return Prompt(self.tokens + list(chunk.tokens))


class Future:
    def __init__(self, value):
        self.value = value

    def result(self):
        return self.value


def fake_module(monkeypatch, name, **attributes):
    module = ModuleType(name)
    vars(module).update(attributes)
    module.__path__ = []
    monkeypatch.setitem(sys.modules, name, module)
    parent, _, child = name.rpartition(".")
    if parent:
        monkeypatch.setattr(sys.modules[parent], child, module, raising=False)
    return module


@pytest.fixture
def service():
    """The fake Tinker service, recording how the training client was created."""

    class Service:
        created = []

        def __init__(self, api_key):
            pass

        def create_lora_training_client(self, **kwargs):
            self.created.append("fresh")
            return FakeTrainingClient()

        def create_training_client_from_state_with_optimizer(self, path):
            self.created.append(path)
            return FakeTrainingClient()

    Service.created = []
    return Service


@pytest.fixture(autouse=True)
def fake_tinker(monkeypatch, service):
    record = SimpleNamespace
    fake_module(monkeypatch, "tinker", ServiceClient=service)
    fake_module(
        monkeypatch,
        "tinker.types",
        EncodedTextChunk=record,
        Datum=record,
        AdamParams=record,
        SamplingParams=record,
        ModelInput=Prompt,
    )
    fake_module(
        monkeypatch,
        "tinker.types.tensor_data",
        TensorData=SimpleNamespace(from_torch=lambda tensor: tensor.tolist()),
    )
    fake_module(monkeypatch, "tinker_cookbook")
    fake_module(monkeypatch, "tinker_cookbook.renderers", get_renderer=lambda *a, **k: Renderer())
    fake_module(
        monkeypatch, "tinker_cookbook.model_info", get_recommended_renderer_name=lambda m: "fake"
    )
    fake_module(
        monkeypatch,
        "tinker_cookbook.image_processing_utils",
        get_image_processor=lambda model: None,
    )
    fake_module(
        monkeypatch,
        "transformers",
        AutoTokenizer=SimpleNamespace(from_pretrained=lambda *a, **k: Tokenizer()),
    )
    package = "cua_bench_rl.trainer.off_policy.tinker"
    for name in ("grpo", "rl_loop", "checkpoints"):
        monkeypatch.delitem(sys.modules, f"{package}.{name}", raising=False)


class Tokenizer:
    def encode(self, text, add_special_tokens=True):
        return [ord(c) for c in text]


class Renderer:
    """Text becomes its characters, an image becomes -1, and the prompt ends with -2."""

    def build_generation_prompt(self, messages):
        tokens = []
        for part in messages[0]["content"]:
            tokens += [-1] if part["type"] == "image" else [ord(c) for c in part["text"]]
        return Prompt(tokens + [-2])


class Sampler:
    """The logprob of a token is -token/1000, so the test can see where each one lands."""

    def __init__(self, logprobs=None):
        self.logprobs = logprobs

    def compute_logprobs(self, prompt, prompt_logprobs_last_n=None):
        if self.logprobs is not None:
            return Future(self.logprobs)
        return Future([-t / 1000 for t in prompt.tokens[-prompt_logprobs_last_n:]])


class FakeTrainingClient:
    def forward_backward(self, datums, loss_fn):
        self.datums = datums
        return Future(SimpleNamespace(metrics={"loss:sum": 1.5}))

    def optim_step(self, params):
        return Future(SimpleNamespace(metrics={"grad": 2.0}))

    def save_state(self, name, **kwargs):
        return Future(SimpleNamespace(path=f"tinker://run/{name}"))

    def save_weights_and_get_sampling_client(self):
        return Sampler()


def episode(reward, *actions):
    from cua_bench_rl.trainer.off_policy.tinker.traces import Episode, Step

    screenshot = Image.new("RGB", (2, 2))
    steps = [Step(i, screenshot, action) for i, action in enumerate(actions, 1)]
    return Episode(f"t{reward}", "T", steps, reward, task_key="T")


def recorded_task(**fields):
    from cua_bench import Task

    return repr(Task(**fields))


def build(episodes, sampler=None):
    from cua_bench_rl.trainer.off_policy.tinker import grpo

    return grpo.build_batch(
        renderer=Renderer(),
        episodes=episodes,
        sampling_client=sampler or Sampler(),
        tokenizer=Tokenizer(),
    )


class TestBatch:
    def test_one_datum_per_step_trains_only_on_the_action(self):
        pytest.importorskip("torch")
        datums = build([episode(1.0, "ab", "c"), episode(0.0, "d")])
        assert len(datums) == 3

        first, second, third = datums
        a, b, c = map(ord, "abc")
        assert first.model_input.tokens == [ord("T"), -1, -2, a]
        inputs = first.loss_fn_inputs
        assert inputs["target_tokens"] == [0, 0, a, b]
        assert inputs["advantages"] == [0.0, 0.0, 0.5, 0.5]
        assert inputs["logprobs"] == pytest.approx([0, 0, -a / 1000, -b / 1000])

        # The second step's prompt holds the first step; a one-token action adds no input.
        assert second.model_input.tokens == [ord("T"), -1, a, b, -1, -2]
        assert second.loss_fn_inputs["target_tokens"] == [0] * 5 + [c]
        assert third.loss_fn_inputs["advantages"] == [0.0, 0.0, -0.5]

    def test_variants_with_the_same_instruction_have_their_own_baseline(self):
        easy, hard = episode(1.0, "a"), episode(0.0, "b")
        hard.task_key = "other variant"
        assert build([easy, hard]) == []

    def test_equal_rewards_give_nothing_to_train_on(self):
        assert build([episode(1.0, "a"), episode(1.0, "b")]) == []

    @pytest.mark.parametrize("logprobs", [[None, -0.1], [-0.1]])
    def test_missing_reference_logprob_is_an_error(self, logprobs):
        with pytest.raises(RuntimeError, match="logprob"):
            build([episode(1.0, "ab"), episode(0.0, "cd")], Sampler(logprobs))

    def test_train_step_reports_the_loss(self):
        from cua_bench_rl.trainer.off_policy.tinker import grpo

        metrics = grpo.train_step(FakeTrainingClient(), [object()], grpo.GRPOConfig())
        assert metrics == {"loss": 1.5, "n_datums": 1, "grad": 2.0}


class TestCheckpoints:
    def save(self, log_path, epoch):
        from cua_bench_rl.trainer.off_policy.tinker import checkpoints

        checkpoints.save_checkpoint(
            training_client=FakeTrainingClient(),
            name=f"epoch-{epoch}",
            log_path=str(log_path),
            kind="state",
            loop_state={"epoch": epoch},
        )

    def test_saved_checkpoint_is_found_again(self, tmp_path):
        from cua_bench_rl.trainer.off_policy.tinker import checkpoints

        self.save(tmp_path, 5)
        self.save(tmp_path, 10)
        last = checkpoints.get_last_checkpoint(str(tmp_path))
        assert (last.state_path, last.epoch) == ("tinker://run/epoch-10", 10)
        assert os.listdir(tmp_path) == ["checkpoints.json"]

    @pytest.mark.parametrize("content", ['[{"state_path": "tink', "{}", '[{"epoch": 5}]'])
    def test_corrupt_manifest_is_an_error_and_is_kept(self, tmp_path, content):
        from cua_bench_rl.trainer.off_policy.tinker import checkpoints

        manifest = tmp_path / "checkpoints.json"
        manifest.write_text(content)
        with pytest.raises(RuntimeError, match="manifest"):
            checkpoints.get_last_checkpoint(str(tmp_path))
        with pytest.raises(RuntimeError, match="manifest"):
            self.save(tmp_path, 5)
        assert manifest.read_text() == content

    def test_interrupted_write_keeps_the_old_manifest(self, tmp_path, monkeypatch):
        from cua_bench_rl.trainer.off_policy.tinker import checkpoints

        self.save(tmp_path, 5)

        def interrupted(*args, **kwargs):
            raise KeyboardInterrupt

        monkeypatch.setattr(checkpoints.os, "replace", interrupted)
        with pytest.raises(KeyboardInterrupt):
            self.save(tmp_path, 10)
        assert checkpoints.get_last_checkpoint(str(tmp_path)).epoch == 5
        assert os.listdir(tmp_path) == ["checkpoints.json"]


class TestTraceRewards:
    @pytest.fixture
    def load(self, monkeypatch):
        def load(data):
            row = {"event_name": "evaluate", "data_json": json.dumps(data), "trajectory_id": "t"}
            fake_module(monkeypatch, "datasets", load_from_disk=lambda path: [row])
            from cua_bench_rl.trainer.off_policy.tinker.traces import load_episode

            return load_episode("trace")

        return load

    @pytest.mark.parametrize(
        "result,reward", [(0.5, 0.5), (True, 1.0), ([1.0, 0.0], 0.5), ([None, 1], 1.0), (0, 0.0)]
    )
    def test_reward(self, load, result, reward):
        assert load({"result": result}).terminal_reward == reward

    @pytest.mark.parametrize(
        "data", [{}, {"result": None}, {"result": []}, {"result": math.nan}, {"result": [math.inf]}]
    )
    def test_no_finite_reward_drops_the_episode(self, load, data):
        assert load(data) is None


class TestTracePrompt:
    @pytest.mark.parametrize(
        "description", ["Click OK", 'It\'s "quoted"', "a\nb\\", "x', metadata={'a': 1}", ""]
    )
    def test_prompt_is_only_what_the_agent_was_told(self, monkeypatch, description):
        """The recorded repr also holds the metadata, which may give the answer away."""
        task = recorded_task(
            description=description, metadata={"expected": "42"}, computer={"provider": "native"}
        )
        rows = [
            {"event_name": name, "data_json": json.dumps(data), "trajectory_id": "t"}
            for name, data in (("reset", {"task": task}), ("evaluate", {"result": 1.0}))
        ]
        fake_module(monkeypatch, "datasets", load_from_disk=lambda path: rows)
        from cua_bench_rl.trainer.off_policy.tinker.traces import load_episode

        loaded = load_episode("trace")
        assert loaded.task_description == description
        assert loaded.task_key == task


class TestRolloutTimeout:
    @pytest.fixture
    def cb(self, tmp_path, monkeypatch):
        """Put a ``cb`` on PATH that runs this Python code."""

        def install(code):
            script = tmp_path / "cb"
            script.write_text(f"#!{sys.executable}\n{code}")
            script.chmod(0o755)
            monkeypatch.setenv("PATH", str(tmp_path), prepend=os.pathsep)

        return install

    def test_hung_cb_is_stopped_after_it_cleaned_up(self, cb, tmp_path):
        from cua_bench_rl.trainer.off_policy.tinker import rollout

        cb(
            "import pathlib, signal, sys, time\n"
            "def stop(*args):\n"
            f"    pathlib.Path({str(tmp_path / 'released')!r}).touch()\n"
            "    sys.exit(1)\n"
            "signal.signal(signal.SIGTERM, stop)\n"
            "time.sleep(20)\n"
        )
        start = time.monotonic()
        with pytest.raises(TimeoutError, match="within 2s"):
            rollout.run_rollouts("tasks", "agent", "model", 5, timeout=2)
        assert time.monotonic() - start < 15
        assert (tmp_path / "released").exists()

    @pytest.mark.parametrize("status", ["queued", "completed"])
    def test_run_is_over_once_cb_exited(self, cb, tmp_path, monkeypatch, status):
        """A crashed cb leaves its sessions unfinished: nothing will ever finish them."""
        from cua_bench.sessions import manager
        from cua_bench_rl.trainer.off_policy.tinker import rollout

        run_id = "0123abcd"
        run_dir = tmp_path / "cua-bench" / "runs" / run_id
        run_dir.mkdir(parents=True)
        monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
        monkeypatch.setattr(
            manager, "list_sessions", lambda: [{"run_id": run_id, "status": status}]
        )
        cb(f"import sys\nprint('Run ID:  {run_id}')\nsys.exit('no provider')\n")

        def run():
            return rollout.run_rollouts("tasks", "agent", "model", 5, timeout=5)

        if status == "completed":  # cb also exits with 1 when a task failed
            assert run() == [(run_id, run_dir)]
        else:
            with pytest.raises(RuntimeError, match="(?s)code 1 before run 0123abcd.*no provider"):
                run()

    def test_cb_gets_only_options_it_still_uses(self, cb, tmp_path):
        """`--with <path>` is obsolete: agents come from the Python environment of ``cb``."""
        from cua_bench.cli.main import build_parser
        from cua_bench_rl.trainer.off_policy.tinker import rollout

        argv_file = tmp_path / "argv.json"
        cb(
            "import json, pathlib, sys\n"
            f"pathlib.Path({str(argv_file)!r}).write_text(json.dumps(sys.argv[1:]))\n"
        )
        with pytest.raises(RuntimeError, match="Could not parse run_id"):
            rollout.run_rollouts("tasks", "opencua", "openai/opencua", 5, timeout=20)
        args = build_parser().parse_args(json.loads(argv_file.read_text()))
        assert (args.dataset_path, args.agent, args.model) == ("tasks", "opencua", "openai/opencua")
        assert args.max_steps == 5
        assert args.dev_paths is None

    def test_cb_that_ignores_the_stop_is_killed(self, cb, monkeypatch):
        from cua_bench_rl.trainer.off_policy.tinker import rollout

        monkeypatch.setattr(rollout, "STOP_GRACE_SECONDS", 0.5, raising=False)
        cb("import signal, time\nsignal.signal(signal.SIGTERM, signal.SIG_IGN)\ntime.sleep(20)\n")
        start = time.monotonic()
        with pytest.raises(TimeoutError):
            rollout.run_rollouts("tasks", "agent", "model", 5, timeout=2)
        assert time.monotonic() - start < 15


class TestLoop:
    @pytest.fixture
    def train(self, monkeypatch, tmp_path):
        def train(rewards=(1.0, 1.0), **config):
            from cua_bench_rl.trainer.off_policy.tinker import rl_loop, rollout, traces

            calls = []

            def run_rollouts(**kwargs):
                calls.append(kwargs)
                return [("r1", tmp_path)]

            monkeypatch.setattr(rollout, "run_rollouts", run_rollouts)
            monkeypatch.setattr(
                traces, "load_runs", lambda dirs: [episode(reward, "a") for reward in rewards]
            )
            defaults = {"tinker_api_key": "k", "log_path": str(tmp_path / "log"), "epochs": 1}
            rl_loop.run(rl_loop.TrainingConfig(**(defaults | config)))
            return calls

        return train

    def test_loop_trains_and_saves(self, train, capsys, tmp_path):
        pytest.importorskip("torch")
        train(rewards=(1.0, 0.0))
        assert "Training on 2 datums" in capsys.readouterr().out
        manifest = json.loads((tmp_path / "log/checkpoints.json").read_text())
        assert manifest[-1]["state_path"] == "tinker://run/final"

    def test_agents_use_the_configured_inference_server(self, train):
        (call,) = train(vllm_base_url="http://gpu:1/v1", rollout_env={"A": "b"})
        assert call["extra_env"] == {"OPENAI_ENDPOINT": "http://gpu:1/v1", "A": "b"}
        (call,) = train(rollout_env={"OPENAI_ENDPOINT": "http://other/v1"}, epochs=2)
        assert call["extra_env"] == {"OPENAI_ENDPOINT": "http://other/v1"}

    def test_explicit_checkpoint_wins_over_the_last_one(self, train, service, tmp_path):
        log = tmp_path / "log"
        log.mkdir()
        entries = [{"state_path": f"tinker://run/{e}", "epoch": e} for e in (1, 2)]
        (log / "checkpoints.json").write_text(json.dumps(entries))
        assert len(train(resume_from="tinker://run/1", epochs=3)) == 2
        assert service.created == ["tinker://run/1"]

    def test_a_checkpoint_past_the_last_epoch_keeps_its_epoch(self, train, tmp_path):
        """Otherwise the next resume trains epochs the weights have already seen."""
        log = tmp_path / "log"
        log.mkdir()
        (log / "checkpoints.json").write_text(
            json.dumps([{"state_path": "tinker://run/3", "epoch": 3}])
        )
        assert train(epochs=1) == []
        assert json.loads((log / "checkpoints.json").read_text())[-1]["epoch"] == 3

    def test_checkpoint_of_another_run_starts_at_epoch_one(self, train, service):
        assert len(train(resume_from="tinker://other/9", epochs=2)) == 2
        assert service.created == ["tinker://other/9"]

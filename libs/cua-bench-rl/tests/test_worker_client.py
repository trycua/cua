"""Tests for the CBEnvWorkerClient HTTP client interface.

This module tests the CBEnvWorkerClient which communicates with worker servers
via REST API endpoints.
"""

import base64
import io
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from unittest.mock import MagicMock, patch

import pytest
import requests
from cua_bench_rl.workers.worker_client import CBEnvWorkerClient
from PIL import Image


def create_test_image(width=1024, height=768, color="blue"):
    """Create a test image and return base64 encoded string."""
    img = Image.new("RGB", (width, height), color=color)
    buffer = io.BytesIO()
    img.save(buffer, format="PNG")
    return base64.b64encode(buffer.getvalue()).decode("utf-8")


class TestCBEnvWorkerClientReset:
    """Tests for CBEnvWorkerClient.reset() - the /reset endpoint."""

    @patch("requests.post")
    def test_reset_calls_correct_endpoint(self, mock_post):
        """Test that reset() calls POST /reset."""
        img_b64 = create_test_image(1024, 768)

        mock_response = MagicMock()
        mock_response.json.return_value = {
            "screenshot": img_b64,
            "instruction": "Click the button",
            "env_id": 0,
        }
        mock_post.return_value = mock_response

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        client.reset()

        # Verify POST /reset was called
        mock_post.assert_called_once()
        call_args = mock_post.call_args
        assert "/reset" in call_args[0][0]
        assert call_args[1]["json"]["env_path"] == "./task"
        assert call_args[1]["json"]["task_index"] == 0

    @patch("requests.post")
    def test_reset_returns_observation(self, mock_post):
        """Test that reset() returns observation dict."""
        img_b64 = create_test_image(1024, 768)

        mock_response = MagicMock()
        mock_response.json.return_value = {
            "screenshot": img_b64,
            "instruction": "Click the red button",
            "env_id": 0,
        }
        mock_post.return_value = mock_response

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        env_ret, meta_info = client.reset()

        # Check env_ret structure
        assert "obs" in env_ret
        assert env_ret["done"] is False
        assert env_ret["is_init"] is True

        # Check meta_info
        assert "uid" in meta_info
        assert client.uid == meta_info["uid"]

    @patch("requests.post")
    def test_reset_clears_state(self, mock_post):
        """Test that reset() clears previous episode state."""
        img_b64 = create_test_image(1024, 768)

        mock_response = MagicMock()
        mock_response.json.return_value = {
            "screenshot": img_b64,
            "instruction": "Test",
            "env_id": 0,
        }
        mock_post.return_value = mock_response

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        client.step_count = 10
        client.done = True

        client.reset()

        assert client.step_count == 0
        assert client.done is False


class TestCBEnvWorkerClientStep:
    """Tests for CBEnvWorkerClient.step() - the /step endpoint."""

    @patch("requests.post")
    def test_step_calls_correct_endpoint(self, mock_post):
        """Test that step() calls POST /step."""
        img_b64 = create_test_image(1024, 768)

        # Setup mock for both reset and step
        def mock_post_side_effect(url, **kwargs):
            mock_resp = MagicMock()
            if "/reset" in url:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "instruction": "Test",
                    "env_id": 0,
                }
            else:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "reward": 0.0,
                    "done": False,
                }
            return mock_resp

        mock_post.side_effect = mock_post_side_effect

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        client.reset()

        # Step with action string
        action = "<|action_start|>click(500,500)<|action_end|>"
        client.step(action)

        # Verify POST /step was called (second call after reset)
        assert mock_post.call_count == 2
        step_call = mock_post.call_args_list[1]
        assert "/step" in step_call[0][0]
        assert step_call[1]["json"]["env_id"] == 0
        assert "action" in step_call[1]["json"]

    @patch("requests.post")
    def test_step_returns_observation(self, mock_post):
        """Test that step() returns observation dict."""
        img_b64 = create_test_image(1024, 768)

        def mock_post_side_effect(url, **kwargs):
            mock_resp = MagicMock()
            if "/reset" in url:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "instruction": "Test",
                    "env_id": 0,
                }
            else:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "reward": 0.5,
                    "done": False,
                }
            return mock_resp

        mock_post.side_effect = mock_post_side_effect

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        client.reset()

        action = "<|action_start|>click(500,500)<|action_end|>"
        env_ret, meta_info = client.step(action)

        # Check env_ret structure
        assert "obs" in env_ret
        assert "action" in env_ret
        assert "reward" in env_ret
        assert "done" in env_ret
        assert env_ret["is_init"] is False

    @patch("requests.post")
    def test_step_increments_counter(self, mock_post):
        """Test that step() increments step_count."""
        img_b64 = create_test_image(1024, 768)

        def mock_post_side_effect(url, **kwargs):
            mock_resp = MagicMock()
            if "/reset" in url:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "instruction": "Test",
                    "env_id": 0,
                }
            else:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "reward": 0.0,
                    "done": False,
                }
            return mock_resp

        mock_post.side_effect = mock_post_side_effect

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        client.reset()

        assert client.step_count == 0

        client.step("<|action_start|>click(500,500)<|action_end|>")
        assert client.step_count == 1

        client.step("<|action_start|>click(600,600)<|action_end|>")
        assert client.step_count == 2

    @patch("requests.post")
    def test_step_sets_done_flag(self, mock_post):
        """Test that step() sets done flag when episode ends."""
        img_b64 = create_test_image(1024, 768)

        def mock_post_side_effect(url, **kwargs):
            mock_resp = MagicMock()
            if "/reset" in url:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "instruction": "Test",
                    "env_id": 0,
                }
            else:
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "reward": 1.0,
                    "done": True,
                }
            return mock_resp

        mock_post.side_effect = mock_post_side_effect

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        client.reset()

        env_ret, _ = client.step("<|action_start|>done()<|action_end|>")

        assert client.done is True
        assert env_ret["done"] is True
        assert env_ret["reward"] == 1.0

    @patch("requests.post")
    def test_step_starts_a_new_episode_when_the_env_was_released(self, mock_post):
        """A 404 from /step means the server released the env (its timeout passed).

        Re-sending the step can never succeed then; step() starts a new episode.
        """
        img_b64 = create_test_image(1024, 768)
        resets = []
        steps = []

        class GaveUp(BaseException):
            """Ends the old retry-forever loop (step_attempt catches Exception only)."""

        def mock_post_side_effect(url, **kwargs):
            mock_resp = MagicMock()
            if "/reset" in url:
                resets.append(kwargs["json"])
                mock_resp.json.return_value = {
                    "screenshot": img_b64,
                    "instruction": "Test",
                    "env_id": len(resets) - 1,
                }
                return mock_resp
            steps.append(kwargs["json"])
            if len(steps) > 20:
                raise GaveUp
            mock_resp.status_code = 404
            mock_resp.raise_for_status.side_effect = requests.HTTPError(
                "404 Client Error: Not Found for url: http://localhost:8001/step",
                response=mock_resp,
            )
            return mock_resp

        mock_post.side_effect = mock_post_side_effect

        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)
        _, first = client.reset()

        try:
            env_ret, meta_info = client.step("<|action_start|>click(500,500)<|action_end|>")
        except GaveUp:
            pytest.fail(
                f"step() re-sent the step {len(steps) - 1} times for an env the server released"
            )

        assert len(steps) == 1
        assert len(resets) == 2
        assert env_ret["is_init"] is True
        assert env_ret["done"] is False
        assert meta_info["uid"] != first["uid"]
        assert client.env_id == 1
        assert client.step_count == 0


class TestCBEnvWorkerClientActions:
    """Tests for action processing in CBEnvWorkerClient."""

    def test_check_and_fix_action_click(self):
        """Test click action processing."""
        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)

        action_str, action_obj = client.check_and_fix_action("click(500,500)")

        assert "click(" in action_str
        # Action object is a ClickAction with denormalized coordinates
        from cua_bench.types import ClickAction

        assert isinstance(action_obj, ClickAction)

    def test_check_and_fix_action_scroll_keeps_the_point(self):
        """The model's scroll point is scaled to pixels like a click's."""
        from cua_bench.types import ScrollAction

        client = CBEnvWorkerClient(
            {
                "server_url": "http://localhost:8001",
                "task_configs": [{"env_path": "./task"}],
                "max_step": 50,
                "max_hist": 10,
                "timeout": 300,
                "img_w": 1920,
                "img_h": 1080,
            }
        )

        action_str, action = client.check_and_fix_action("scroll(250,500,down)")

        assert action_str == "scroll(250,500,down)"
        assert action == ScrollAction(direction="down", amount=100, x=480, y=540)

    def test_check_and_fix_action_finish(self):
        """Test finish action processing."""
        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)

        action_str, action_obj = client.check_and_fix_action("done()")

        assert "done()" in action_str
        from cua_bench.types import DoneAction

        assert isinstance(action_obj, DoneAction)

    def test_check_and_fix_action_invalid(self):
        """Test invalid action falls back to wait."""
        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)

        action_str, action_obj = client.check_and_fix_action("invalid_action()")

        assert action_str == "wait()"
        from cua_bench.types import WaitAction

        assert isinstance(action_obj, WaitAction)


class TestCBEnvWorkerClientObservations:
    """Tests for observation formatting in CBEnvWorkerClient."""

    def test_prompt_to_input_obs(self):
        """Test prompt to observation conversion."""
        task_configs = [{"env_path": "./task", "task_index": 0, "split": "train"}]
        env_config = {
            "server_url": "http://localhost:8001",
            "task_configs": task_configs,
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
        client = CBEnvWorkerClient(env_config)

        prompt = {
            "instruction": "Click the button",
            "steps": [
                "<|vision_start|>img1<|vision_end|>",
                "<|action_start|>click(500,500)<|action_end|>",
                "<|vision_start|>img2<|vision_end|>",
            ],
        }

        obs = client.prompt_to_input_obs(prompt)

        assert "Click the button" in obs
        assert "<|vision_start|>img1<|vision_end|>" in obs
        assert "<|action_start|>click(500,500)<|action_end|>" in obs
        assert "<|vision_start|>img2<|vision_end|>" in obs


def test_default_image_size_is_landscape():
    client = CBEnvWorkerClient(
        {
            "server_url": "http://localhost:8001",
            "task_configs": [],
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
    )

    _, action = client.check_and_fix_action("click(1000,1000)")

    assert (action.x, action.y) == (1920, 1080)


def test_render_marks_each_click_on_its_own_screenshot():
    client = CBEnvWorkerClient(
        {
            "server_url": "http://localhost:8001",
            "task_configs": [],
            "max_step": 50,
            "max_hist": 10,
            "timeout": 300,
        }
    )
    image = client.check_and_resize_image(create_test_image())
    screenshot = f"<|vision_start|>{image}<|vision_end|>"
    client.prompt = {
        "instruction": "Click twice",
        "steps": [
            screenshot,
            "<|action_start|>click(250,500)<|action_end|>",
            screenshot,
            "<|action_start|>click(750,500)<|action_end|>",
            screenshot,
        ],
    }

    rendered = client.render()

    # Screenshots are 700 high, texts 100, each followed by 20 of padding.
    marks = [
        [rendered.getpixel((20 + x, top + 350)) == (255, 0, 0) for x in (315, 945)]
        for top in (140, 980, 1820)
    ]
    assert marks == [[False, False], [True, False], [False, True]]


@pytest.fixture
def recording_server():
    """Start HTTP servers that record what they are asked and answer with their name."""
    servers = []

    def start(name):
        seen = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                seen.append((self.path, self.headers["Authorization"]))
                body = f'"{name}"'.encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        servers.append(server)
        return server.server_port, seen

    yield start
    for server in servers:
        server.shutdown()
        server.server_close()


@pytest.mark.parametrize("variable", ["HTTP_PROXY", "ALL_PROXY"])
def test_a_proxy_never_sees_the_token_of_a_local_worker(recording_server, monkeypatch, variable):
    for name in ("HTTP_PROXY", "ALL_PROXY", "NO_PROXY"):
        monkeypatch.delenv(name, raising=False)
        monkeypatch.delenv(name.lower(), raising=False)
    worker_port, worker_seen = recording_server("worker")
    proxy_port, proxy_seen = recording_server("proxy")
    monkeypatch.setenv(variable, f"http://127.0.0.1:{proxy_port}")
    config = {
        "task_configs": [],
        "max_step": 50,
        "max_hist": 10,
        "timeout": 300,
        "token": "secret-token-0123456789",
    }

    local = CBEnvWorkerClient({**config, "server_url": f"http://127.0.0.1:{worker_port}"})
    assert local._post("/step", {}) == "worker"
    assert worker_seen == [("/step", "Bearer secret-token-0123456789")]
    assert proxy_seen == []

    # A remote worker may only be reachable through the proxy.
    remote = CBEnvWorkerClient({**config, "server_url": "http://worker.invalid:8001"})
    assert remote._post("/step", {}) == "proxy"

import base64
import io
import logging
import random
import re
import time
import uuid
from typing import Any, Dict, List, Optional
from urllib.parse import urlsplit

import numpy as np
import requests
from cua_bench.actions import action_to_dict
from cua_bench.types import (
    ClickAction,
    DoneAction,
    DoubleClickAction,
    DragAction,
    HotkeyAction,
    KeyAction,
    RightClickAction,
    ScrollAction,
    TypeAction,
    WaitAction,
)
from PIL import Image
from urllib3.exceptions import NewConnectionError

from .worker_security import find_token, is_loopback

logger = logging.getLogger(__name__)

MAX_RETRY_DELAY = 30.0
# None turns off the proxy that requests would take from the environment.
NO_PROXY = {"http": None, "https": None, "all": None}


class WorkerRequestError(RuntimeError):
    """The worker cannot be used: it stayed unreachable or refuses our requests."""


class _BearerAuth(requests.auth.AuthBase):
    """Send the worker token. As ``auth=``, so a netrc entry cannot replace it."""

    def __init__(self, token: str):
        self._token = token

    def __call__(self, request):
        request.headers["Authorization"] = f"Bearer {self._token}"
        return request


def _was_not_sent(error: Exception) -> bool:
    """Whether ``error`` proves the request never reached the worker."""
    if isinstance(error, requests.ConnectTimeout):
        return True
    reason = getattr(error.args[0], "reason", None) if error.args else None
    return isinstance(error, requests.ConnectionError) and isinstance(reason, NewConnectionError)


def _status_code(error: Exception) -> Optional[int]:
    response = getattr(error, "response", None)
    return None if response is None else response.status_code


def _is_refusal(status: Optional[int]) -> bool:
    """A 4xx answer: sending the same request again cannot help."""
    return status is not None and 400 <= status < 500


def pillow_to_jpg_string(img):
    # Save to bytes buffer as JPG
    buffer = io.BytesIO()
    img.save(buffer, format="JPEG", quality=80)
    jpg_bytes = buffer.getvalue()
    # Encode bytes to base64 string
    jpg_string = base64.b64encode(jpg_bytes).decode("utf-8")
    return jpg_string


def jpg_string_to_pillow(jpg_string):
    # Decode base64 string to bytes
    jpg_bytes = base64.b64decode(jpg_string)
    # Convert bytes to PIL Image
    buffer = io.BytesIO(jpg_bytes)
    img = Image.open(buffer)
    return img


def rgb_to_jpg_string(rgb_array):
    """
    Convert RGB array to JPG-encoded base64 string.
    Input: numpy array of shape (height, width, 3) with values 0-255
    Output: base64-encoded string
    """
    img = Image.fromarray(rgb_array.astype("uint8"), "RGB")
    buffer = io.BytesIO()
    img.save(buffer, format="JPEG", quality=80)
    jpg_bytes = buffer.getvalue()
    buffer.close()
    jpg_string = base64.b64encode(jpg_bytes).decode("utf-8")
    return jpg_string


def jpg_string_to_rgb(jpg_string):
    """
    Convert JPG-encoded base64 string back to RGB array.
    Input: base64-encoded string
    Output: numpy array of shape (height, width, 3) with values 0-255
    """
    jpg_bytes = base64.b64decode(jpg_string)
    buffer = io.BytesIO(jpg_bytes)
    img = Image.open(buffer)
    rgb_array = np.array(img)
    buffer.close()
    return rgb_array


def parse_action(action_string):
    # The text of type() may hold parentheses and newlines: it ends at the last ")".
    match = re.match(r"(type)\((.*)\)", action_string, re.DOTALL) or re.match(
        r"(\w+)\((.*?)\)", action_string
    )
    if not match:
        return None, None
    function_name = match.group(1)
    args_string = match.group(2)
    if not args_string:
        return function_name, []
    if function_name in ("type", "key"):
        return function_name, [args_string]  # one literal string, not a list
    args = []
    for arg in re.split(r",\s*", args_string):
        try:
            args.append(int(arg))
        except ValueError:
            args.append(arg)
    return function_name, args


def check_type(inputs, types):
    if len(inputs) != len(types):
        return False
    for i, t in zip(inputs, types):
        if not isinstance(i, t):
            return False
    return True


def are_coordinates(args, count):
    """Whether ``args`` are ``count`` integers on the model's 0 to 1000 screen scale."""
    return check_type(args, [int] * count) and all(0 <= arg <= 1000 for arg in args)


class CBEnvWorkerClient:
    """HTTP client for CUA-Bench worker servers.

    This client manages communication with the worker server, image processing,
    observation history tracking, and action normalization.

    Args:
        env_config: Configuration dict with keys:
            - server_url: URL of the worker server
            - task_configs: List of task configs, each with env_path, task_index, split
            - img_w: Image width (default: 1920)
            - img_h: Image height (default: 1080)
            - max_step: Maximum steps per episode (default: 50)
            - max_hist: Screenshots kept in the observation. Older ones are dropped
              together with the action that followed them
            - timeout: Environment timeout in seconds (default: 300)
            - token: Bearer token of the worker (default: OSGYM_WORKER_TOKEN, or the
              token file of a worker on this machine)
            - connect_timeout: Seconds to wait for a connection (default: 10)
            - request_timeout: Seconds to wait for an answer (default: 600)
            - max_retries: Retries after the first attempt (default: 5)
            - retry_delay: Seconds before the first retry, doubled each time up to
              30 seconds (default: 0.5)
    """

    vision_start_token = "<|vision_start|>"
    vision_end_token = "<|vision_end|>"
    think_start_token = "<|think_start|>"
    think_end_token = "<|think_end|>"
    action_start_token = "<|action_start|>"
    action_end_token = "<|action_end|>"
    valid_fn_names = [
        "click",
        "left_double",
        "right_single",
        "drag",
        "hotkey",
        "key",
        "type",
        "scroll",
        "wait",
        "call_user",
        "done",
    ]
    vlm_img_w = 1260
    vlm_img_h = 700
    dynamic_img_size = True

    def __init__(self, env_config):
        self.env_config = env_config
        self.server_url = env_config["server_url"]
        self.max_step = env_config["max_step"]
        self.max_hist = env_config["max_hist"]
        if self.max_hist < 1:
            raise ValueError("max_hist must be at least 1: the observation needs a screenshot")
        self.task_configs: List[Dict[str, Any]] = env_config["task_configs"]
        self.img_h = env_config.get("img_h", 1080)
        self.img_w = env_config.get("img_w", 1920)
        self.timeout = env_config["timeout"]
        self.token: Optional[str] = env_config.get("token")
        self.connect_timeout = env_config.get("connect_timeout", 10.0)
        self.request_timeout = env_config.get("request_timeout", 600.0)
        self.max_retries = env_config.get("max_retries", 5)
        self.retry_delay = env_config.get("retry_delay", 0.5)
        self.env_id = None
        self.uid = None
        self.step_count = 0
        self.done = False
        self.prompt = None

    def _post(self, path, payload):
        """POST once and return the decoded JSON answer, or raise RequestException."""
        # Looked up each time: a restarted worker has a new token.
        token = self.token or find_token(self.server_url)
        # A proxy would see the token, and its own loopback is not this machine's.
        local = is_loopback(urlsplit(self.server_url).hostname or "")
        response = requests.post(
            f"{self.server_url}{path}",
            json=payload,
            auth=_BearerAuth(token) if token else None,
            timeout=(self.connect_timeout, self.request_timeout),
            # A redirect would send the request a second time.
            allow_redirects=False,
            proxies=NO_PROXY if local else None,
        )
        response.raise_for_status()
        return response.json()

    def _wait_before_retry(self, attempt):
        delay = min(self.retry_delay * 2**attempt, MAX_RETRY_DELAY)
        time.sleep(delay * random.uniform(0.5, 1.0))

    def _refused(self, error):
        detail = getattr(error.response, "text", "")
        return WorkerRequestError(f"Worker {self.server_url} refused the request: {error} {detail}")

    def reset(self):
        """Start a new episode, retrying a bounded number of times.

        A reset starts from scratch on the server, so repeating one is safe. Raises
        WorkerRequestError when the worker refuses the request or keeps failing.
        """
        if not self.task_configs:
            raise ValueError("No task configs available")
        for attempt in range(self.max_retries + 1):
            try:
                return self.reset_attempt()
            except requests.RequestException as e:
                if _is_refusal(_status_code(e)):
                    raise self._refused(e) from e
                logger.warning(
                    "Reset on %s failed (attempt %d of %d): %s",
                    self.server_url,
                    attempt + 1,
                    self.max_retries + 1,
                    e,
                )
                if attempt == self.max_retries:
                    raise WorkerRequestError(
                        f"Reset on {self.server_url} failed {attempt + 1} times: {e}"
                    ) from e
            self._wait_before_retry(attempt)

    def reset_attempt(self):
        # Select a random task config
        task_config = random.choice(self.task_configs)
        env_path = task_config["env_path"]
        task_index = task_config.get("task_index", 0)
        split = task_config.get("split", "train")
        logger.debug("Resetting to %s, task_index %s, split %s", env_path, task_index, split)

        reset_data = self._post(
            "/reset",
            {
                "env_path": env_path,
                "task_index": task_index,
                "split": split,
                "timeout": self.timeout,
            },
        )
        jpg_string = reset_data["screenshot"]
        instruction = reset_data["instruction"]
        self.env_id = reset_data["env_id"]
        logger.debug("Reset done, env %s", self.env_id)

        jpg_string = self.check_and_resize_image(jpg_string)
        self.prompt = {
            "instruction": instruction,
            "steps": [f"{self.vision_start_token}{jpg_string}{self.vision_end_token}"],
        }
        self.uid = str(uuid.uuid4())
        self.step_count = 0
        self.done = False

        obs = self.prompt_to_input_obs(self.prompt)
        ret = {"obs": obs, "done": False, "is_init": True}
        meta_info = {"uid": self.uid}
        return ret, meta_info

    def prompt_to_input_obs(self, prompt):
        obs = prompt["instruction"]
        for s in prompt["steps"]:
            obs = obs + s
        return obs

    def check_and_fix_action(self, action_str):
        """Parse action string and return (normalized_str, Action object for server)."""
        fn_name, args = parse_action(action_str)
        default_action = WaitAction(seconds=1.0)

        if fn_name is None or fn_name not in self.valid_fn_names:
            return "wait()", default_action

        if fn_name == "click":
            if not are_coordinates(args, 2):
                return "wait()", default_action
            x = int(args[0] / 1000.0 * self.img_w)
            y = int(args[1] / 1000.0 * self.img_h)
            return f"click({args[0]},{args[1]})", ClickAction(x=x, y=y)

        elif fn_name == "left_double":
            if not are_coordinates(args, 2):
                return "wait()", default_action
            x = int(args[0] / 1000.0 * self.img_w)
            y = int(args[1] / 1000.0 * self.img_h)
            return f"left_double({args[0]},{args[1]})", DoubleClickAction(x=x, y=y)

        elif fn_name == "right_single":
            if not are_coordinates(args, 2):
                return "wait()", default_action
            x = int(args[0] / 1000.0 * self.img_w)
            y = int(args[1] / 1000.0 * self.img_h)
            return f"right_single({args[0]},{args[1]})", RightClickAction(x=x, y=y)

        elif fn_name == "drag":
            if not are_coordinates(args, 4):
                return "wait()", default_action
            x1 = int(args[0] / 1000.0 * self.img_w)
            y1 = int(args[1] / 1000.0 * self.img_h)
            x2 = int(args[2] / 1000.0 * self.img_w)
            y2 = int(args[3] / 1000.0 * self.img_h)
            return f"drag({args[0]},{args[1]},{args[2]},{args[3]})", DragAction(
                from_x=x1, from_y=y1, to_x=x2, to_y=y2
            )

        elif fn_name == "hotkey":
            keys = [str(arg) for arg in args]  # parse_action turns digits into ints
            if not keys or not all(keys):
                return "wait()", default_action
            return f"hotkey({','.join(keys)})", HotkeyAction(keys=keys)

        elif fn_name == "key":
            if not check_type(args, [str]):
                return "wait()", default_action
            return f"key({args[0]})", KeyAction(key=args[0])

        elif fn_name == "type":
            if not check_type(args, [str]):
                return "wait()", default_action
            return f"type({args[0]})", TypeAction(text=args[0])

        elif fn_name == "scroll":
            if len(args) != 3 or not are_coordinates(args[:2], 2):
                return "wait()", default_action
            direction = args[2]
            if direction not in ["up", "down"]:
                return "wait()", default_action
            x = int(args[0] / 1000.0 * self.img_w)
            y = int(args[1] / 1000.0 * self.img_h)
            return f"scroll({args[0]},{args[1]},{args[2]})", ScrollAction(
                direction=direction, amount=100, x=x, y=y
            )

        elif fn_name == "wait":
            if len(args) != 0:
                return "wait()", default_action
            return "wait()", WaitAction(seconds=1.0)

        elif fn_name == "call_user":
            # Treat call_user as wait since there's no equivalent
            if len(args) != 0:
                return "wait()", default_action
            return "call_user()", WaitAction(seconds=1.0)

        elif fn_name == "done":
            if len(args) != 0:
                return "wait()", default_action
            return "done()", DoneAction()

        else:
            raise ValueError(f"Unexpected action: {fn_name}")

    def reward_shaping(self, reward):
        return reward

    def check_and_resize_image(self, jpg_string):
        img = jpg_string_to_pillow(jpg_string)
        w, h = img.size
        if self.dynamic_img_size:
            self.img_w = w
            self.img_h = h
        assert w == self.img_w and h == self.img_h
        img_rs = img.resize((self.vlm_img_w, self.vlm_img_h))
        jpg_string_rs = pillow_to_jpg_string(img_rs)
        return jpg_string_rs

    def step(self, action):
        """Run one step.

        If the server no longer has the env (404: its timeout passed or the worker
        restarted), this starts a new episode and returns its first observation
        (``is_init`` is True).

        If the outcome of the step is unknown, or the grader failed, the episode ends
        without a valid reward: ``done`` is True, ``reward`` is None and ``error`` says
        why. Drop such an episode, never train on it. In all other answers ``error`` is
        None.

        Raises WorkerRequestError when the worker refuses the request.
        """
        assert not self.done
        assert isinstance(action, str)
        action_clean, action_obj = self.parse_response(action)
        prev_obs = self.prompt_to_input_obs(self.prompt)

        try:
            jpg_string, reward, done, error = self._send_step(action_obj)
        except requests.RequestException as e:
            status = _status_code(e)
            if status == 404:
                logger.info("Env %s was released by the server, starting a new one", self.env_id)
                return self.reset()
            if _is_refusal(status):
                raise self._refused(e) from e
            jpg_string, reward, done, error = None, None, True, f"step failed: {e}"
        except (KeyError, TypeError, ValueError, OSError) as e:
            jpg_string, reward, done, error = None, None, True, f"invalid step answer: {e!r}"

        if error is not None:
            logger.warning("Episode %s has no valid outcome: %s", self.uid, error)

        self.done = done
        self.step_count += 1
        if jpg_string is not None:
            self.prompt["steps"] += [
                action_clean,
                f"{self.vision_start_token}{jpg_string}{self.vision_end_token}",
            ]
            # Steps alternate screenshot, action, screenshot, ...
            del self.prompt["steps"][: -(2 * self.max_hist - 1)]

        ret = {
            "prev_obs": prev_obs,
            "action": action_clean,
            "obs": self.prompt_to_input_obs(self.prompt),
            "reward": None if error is not None else self.reward_shaping(reward),
            "done": done,
            "is_init": False,
            "error": error,
        }
        return ret, {"uid": self.uid}

    def parse_response(self, response):
        """Return (normalized response, Action object) for a model response."""
        think_pattern = (
            re.escape(self.think_start_token) + r"(.*?)" + re.escape(self.think_end_token)
        )
        action_pattern = (
            re.escape(self.action_start_token) + r"(.*?)" + re.escape(self.action_end_token)
        )
        think_match = re.search(think_pattern, response, re.DOTALL)
        action_match = re.search(action_pattern, response, re.DOTALL)
        think_str = think_match.group(1).strip() if think_match else ""
        action_str = action_match.group(1).strip() if action_match else ""

        action_str, action_obj = self.check_and_fix_action(action_str)
        if self.step_count >= self.max_step:
            logger.debug("Max steps reached on env %s, forcing done()", self.env_id)
            action_str, action_obj = "done()", DoneAction()

        action_clean = (
            f"{self.think_start_token}{think_str}{self.think_end_token}"
            + f"{self.action_start_token}{action_str}{self.action_end_token}"
        )
        return action_clean, action_obj

    def _send_step(self, action_obj):
        """Send the step and return (screenshot, reward, done, grader error).

        A step clicks and types, so it is sent again only when the connection was never
        made. After any other failure it may have run already.
        """
        payload = {"action": action_to_dict(action_obj), "env_id": self.env_id}
        for attempt in range(self.max_retries + 1):
            try:
                data = self._post("/step", payload)
                break
            except requests.RequestException as e:
                if not _was_not_sent(e) or attempt == self.max_retries:
                    raise
                logger.warning("Cannot connect to %s, retrying: %s", self.server_url, e)
            self._wait_before_retry(attempt)

        done = data["done"]
        reward = data["reward"]
        grader_error = data.get("grader_error")
        if not isinstance(done, bool) or (isinstance(action_obj, DoneAction) and not done):
            raise ValueError(f"unexpected done flag {done!r}")
        if grader_error is not None:
            return (
                self.check_and_resize_image(data["screenshot"]),
                None,
                True,
                f"grader failed: {grader_error}",
            )
        if not isinstance(reward, (int, float)):
            raise ValueError(f"unexpected reward {reward!r}")
        return self.check_and_resize_image(data["screenshot"]), reward, done, None

    def render(self):
        """
        Renders the current state in self.prompt as a sequence of text-image pairs into a single image
        Returns:
            PIL.Image: Combined image showing the instruction and interaction history
        """
        import re

        from PIL import Image, ImageDraw, ImageFont

        # Constants for rendering
        PADDING = 20
        TEXT_HEIGHT = 100
        FONT_SIZE = 20
        CLICK_RADIUS = 5
        CLICK_COLOR = "red"
        try:
            font = ImageFont.truetype("DejaVuSans.ttf", FONT_SIZE)
        except Exception:
            font = ImageFont.load_default()

        # First calculate total height needed
        total_height = PADDING
        total_height += TEXT_HEIGHT  # Initial instruction

        for step in self.prompt["steps"]:
            if self.vision_start_token in step:
                # Image height + padding
                total_height += self.vlm_img_h + PADDING
            else:
                # Text height + padding
                total_height += TEXT_HEIGHT + PADDING

        # Create blank image
        combined_img = Image.new("RGB", (self.vlm_img_w + 2 * PADDING, total_height), "white")
        draw = ImageDraw.Draw(combined_img)

        # Start drawing from top
        y_offset = PADDING

        # Draw instruction
        draw.text((PADDING, y_offset), self.prompt["instruction"], font=font, fill="black")
        y_offset += TEXT_HEIGHT + PADDING

        # Draw each step
        steps = self.prompt["steps"]
        for i, step in enumerate(steps):
            if self.vision_start_token in step:
                # Extract and paste image
                img_str = step[len(self.vision_start_token) : -len(self.vision_end_token)]
                img = jpg_string_to_pillow(img_str)
                combined_img.paste(img, (PADDING, y_offset))

                # Mark the click that led to this image
                if i > 0:
                    prev_step = steps[i - 1]
                    if "<|action_start|>" in prev_step and "<|action_end|>" in prev_step:
                        action = prev_step.split("<|action_start|>")[1].split("<|action_end|>")[0]
                        # Look for click(x,y) pattern
                        click_match = re.search(r"click\((\d+),(\d+)\)", action)
                        if click_match:
                            # Get normalized coordinates
                            norm_x, norm_y = map(int, click_match.groups())
                            # Denormalize coordinates (assuming coordinates are normalized to 100)
                            x = int((norm_x / 1000.0) * self.vlm_img_w)
                            y = int((norm_y / 1000.0) * self.vlm_img_h)
                            # Draw click point
                            draw.ellipse(
                                [
                                    PADDING + x - CLICK_RADIUS,
                                    y_offset + y - CLICK_RADIUS,
                                    PADDING + x + CLICK_RADIUS,
                                    y_offset + y + CLICK_RADIUS,
                                ],
                                fill=CLICK_COLOR,
                            )

                y_offset += self.vlm_img_h + PADDING
            else:
                # Draw text (action/thought)
                draw.text((PADDING, y_offset), step, font=font, fill="black")
                y_offset += TEXT_HEIGHT + PADDING

        return combined_img

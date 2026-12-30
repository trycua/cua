"""FastAPI server wrapping cua_bench Environment instances.

This server provides a REST API for managing a pool of Environment instances,
enabling parallel environment execution for RL training.

Usage:
    python -m cua_bench_rl.workers.worker_server --port 8001 --task-root ./tasks

Every endpoint except /health needs ``Authorization: Bearer <token>``. The token is
random unless set, and CBEnvWorkerClient on the same machine finds it by itself.
Requests from web pages (any request with an ``Origin`` header) are refused.

Environment Variables:
    OSGYM_WORKER_TOKEN: Bearer token (default: random, stored in the runtime directory)
    OSGYM_TASK_ROOTS: Folders /reset may load tasks from, separated like PATH
        (default: the working directory)
    OSGYM_ALLOWED_HOSTS: Comma-separated Host names accepted besides loopback
    OSGYM_ALLOWED_IPS: Comma-separated list of allowed IP addresses (default: 127.0.0.1)
    OSGYM_RUNTIME_DIR: Where token files are kept (default: ~/.cua-bench-rl/workers)
"""

import argparse
import asyncio
import base64
import concurrent.futures
import logging
import os
import secrets
import threading
import time
from contextlib import asynccontextmanager, contextmanager
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Dict, List, Optional

# Import cua_bench components
from cua_bench import make
from cua_bench.runner.episode import reward_of
from cua_bench.types import (
    Action,
    ClickAction,
    DoneAction,
    DoubleClickAction,
    DragAction,
    HotkeyAction,
    KeyAction,
    MiddleClickAction,
    MoveToAction,
    RightClickAction,
    ScrollAction,
    TypeAction,
    WaitAction,
)
from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse
from pydantic import BaseModel

from . import worker_security as security

logger = logging.getLogger(__name__)

# Maximum number of environments per server
MAX_ENVS = 2

# Default timeout for inactive environments (seconds)
DEFAULT_TIMEOUT = 300
# A request that runs this long is considered hung, and no longer keeps its env alive
HUNG_REQUEST_TIMEOUT = 3600


@dataclass
class EnvState:
    """State of an environment instance."""

    env: Any  # Environment instance
    env_path: str
    task_index: int
    split: str
    timeout: int
    last_accessed: float
    instruction: str = ""
    in_use: int = 0  # Requests running on the env: it is not idle meanwhile


# Global state
env_lock = threading.Lock()
# Ids are random and never reused, also across restarts: a request for an env that was
# released gets a 404, and never reaches the env of a later episode.
active_envs: list[int] = []
env_map: dict[int, EnvState] = {}

# Event loop the envs were created on, recorded by /reset. The timeout checker thread
# has no running loop, so it schedules env.close() here.
_server_loop: Optional[asyncio.AbstractEventLoop] = None
# Pending close() calls, kept referenced until they finish.
_pending_closes: set = set()

# Serializes /reset: it releases every env, so an overlapping one (a client retrying
# after a timeout) must wait until the first has stored its env, or that env leaks.
_reset_lock = asyncio.Lock()


@asynccontextmanager
async def _lifespan(app: FastAPI):
    """Publish the token to local clients while the server runs; close the envs after."""
    token = os.environ.get(security.TOKEN_ENV)
    port = os.environ.get(security.PORT_ENV)
    if token and port:
        path = security.store_token(int(port), token)
        logger.info("Worker token stored in %s", path)
    try:
        yield
    finally:
        if token and port:
            security.remove_token(int(port), token)
        await _close_all_envs()


# FastAPI app. No CORS middleware: browsers must not be able to read any response.
app = FastAPI(title="CUA-Bench Worker Server", version="0.1.0", lifespan=_lifespan)


# --- Access Control Middleware ---
def _deny_reason(request: Request) -> Optional[tuple[int, str]]:
    """Return the (status, detail) to refuse ``request`` with, or None to serve it."""
    hosts = request.headers.getlist("host")
    allowed_hosts = security.split_list(os.environ.get(security.ALLOWED_HOSTS_ENV, ""))
    if len(hosts) != 1 or not security.is_allowed_host(hosts[0], allowed_hosts):
        return 403, "Access denied: Host header not allowed"

    if "origin" in request.headers:
        return 403, "Access denied: requests from web pages are not allowed"

    # An empty list allows no other machine, like an unset one.
    allowed_ips = security.split_list(os.environ.get(security.ALLOWED_IPS_ENV, "")) or ["127.0.0.1"]
    client_ip = security.canonical_ip(request.client.host if request.client else "unknown")
    if client_ip not in map(security.canonical_ip, allowed_ips):
        return 403, f"Access denied: IP {client_ip} not in allowed list"

    # The raw path, not request.url.path, which is rebuilt from the Host header.
    if request.scope["path"] != "/health" and not security.is_authorized(
        request.headers.get("authorization"), os.environ.get(security.TOKEN_ENV)
    ):
        return 401, "Missing or invalid worker token"
    return None


@app.middleware("http")
async def access_control_middleware(request: Request, call_next):
    """Refuse requests that do not come from the worker's owner."""
    denied = _deny_reason(request)
    if denied is not None:
        status, detail = denied
        headers = {"WWW-Authenticate": "Bearer"} if status == 401 else None
        return JSONResponse({"detail": detail}, status_code=status, headers=headers)
    return await call_next(request)


# --- Request/Response Models ---
class ResetRequest(BaseModel):
    """Request body for /reset endpoint."""

    env_path: str
    task_index: int = 0
    split: str = "train"
    timeout: int = DEFAULT_TIMEOUT


class StepRequest(BaseModel):
    """Request body for /step endpoint."""

    action: Dict[str, Any]  # Serialized Action
    env_id: int


class ShutdownRequest(BaseModel):
    """Request body for /shutdown endpoint."""

    env_id: Optional[int] = None  # If None, shut down all envs


class ResetResponse(BaseModel):
    """Response body for /reset endpoint."""

    screenshot: str  # Base64-encoded screenshot
    instruction: str
    env_id: int


class StepResponse(BaseModel):
    """Response body for /step endpoint."""

    screenshot: str  # Base64-encoded screenshot
    reward: Optional[float]  # None when the grader failed: there is no valid reward
    done: bool
    grader_error: Optional[str] = None


class ScreenshotResponse(BaseModel):
    """Response body for /screenshot endpoint."""

    screenshot: str  # Base64-encoded screenshot
    env_id: int


class HealthResponse(BaseModel):
    """Response body for /health endpoint."""

    status: str
    available_envs: int
    active_envs: int
    max_envs: int
    pid: int


# --- Helper Functions ---
def _get_available_env(timeout: int) -> int:
    """Take an environment slot and return the new id of its environment."""
    with env_lock:
        if len(active_envs) >= MAX_ENVS:
            raise HTTPException(
                status_code=503,
                detail=f"No available environments. Max capacity: {MAX_ENVS}",
            )
        env_id = secrets.randbits(53)  # exact in JSON clients that use doubles
        active_envs.append(env_id)
        return env_id


def _release_env(env_id_or_all: int | str, expired_at: Optional[float] = None) -> None:
    """Release an environment back to the pool.

    With ``expired_at``, a single env is released only if it is still past its timeout
    at that time, so an env used again after the timeout checker's sweep is kept.
    """
    with env_lock:
        if env_id_or_all == "all":
            # Release all active envs
            for eid in list(active_envs):
                if eid in env_map:
                    state = env_map.pop(eid)
                    _close_env_soon(state.env)
                active_envs.remove(eid)
        else:
            env_id = int(env_id_or_all)
            if env_id in active_envs:
                if expired_at is not None:
                    state = env_map.get(env_id)
                    if state is None or not _is_expired(state, expired_at):
                        return
                if env_id in env_map:
                    state = env_map.pop(env_id)
                    _close_env_soon(state.env)
                active_envs.remove(env_id)


def _close_env_soon(env: Any) -> None:
    """Schedule env.close() on the event loop, from the loop or from another thread."""
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        # Called from the timeout checker thread: hand the close to the server loop.
        loop = _server_loop
        if loop is None or loop.is_closed():
            return
        coro = _close_env_async(env)
        try:
            future = asyncio.run_coroutine_threadsafe(coro, loop)
        except RuntimeError:
            # The loop closed after the check above: the server is shutting down.
            coro.close()
            return
    else:
        future = asyncio.create_task(_close_env_async(env))
    _pending_closes.add(future)
    future.add_done_callback(_pending_closes.discard)


async def _close_all_envs() -> None:
    """Close every env, and wait: a sandbox outlives a server that exits first."""
    _release_env("all")
    pending = [
        asyncio.wrap_future(close) if isinstance(close, concurrent.futures.Future) else close
        for close in list(_pending_closes)
    ]
    await asyncio.gather(*pending, return_exceptions=True)


async def _close_env_async(env: Any) -> None:
    """Close an environment asynchronously."""
    try:
        await env.close()
    except Exception:
        logger.exception("Closing an environment failed; its sandbox may still be running")


def _is_expired(state: EnvState, now: float) -> bool:
    limit = max(state.timeout, HUNG_REQUEST_TIMEOUT) if state.in_use else state.timeout
    return now - state.last_accessed > limit


@contextmanager
def _use_env(env_id: int):
    """Yield an environment by ID, and keep the timeout checker off it meanwhile."""
    with env_lock:
        if env_id not in env_map:
            raise HTTPException(
                status_code=404,
                detail=f"Environment {env_id} not found",
            )
        state = env_map[env_id]
        state.in_use += 1
        state.last_accessed = time.time()
    try:
        yield state
    finally:
        with env_lock:
            state.in_use -= 1
            state.last_accessed = time.time()


def deserialize_action(action_dict: Dict[str, Any]) -> Action:
    """Deserialize an action from a dictionary.

    Supports two formats:
    1. {"type": "ClickAction", "x": 100, "y": 200}
    2. {"action_type": "click", "x": 100, "y": 200}
    """
    action_type = action_dict.get("type") or action_dict.get("action_type", "")

    # Normalize action type
    action_type_lower = action_type.lower().replace("_", "").replace("action", "")

    if action_type_lower == "click" or action_type == "ClickAction":
        return ClickAction(x=int(action_dict["x"]), y=int(action_dict["y"]))
    elif action_type_lower == "rightclick" or action_type == "RightClickAction":
        return RightClickAction(x=int(action_dict["x"]), y=int(action_dict["y"]))
    elif action_type_lower == "doubleclick" or action_type == "DoubleClickAction":
        return DoubleClickAction(x=int(action_dict["x"]), y=int(action_dict["y"]))
    elif action_type_lower == "middleclick" or action_type == "MiddleClickAction":
        return MiddleClickAction(x=int(action_dict["x"]), y=int(action_dict["y"]))
    elif action_type_lower == "drag" or action_type == "DragAction":
        return DragAction(
            from_x=int(action_dict["from_x"]),
            from_y=int(action_dict["from_y"]),
            to_x=int(action_dict["to_x"]),
            to_y=int(action_dict["to_y"]),
            duration=float(action_dict.get("duration", 1.0)),
        )
    elif action_type_lower == "moveto" or action_type == "MoveToAction":
        return MoveToAction(
            x=int(action_dict["x"]),
            y=int(action_dict["y"]),
            duration=float(action_dict.get("duration", 0.0)),
        )
    elif action_type_lower == "scroll" or action_type == "ScrollAction":
        return ScrollAction(
            direction=action_dict.get("direction", "up"),
            amount=int(action_dict.get("amount", 100)),
            x=None if action_dict.get("x") is None else int(action_dict["x"]),
            y=None if action_dict.get("y") is None else int(action_dict["y"]),
        )
    elif action_type_lower == "type" or action_type == "TypeAction":
        return TypeAction(text=str(action_dict["text"]))
    elif action_type_lower == "key" or action_type == "KeyAction":
        return KeyAction(key=str(action_dict["key"]))
    elif action_type_lower == "hotkey" or action_type == "HotkeyAction":
        return HotkeyAction(keys=list(action_dict["keys"]))
    elif action_type_lower == "wait" or action_type == "WaitAction":
        return WaitAction(seconds=float(action_dict.get("seconds", 1.0)))
    elif action_type_lower == "done" or action_type == "DoneAction":
        return DoneAction()
    else:
        raise ValueError(f"Unknown action type: {action_type}")


def serialize_action(action: Action) -> Dict[str, Any]:
    """Serialize an action to a dictionary."""
    result = asdict(action)
    result["type"] = type(action).__name__
    return result


def parse_reward(result: Any) -> float:
    """The reward `cb run` gives a grader result; raises if there is none."""
    reward = reward_of(result)
    if reward is None:
        raise ValueError(f"The grader returned no reward: {result!r}")
    return reward


# --- Timeout Management ---
def _timeout_checker():
    """Background thread that releases inactive environments."""
    while True:
        time.sleep(30)  # Check every 30 seconds
        current_time = time.time()

        # Collect timed-out envs under the lock and release them after dropping it:
        # _release_env takes env_lock itself, and env_lock is not reentrant.
        with env_lock:
            expired = [
                env_id
                for env_id in active_envs
                if env_id in env_map and _is_expired(env_map[env_id], current_time)
            ]
        for env_id in expired:
            _release_env(env_id, expired_at=current_time)


# Start timeout checker thread
_timeout_thread = threading.Thread(target=_timeout_checker, daemon=True)
_timeout_thread.start()


# --- API Endpoints ---
@app.post("/reset", response_model=ResetResponse)
async def reset(request: ResetRequest):
    """Reset environment to a task.

    This endpoint:
    1. Checks that the task is inside the allowed task roots
    2. Releases all active environments
    3. Gets an available environment slot from the pool
    4. Creates/resets the environment to the specified task
    5. Returns the initial screenshot and task instruction
    """
    try:
        task_dir = security.resolve_task_dir(request.env_path, security.task_roots_from_env())
    except security.TaskPathError as e:
        raise HTTPException(status_code=403, detail=str(e))
    if not (task_dir / "main.py").is_file():
        raise HTTPException(status_code=400, detail=f"No main.py in task {request.env_path}")

    async with _reset_lock:
        return await _reset_env(request, task_dir)


async def _reset_env(request: ResetRequest, task_dir: Path) -> ResetResponse:
    global _server_loop
    _server_loop = asyncio.get_running_loop()

    # Release all active envs first (as per incus pattern)
    _release_env("all")

    # Get available env from pool
    env_id = _get_available_env(request.timeout)

    env = None
    try:
        # Create environment
        env = make(str(task_dir), split=request.split)

        # Reset to task
        screenshot, task_cfg = await env.reset(task_id=request.task_index)

        # Get instruction from task config
        instruction = ""
        if hasattr(task_cfg, "description"):
            instruction = task_cfg.description
        elif isinstance(task_cfg, dict) and "description" in task_cfg:
            instruction = task_cfg["description"]

        # Store environment state, unless a shutdown released the slot meanwhile:
        # nothing would ever close an env stored without its slot.
        with env_lock:
            if env_id not in active_envs:
                raise HTTPException(
                    status_code=503,
                    detail=f"Environment {env_id} was shut down during its reset",
                )
            env_map[env_id] = EnvState(
                env=env,
                env_path=request.env_path,
                task_index=request.task_index,
                split=request.split,
                timeout=request.timeout,
                last_accessed=time.time(),
                instruction=instruction,
            )

        # Encode screenshot
        screenshot_b64 = base64.b64encode(screenshot).decode("utf-8")

        return ResetResponse(
            screenshot=screenshot_b64,
            instruction=instruction,
            env_id=env_id,
        )

    except Exception as e:
        # Release the slot; an env that was never stored in env_map is closed here.
        with env_lock:
            stored = env_id in env_map
        _release_env(env_id)
        if env is not None and not stored:
            _close_env_soon(env)
        if isinstance(e, HTTPException):
            raise
        raise HTTPException(status_code=500, detail=str(e))


@app.post("/step", response_model=StepResponse)
async def step(request: StepRequest):
    """Execute an action in the environment.

    Returns the resulting screenshot, reward (if done), and done flag. If the grader
    fails, ``reward`` is None and ``grader_error`` says why: a broken grader says
    nothing about the model, so it must not look like a reward of 0.
    """
    with _use_env(request.env_id) as state:
        return await _step_env(request, state)


async def _step_env(request: StepRequest, state: EnvState) -> StepResponse:
    try:
        # Deserialize action
        action = deserialize_action(request.action)

        # Execute action
        screenshot = await state.env.step(action)

        # Check if done
        done = isinstance(action, DoneAction)
        reward: Optional[float] = 0.0
        grader_error = None

        if done:
            # Run evaluation
            try:
                reward = parse_reward(await state.env.evaluate())
            except Exception as e:
                logger.exception("Grader failed for task %s", state.env_path)
                reward = None
                grader_error = f"{type(e).__name__}: {e}"

            # Release environment
            _release_env(request.env_id)

        # Encode screenshot
        screenshot_b64 = base64.b64encode(screenshot).decode("utf-8")

        return StepResponse(
            screenshot=screenshot_b64,
            reward=reward,
            done=done,
            grader_error=grader_error,
        )

    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@app.get("/screenshot", response_model=ScreenshotResponse)
async def get_screenshot(env_id: int):
    """Get the current screenshot from an environment."""
    with _use_env(env_id) as state:
        return await _screenshot_env(env_id, state)


async def _screenshot_env(env_id: int, state: EnvState) -> ScreenshotResponse:
    try:
        if state.env.session is None:
            raise HTTPException(status_code=500, detail="No active session")

        screenshot = await state.env.session.screenshot()
        screenshot_b64 = base64.b64encode(screenshot).decode("utf-8")

        return ScreenshotResponse(
            screenshot=screenshot_b64,
            env_id=env_id,
        )

    except Exception as e:
        raise HTTPException(status_code=500, detail=str(e))


@app.post("/shutdown")
async def shutdown(request: ShutdownRequest):
    """Shut down environments.

    If env_id is specified, shuts down that specific environment.
    If env_id is None, shuts down all environments.
    """
    if request.env_id is not None:
        _release_env(request.env_id)
        return {"status": "ok", "message": f"Environment {request.env_id} shut down"}
    else:
        _release_env("all")
        return {"status": "ok", "message": "All environments shut down"}


@app.get("/health", response_model=HealthResponse)
async def health():
    """Health check endpoint."""
    with env_lock:
        return HealthResponse(
            status="ok",
            available_envs=MAX_ENVS - len(active_envs),
            active_envs=len(active_envs),
            max_envs=MAX_ENVS,
            pid=os.getpid(),
        )


# --- CLI Entry Point ---
def main(argv: Optional[List[str]] = None):
    """Run the worker server."""
    parser = argparse.ArgumentParser(description="CUA-Bench Worker Server")
    parser.add_argument("--host", default="127.0.0.1", help="Host to bind to")
    parser.add_argument("--port", type=int, default=8001, help="Port to bind to")
    parser.add_argument("--reload", action="store_true", help="Enable auto-reload")
    parser.add_argument(
        "--allow-remote",
        action="store_true",
        help="Allow a --host other machines can reach (the token is still required)",
    )
    parser.add_argument(
        "--allowed-host",
        action="append",
        default=[],
        help="Host name clients may use besides loopback and --host (repeatable)",
    )
    parser.add_argument(
        "--task-root",
        action="append",
        default=[],
        help="Folder /reset may load tasks from (repeatable; default: working directory)",
    )
    parser.add_argument(
        "--token-file",
        type=Path,
        help=f"File holding the bearer token (default: ${security.TOKEN_ENV}, or random)",
    )
    args = parser.parse_args(argv)

    try:
        security.check_bind_host(args.host, args.allow_remote)
        if args.token_file is not None:
            token = args.token_file.read_text().strip()
        else:
            token = os.environ.get(security.TOKEN_ENV) or security.generate_token()
        security.check_token_strength(token)
        if args.task_root:
            roots = security.resolve_task_roots(args.task_root)
        else:
            roots = security.task_roots_from_env()
    except (OSError, ValueError) as e:
        parser.error(str(e))

    allowed_hosts = security.split_list(os.environ.get(security.ALLOWED_HOSTS_ENV, ""))
    allowed_hosts += args.allowed_host
    if not security.is_wildcard(args.host):
        allowed_hosts.append(args.host)

    # uvicorn imports the app afresh (again on every reload), so the settings travel
    # through the environment. The roots are resolved now, so a task that changes the
    # working directory cannot move them.
    os.environ[security.TOKEN_ENV] = token
    os.environ[security.PORT_ENV] = str(args.port)
    os.environ[security.ALLOWED_HOSTS_ENV] = ",".join(allowed_hosts)
    os.environ[security.TASK_ROOTS_ENV] = os.pathsep.join(str(root) for root in roots)

    import uvicorn

    app_path = "cua_bench_rl.workers.worker_server:app"
    if args.reload:
        uvicorn.run(app_path, host=args.host, port=args.port, reload=True)
        return
    # Bind before the app starts: if the port is taken this exits here, before the app
    # could overwrite the token file of the worker that holds the port.
    config = uvicorn.Config(app_path, host=args.host, port=args.port)
    sock = config.bind_socket()
    os.environ[security.PORT_ENV] = str(sock.getsockname()[1])
    uvicorn.Server(config).run(sockets=[sock])


if __name__ == "__main__":
    main()

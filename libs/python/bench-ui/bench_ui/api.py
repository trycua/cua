import json
import os
import secrets
import subprocess
import sys
import tempfile
import threading
import time
from http.client import HTTPException
from typing import Any, Dict, List, Optional
from urllib import request
from urllib.error import HTTPError, URLError

from . import _session
from ._session import Session

# Control calls stay on this host: a proxy from the environment must not see the token.
_opener = request.build_opener(request.ProxyHandler({}))

# How long a window may take to start, in seconds
_LAUNCH_TIMEOUT = 60.0

_CHILD = os.path.join(os.path.dirname(os.path.abspath(__file__)), "child.py")


def _read_startup_info(proc: subprocess.Popen) -> Dict[str, Any]:
    """The line with the pid and port that the child prints once its window is open.

    Its output can start with warnings of the GUI toolkit. ``RuntimeError``,
    with that output, when the child ends or the time is up before the line.
    What it prints later is read and dropped: a window whose pipe is full stops.
    The child is waited for when it ends, or its pid would look alive as a zombie.
    """
    output: List[str] = []
    found: Dict[str, Any] = {}
    decided = threading.Event()

    def read() -> None:
        for line in iter(proc.stdout.readline, ""):
            if decided.is_set():
                continue
            try:
                info = json.loads(line)
            except ValueError:
                info = None
            if isinstance(info, dict) and "port" in info:
                found.update(info)
                decided.set()
            else:
                output.append(line)
        decided.set()
        proc.stdout.close()
        proc.wait()

    threading.Thread(target=read, daemon=True).start()
    in_time = decided.wait(_LAUNCH_TIMEOUT)
    if not found:
        reason = "it ended" if in_time else f"not ready after {_LAUNCH_TIMEOUT:g} s"
        raise RuntimeError(
            f"The bench-ui window did not start ({reason}): {''.join(output)[-2000:]}"
        )
    return found


def _post_json(session: Session, path: str, payload: Dict[str, Any]) -> Dict[str, Any]:
    data = json.dumps(payload).encode("utf-8")
    req = request.Request(
        f"http://127.0.0.1:{session.port}{path}",
        data=data,
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {session.token}",
        },
        method="POST",
    )
    try:
        with _opener.open(req, timeout=5) as resp:
            text = resp.read().decode("utf-8")
            return json.loads(text)
    except HTTPError as e:
        try:
            body = (e.read() or b"").decode("utf-8", errors="ignore")
            return json.loads(body)
        except Exception:
            return {"error": "http_error", "status": getattr(e, "code", None)}
    except URLError as e:
        return {"error": "url_error", "reason": str(e.reason)}
    except (OSError, HTTPException) as e:
        # The window took the request, then hung or closed. urllib only wraps
        # the errors from before that.
        return {"error": "no_answer", "reason": str(e) or type(e).__name__}


def launch_window(
    url: Optional[str] = None,
    *,
    html: Optional[str] = None,
    folder: Optional[str] = None,
    title: str = "Window",
    x: Optional[int] = None,
    y: Optional[int] = None,
    width: int = 600,
    height: int = 400,
    icon: Optional[str] = None,
    use_inner_size: bool = False,
    title_bar_style: str = "default",
) -> int:
    """Create a pywebview window in a child process and return its PID.

    Preferred input is a URL via the positional `url` parameter.
    To load inline HTML instead, pass `html=...`.
    To serve a static folder, pass `folder=...` (path to directory).

    Runs `child.py` with a JSON config passed via a temp file.
    The child prints a single JSON line: {"pid": <pid>, "port": <port>}.
    The port is that of the control server, which only answers requests with the
    token from the config. Port and token are recorded for this user, so later
    control calls like get_element_rect also work from another process.
    """
    if not url and not html and not folder:
        raise ValueError("launch_window requires either a url, html, or folder")

    token = secrets.token_urlsafe(32)
    config = {
        "token": token,
        "url": url,
        "html": html,
        "folder": folder,
        "title": title,
        "x": x,
        "y": y,
        "width": width,
        "height": height,
        "icon": icon,
        "use_inner_size": use_inner_size,
        "title_bar_style": title_bar_style,
    }

    # Fail before a window opens if there is no private place for its record.
    _session.sessions_dir()

    # Created with mode 0600: it holds the token.
    fd, cfg_path = tempfile.mkstemp(suffix=".json")
    try:
        with open(fd, "w", encoding="utf-8") as f:
            json.dump(config, f)

        # By path and with -P: "-m" puts the working directory first on the
        # module path, so a json.py or webview.py in it would run instead.
        proc = subprocess.Popen(
            [sys.executable, "-P", _CHILD, cfg_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
        )
        try:
            info = _read_startup_info(proc)
            pid = int(info["pid"]) if "pid" in info else proc.pid
            _session.save(pid, Session(int(info["port"]), token))
        except BaseException:
            # Nobody learns the pid of this window, so nobody else can close it.
            proc.kill()
            proc.wait()
            raise
        return pid
    finally:
        try:
            os.unlink(cfg_path)
        except Exception:
            pass


def get_element_rect(pid: int, selector: str, *, space: str = "window"):
    """Ask the child process to compute element client rect via injected JS.

    Returns a dict like {"x": float, "y": float, "width": float, "height": float}, or None if no
    element matches within about 3 s. ``space`` is "window" or "screen".
    ``RuntimeError`` when the window could not tell.
    """
    if space not in ("window", "screen"):
        raise ValueError(f'space must be "window" or "screen", not {space!r}')
    session = _session.load(pid)
    last: Dict[str, Any] = {}
    for _ in range(30):  # ~3s total
        last = _post_json(session, "/rect", {"selector": selector, "space": space})
        if last.get("rect") is not None:
            return last["rect"]
        if last.get("error") == "no_answer":
            break
        time.sleep(0.1)
    if "rect" in last:
        return None
    raise RuntimeError(f"Failed to get element rect: {last}")


def execute_javascript(pid: int, javascript: str):
    """Execute arbitrary JavaScript in the window and return its result.

    Retries briefly while the window is still becoming ready. Code that has
    reached the window is never sent again, also not when it failed.
    """
    session = _session.load(pid)
    last: Dict[str, Any] = {}
    for _ in range(30):  # ~3s total
        resp = _post_json(session, "/eval", {"javascript": javascript})
        last = resp or {}
        if "result" in last:
            return last["result"]
        if last.get("error") != "window_not_ready":
            break
        time.sleep(0.1)
    raise RuntimeError(f"Failed to execute JavaScript: {last}")

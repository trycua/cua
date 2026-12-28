import json
import os
import secrets
import subprocess
import sys
import tempfile
import time
from typing import Any, Dict, Optional
from urllib import request
from urllib.error import HTTPError, URLError

from . import _session
from ._session import Session

# Windows this process launched or has already looked up, by child PID
_sessions: Dict[int, Session] = {}

# Control calls stay on this host: a proxy from the environment must not see the token.
_opener = request.build_opener(request.ProxyHandler({}))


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


def _session_for_pid(pid: int) -> Session:
    if pid not in _sessions:
        _sessions[pid] = _session.load(pid)
    return _sessions[pid]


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

    Spawns `python -m bench_ui.child` with a JSON config passed via a temp file.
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
    with tempfile.NamedTemporaryFile("w", delete=False, suffix=".json") as f:
        json.dump(config, f)
        cfg_path = f.name

    try:
        # Launch child process
        proc = subprocess.Popen(
            [sys.executable, "-m", "bench_ui.child", cfg_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        assert proc.stdout is not None
        # Read first line with startup info
        line = proc.stdout.readline().strip()
        info = json.loads(line)
        pid = int(info["pid"]) if "pid" in info else proc.pid
        session = Session(int(info["port"]), token)
        _session.save(pid, session)
        _sessions[pid] = session
        return pid
    finally:
        try:
            os.unlink(cfg_path)
        except Exception:
            pass


def get_element_rect(pid: int, selector: str, *, space: str = "window"):
    """Ask the child process to compute element client rect via injected JS.

    Returns a dict like {"x": float, "y": float, "width": float, "height": float} or None if not found.
    """
    session = _session_for_pid(pid)
    last: Dict[str, Any] = {}
    for _ in range(30):  # ~3s total
        resp = _post_json(session, "/rect", {"selector": selector, "space": space})
        last = resp or {}
        rect = last.get("rect") if isinstance(last, dict) else None
        err = last.get("error") if isinstance(last, dict) else None
        if rect is not None:
            return rect
        if err in ("window_not_ready", "invalid_json"):
            time.sleep(0.1)
            continue
        # If other transient errors, brief retry
        if err:
            time.sleep(0.1)
            continue
        time.sleep(0.1)
    raise RuntimeError(f"Failed to get element rect: {last}")


def execute_javascript(pid: int, javascript: str):
    """Execute arbitrary JavaScript in the window and return its result.

    Retries briefly while the window is still becoming ready.
    """
    session = _session_for_pid(pid)
    last: Dict[str, Any] = {}
    for _ in range(30):  # ~3s total
        resp = _post_json(session, "/eval", {"javascript": javascript})
        last = resp or {}
        if isinstance(last, dict):
            if "result" in last:
                return last["result"]
            if last.get("error") in ("window_not_ready", "invalid_json"):
                time.sleep(0.1)
                continue
            if last.get("error"):
                time.sleep(0.1)
                continue
        time.sleep(0.1)
    raise RuntimeError(f"Failed to execute JavaScript: {last}")

"""Trace command - View and analyze trace datasets.

Usage:
    cb trace view <id>   # View a single trace (run_id or session_id)
    cb trace traj <id>   # View agent trajectories from a run in cua.ai/trajectory-viewer
"""

from __future__ import annotations

import base64
import hmac
import io
import json
import math
import os
import re
import secrets
import shutil
import tempfile
import threading
import urllib.parse
import webbrowser
import zipfile as _zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional, Tuple, Union

from datasets import Dataset
from datasets import Image as HFImage
from datasets import load_from_disk

from ._help import examples

RESET = "\033[0m"
BOLD = "\033[1m"
CYAN = "\033[36m"
GREEN = "\033[92m"
YELLOW = "\033[33m"
RED = "\033[91m"
GREY = "\033[90m"

#: The only web origin that may read a served trajectory.
VIEWER_ORIGIN = "https://cua.ai"
HTML = "text/html; charset=utf-8"
CSS = "text/css; charset=utf-8"
JAVASCRIPT = "text/javascript; charset=utf-8"
_PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

#: Sent on every response. Traces are untrusted and private: only the server's
#: own files run, and nothing on the page can reach another host.
CONTENT_SECURITY_POLICY = "; ".join(
    (
        "default-src 'none'",
        "script-src 'self'",
        "style-src 'self'",
        "img-src 'self' data: blob:",
        "connect-src 'self'",
        "object-src 'none'",
        "base-uri 'none'",
        "form-action 'none'",
        "frame-ancestors 'none'",
    )
)

_WWW = Path(__file__).resolve().parents[2] / "www"


class _TraceServer(ThreadingHTTPServer):
    """Serves recordings on 127.0.0.1 to holders of a per-session token.

    Traces hold screenshots and logs, and any page open in the user's browser
    can send requests to loopback. So every request needs a loopback ``Host``
    (DNS rebinding sends the attacker's name) and the token, as ``?token=`` or
    ``Authorization: Bearer``. Cross-origin reads are granted to
    ``viewer_origin`` only; None grants them to nobody.
    """

    daemon_threads = True

    def __init__(self, port: int = 0, viewer_origin: Optional[str] = None):
        super().__init__(("127.0.0.1", port), _TraceHandler)
        self.viewer_origin = viewer_origin
        self.token = secrets.token_urlsafe(32)
        #: Served path (no leading slash) to (content type, bytes or file).
        self.files: Dict[str, Tuple[str, Union[bytes, Path]]] = {}

    @property
    def port(self) -> int:
        return self.server_address[1]

    def url(self, name: str = "") -> str:
        return f"http://127.0.0.1:{self.port}/{self.relative_url(name)}"

    def relative_url(self, name: str) -> str:
        return f"{urllib.parse.quote(name)}?token={self.token}"

    def add_asset(self, name: str, content_type: str) -> str:
        """Serve a packaged ``www`` file; returns its URL relative to the index page."""
        self.files[name] = (content_type, _WWW / name)
        return self.relative_url(name)

    def is_local_host(self, host: str) -> bool:
        names = ("127.0.0.1", "localhost")
        allowed = {f"{name}:{self.port}" for name in names}
        if self.port == 80:
            allowed.update(names)
        return host.strip().lower() in allowed

    def is_token(self, candidate: str) -> bool:
        return hmac.compare_digest(candidate.encode("utf-8", "replace"), self.token.encode())


class _TraceHandler(BaseHTTPRequestHandler):
    server: _TraceServer

    def end_headers(self) -> None:
        # Here rather than in _reply, so http.server's own error pages carry them too.
        self.send_header("Content-Security-Policy", CONTENT_SECURITY_POLICY)
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("X-Content-Type-Options", "nosniff")
        super().end_headers()

    def _reply(self, status: int, body: bytes = b"", content_type: str = "text/plain") -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Vary", "Origin")
        origin = self.server.viewer_origin
        origins = self.headers.get_all("Origin") or []
        if status != 403 and origin and origins == [origin]:
            self.send_header("Access-Control-Allow-Origin", origin)
            self.send_header("Access-Control-Allow-Methods", "GET, OPTIONS")
            self.send_header("Access-Control-Allow-Headers", "Authorization")
        self.end_headers()
        self.wfile.write(body)

    def _is_allowed_source(self) -> bool:
        hosts = self.headers.get_all("Host") or []
        if len(hosts) != 1 or not self.server.is_local_host(hosts[0]):
            return False
        origins = self.headers.get_all("Origin") or []
        if len(origins) > 1:
            return False
        return not origins or origins[0] == self.server.viewer_origin

    def _has_token(self, query: str) -> bool:
        scheme, _, bearer = (self.headers.get("Authorization") or "").partition(" ")
        if scheme.lower() == "bearer":
            return self.server.is_token(bearer.strip())
        tokens = urllib.parse.parse_qs(query).get("token", [])
        return len(tokens) == 1 and self.server.is_token(tokens[0])

    def do_OPTIONS(self):
        # A CORS preflight carries no credentials, so it is answered without a token.
        self._reply(200 if self._is_allowed_source() else 403)

    def do_GET(self):
        path, _, query = self.path.partition("?")
        if not self._is_allowed_source():
            return self._reply(403, b"forbidden\n")
        if not self._has_token(query):
            return self._reply(401, b"missing or wrong token\n")
        entry = self.server.files.get(urllib.parse.unquote(path.removeprefix("/")))
        if entry is None:
            return self._reply(404, b"not found\n")
        content_type, source = entry
        try:
            body = source if isinstance(source, bytes) else source.read_bytes()
        except OSError:
            return self._reply(500, b"cannot read the file\n")
        self._reply(200, body, content_type)

    def log_message(self, format, *args):
        return


def _get_runs_dir() -> Path:
    """Get the default runs output directory (XDG compliant)."""
    xdg_data = os.environ.get("XDG_DATA_HOME", os.path.expanduser("~/.local/share"))
    return Path(xdg_data) / "cua-bench" / "runs"


def _variant_trace_dir(task_dir: Path, variant: int) -> Optional[Path]:
    """The trace of one variant's output dir: ``task_<variant>_trace``.

    Runs before cua-bench 0.3 could only be found as ``task_0_trace``; any
    single ``task_*_trace`` is accepted as a fallback.
    """
    for name in (f"task_{variant}_trace", "task_0_trace"):
        if (task_dir / name).is_dir():
            return task_dir / name
    found = sorted(task_dir.glob("task_*_trace")) if task_dir.is_dir() else []
    return found[0] if len(found) == 1 else None


def _parse_task_dir(name: str) -> Optional[Tuple[str, int, int]]:
    """``(task, variant, attempt)`` of a ``<task>_v<variant>[_a<attempt>]`` directory."""
    match = re.fullmatch(r"(.+)_v(\d+)(?:_a(\d+))?", name)
    return (match[1], int(match[2]), int(match[3] or 0)) if match else None


def _session_id(run_id: str, task_dir_name: str) -> Optional[str]:
    """The session id ``cb run`` gave the variant of an output directory."""
    parsed = _parse_task_dir(task_dir_name)
    if parsed is None:
        return None
    task, variant, attempt = parsed
    return f"task-{run_id}-{task}-v{variant}" + (f"-a{attempt}" if attempt else "")


def _resolve_trace_path(identifier: str) -> Optional[Path]:
    """The trace directory of a session id, or the run directory of a run id.

    Recorded sessions know their output directory, wherever ``--output-dir``
    put it. Runs that are no longer recorded are looked up in the runs directory.
    """
    from cua_bench.sessions import get_session, list_sessions

    session = get_session(identifier)
    if session and session.get("output_dir"):
        trace = _variant_trace_dir(Path(session["output_dir"]), int(session.get("task_index") or 0))
        if trace is not None:
            return trace
    for session in list_sessions():
        if session.get("run_id") == identifier and session.get("output_dir"):
            run_dir = Path(session["output_dir"]).parent
            if run_dir.is_dir():
                return run_dir

    runs_dir = _get_runs_dir()
    if identifier.startswith("task-"):
        # Run ids and task names may both hold dashes: compare whole ids.
        for run_dir in sorted(runs_dir.glob("*/")):
            if not identifier.startswith(f"task-{run_dir.name}-"):
                continue
            for task_dir in sorted(run_dir.iterdir()):
                if _session_id(run_dir.name, task_dir.name) == identifier:
                    return _variant_trace_dir(task_dir, _parse_task_dir(task_dir.name)[1])
    run_dir = runs_dir / identifier
    return run_dir if run_dir.is_dir() else None


def _collect_run_traces(run_dir: Path) -> List[Tuple[str, Path]]:
    """Collect all trace folders in a run directory.

    Args:
        run_dir: Path to the run directory (e.g., .../runs/<run_id>/)

    Returns:
        List of (name, trace_path) tuples
    """
    traces: List[Tuple[str, Path]] = []
    if not run_dir.exists():
        return traces

    # One directory per variant and attempt: <task_name>_v<variant>[_a<attempt>]
    for task_dir in sorted(run_dir.iterdir()):
        if not task_dir.is_dir():
            continue

        # The episode writes task_<variant>_trace (older runs: task_0_trace)
        parsed = _parse_task_dir(task_dir.name)
        trace_dir = _variant_trace_dir(task_dir, parsed[1] if parsed else 0)
        if trace_dir is not None:
            try:
                # Verify it's a valid trace dataset
                _ = load_from_disk(str(trace_dir))
                traces.append((task_dir.name, trace_dir))
            except Exception:
                continue

    return traces


def register_parser(subparsers):
    """Register the trace command parser."""
    trace_parser = subparsers.add_parser(
        "trace",
        help="View and analyze trace datasets",
        **examples(
            ("Open a run's trace in the browser", "cb trace view 30c12572"),
            ("Open a run's agent trajectories", "cb trace traj 30c12572"),
        ),
    )
    trace_subparsers = trace_parser.add_subparsers(dest="trace_command")

    # cb trace view <id>
    view_parser = trace_subparsers.add_parser(
        "view",
        help="View a single trace in browser",
        **examples(
            ("Open a run's trace", "cb trace view 30c12572"),
            ("Open one session's trace", "cb trace view task-30c12572-click-button-v0"),
        ),
    )
    view_parser.add_argument(
        "identifier",
        help='Run ID or session ID (e.g., "30c12572" or "task-30c12572-click-button-v0")',
    )

    # cb trace traj <run_id>
    traj_parser = trace_subparsers.add_parser(
        "traj",
        help="View agent trajectories from a run in cua.ai/trajectory-viewer",
        **examples(
            ("Open a run's trajectories", "cb trace traj 30c12572"),
            ("Serve the files on another port", "cb trace traj 30c12572 --port 9000"),
        ),
    )
    traj_parser.add_argument("identifier", help='Run ID (e.g., "30c12572")')
    traj_parser.add_argument(
        "--port",
        "-p",
        type=int,
        default=8090,
        help="Local file server port (default: 8090)",
    )


def execute(args):
    """Execute the trace command."""
    trace_command = getattr(args, "trace_command", None)

    if trace_command == "view":
        return cmd_view(args)
    elif trace_command == "traj":
        return cmd_traj(args)
    else:
        print(f"{YELLOW}Usage: cb trace <command> <id>{RESET}")
        print(f"\n{GREY}Commands:{RESET}")
        print("  view <id>   View a single trace (run_id or session_id)")
        print("  traj <id>   View agent trajectories in cua.ai/trajectory-viewer")
        return 1


# ============================================================================
# cmd_view - View a single trace dataset
# ============================================================================


def _html_escape(s: str) -> str:
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def _html_attr_escape(s: str) -> str:
    return s.replace("&", "&amp;").replace('"', "&quot;").replace("<", "&lt;").replace(">", "&gt;")


def _script_json(value: Any) -> str:
    """JSON that is safe as the text of a ``<script type="application/json">``.

    ASCII output escapes U+2028/U+2029; escaping the markup characters means no
    value can close the script element or open a comment.
    """
    text = json.dumps(value, allow_nan=False)
    return text.replace("&", "\\u0026").replace("<", "\\u003c").replace(">", "\\u003e")


def _finite(value: Any) -> Any:
    """``value`` with NaN and infinities as strings: browsers reject them in JSON."""
    if isinstance(value, float) and not math.isfinite(value):
        return str(value)
    if isinstance(value, dict):
        return {key: _finite(item) for key, item in value.items()}
    if isinstance(value, list):
        return [_finite(item) for item in value]
    return value


def _fill_template(template: str, values: Dict[str, str]) -> str:
    """Fill ``__NAME__`` placeholders in one pass, so values are never rescanned."""
    return re.sub(r"__([A-Z]+(?:_[A-Z]+)*)__", lambda match: values[match[1]], template)


def _image_data_url(img: Any) -> Optional[str]:
    """A ``data:`` URL for one stored ``data_images`` entry, or None if it holds no image.

    A PNG goes to the browser as stored: compressing a screenshot again takes
    many times longer than reading it. Anything else is converted to PNG, and so
    is a PNG with EXIF data, which can hold a rotation that not all browsers apply.
    """
    if not isinstance(img, dict):
        return None
    data = img.get("bytes")
    if not data or not data.startswith(_PNG_SIGNATURE) or b"eXIf" in data:
        buf = io.BytesIO()
        HFImage().decode_example(img).save(buf, format="PNG")
        data = buf.getvalue()
    return "data:image/png;base64," + base64.b64encode(data).decode("ascii")


def _stored_rows(ds: Dataset) -> Iterator[dict]:
    """The rows of ``ds`` as saved, with images still encoded."""
    for table in ds.with_format("arrow").iter(batch_size=1):
        yield from table.to_pylist()


def _render_view(httpd: _TraceServer, path: Path, rows: List[dict]) -> str:
    """The trace viewer page for ``rows``, with its assets registered on ``httpd``."""
    template = (_WWW / "trace_viewer.html").read_text(encoding="utf-8")
    return _fill_template(
        template,
        {
            "STYLE_URL": _html_attr_escape(httpd.add_asset("trace_viewer.css", CSS)),
            "SCRIPT_URL": _html_attr_escape(httpd.add_asset("trace_viewer.js", JAVASCRIPT)),
            "TRACE_DATA": _script_json({"name": path.name, "path": str(path)}),
            "TRACE_ROWS": "\n".join(
                f'<script type="application/json" class="trace-row">{_script_json(row)}</script>'
                for row in rows
            ),
        },
    )


def cmd_view(args) -> int:
    """View a trace via an in-memory HTTP server."""
    identifier = args.identifier

    # Resolve identifier to trace path
    trace_path = _resolve_trace_path(identifier)

    if trace_path is None:
        print(f"{RED}Trace not found for: {identifier}{RESET}")
        print(f"{GREY}Try:{RESET}")
        print(f"  cb run list           {GREY}# List all runs{RESET}")
        print(f"  cb run info <run_id>  {GREY}# Show sessions in a run{RESET}")
        return 1

    # If it's a run directory (not a specific trace), pick the first trace
    if not (trace_path / "dataset_info.json").exists():
        # It's a run directory, need to pick a specific trace
        traces = _collect_run_traces(trace_path)
        if not traces:
            print(f"{RED}No traces found in run: {identifier}{RESET}")
            return 1

        if len(traces) == 1:
            # Only one trace, use it
            _, trace_path = traces[0]
        else:
            # Multiple traces - show error
            print(
                f"{YELLOW}Run contains {len(traces)} traces. Specify a session_id to view a specific trace:{RESET}"
            )
            for name, _ in traces[:5]:
                print(f"  cb trace view {_session_id(identifier, name) or name}")
            if len(traces) > 5:
                print(f"  {GREY}... and {len(traces) - 5} more{RESET}")
            return 1

    path = trace_path

    ds = load_from_disk(str(path))

    rows: List[dict] = []
    for row in _stored_rows(ds):
        images: List[str] = []
        for img in row.get("data_images") or []:
            try:
                src = _image_data_url(img)
            except Exception:
                continue
            if src:
                images.append(src)

        data = row.get("data_json")
        try:
            data = _finite(json.loads(data) if isinstance(data, str) else data)
        except (ValueError, RecursionError):
            data = str(data)  # Not JSON, or nested too deeply: shown as text.

        meta = {key: _finite(row.get(key)) for key in ("event_name", "timestamp", "trajectory_id")}
        rows.append({"meta": meta, "data": data, "images": images})

    httpd = _TraceServer()
    html = _render_view(httpd, path, rows)
    httpd.files[""] = (HTML, html.encode("utf-8"))
    url = httpd.url()

    t = threading.Thread(target=httpd.serve_forever, daemon=True)
    t.start()
    webbrowser.open(url)
    print(f"{CYAN}Serving trace viewer at:{RESET} {url}\n{GREY}Press Enter to stop...{RESET}")
    try:
        input()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.shutdown()
        httpd.server_close()
    return 0


# ============================================================================
# cmd_traj - View agent trajectories via cua.ai/trajectory-viewer
# ============================================================================


def _collect_run_trajectories(run_dir: Path) -> List[Tuple[str, Path]]:
    """Collect all cua-agent trajectory sessions in a run directory.

    Scans for task_*_agent_logs/trajectories/<session>/ inside each task dir.

    Returns:
        List of (task_name, session_dir) tuples sorted by task name.
    """
    sessions: List[Tuple[str, Path]] = []
    if not run_dir.exists():
        return sessions

    for task_dir in sorted(run_dir.iterdir()):
        if not task_dir.is_dir():
            continue
        for agent_logs_dir in sorted(task_dir.glob("task_*_agent_logs")):
            traj_root = agent_logs_dir / "trajectories"
            if not traj_root.exists():
                continue
            for session_dir in sorted(traj_root.iterdir()):
                if session_dir.is_dir():
                    sessions.append((task_dir.name, session_dir))

    return sessions


def cmd_traj(args) -> int:
    """View cua-agent trajectories from a run using the cua.ai trajectory viewer."""
    identifier = args.identifier
    port = getattr(args, "port", 8090)

    run_path = _resolve_trace_path(identifier)
    if run_path is None:
        print(f"{RED}Run not found: {identifier}{RESET}")
        print(f"{GREY}Try:{RESET}")
        print(f"  cb run list  {GREY}# List all runs{RESET}")
        return 1

    if (run_path / "dataset_info.json").exists():
        print(f"{YELLOW}traj requires a run_id, not a session_id.{RESET}")
        print(f"{GREY}To view a single trace: cb trace view {identifier}{RESET}")
        return 1

    sessions = _collect_run_trajectories(run_path)
    if not sessions:
        print(f"{YELLOW}No agent trajectories found in run: {identifier}{RESET}")
        print(f"{GREY}(Trajectories are saved when tasks run with cua-agent){RESET}")
        return 1

    tmp_dir = Path(tempfile.mkdtemp(prefix="cb-traj-"))
    try:
        # Zip each session into the temp dir
        zip_entries: List[Tuple[str, str, str]] = []  # (task_name, session_name, zip_name)
        for task_name, session_dir in sessions:
            zip_name = f"{task_name}__{session_dir.name}.zip"
            zip_path = tmp_dir / zip_name
            session_root = session_dir.resolve()
            with _zipfile.ZipFile(zip_path, "w", _zipfile.ZIP_DEFLATED) as zf:
                for child in sorted(session_dir.rglob("*")):
                    if (
                        not child.is_symlink()
                        and child.is_file()
                        and child.resolve().is_relative_to(session_root)
                    ):
                        zf.write(child, child.relative_to(session_dir))
            zip_entries.append((task_name, session_dir.name, zip_name))

        try:
            httpd = _TraceServer(port, viewer_origin=VIEWER_ORIGIN)
        except OSError:
            httpd = _TraceServer(viewer_origin=VIEWER_ORIGIN)

        viewer_urls: List[Tuple[str, str, str]] = []  # (task_name, session_name, viewer_url)
        for task_name, session_name, zip_name in zip_entries:
            httpd.files[zip_name] = ("application/zip", tmp_dir / zip_name)
            zip_url = urllib.parse.quote(httpd.url(zip_name), safe="")
            viewer_urls.append(
                (task_name, session_name, f"{VIEWER_ORIGIN}/trajectory-viewer?zip={zip_url}")
            )

        # Build index page
        items_html = ""
        for task_name, session_name, viewer_url in viewer_urls:
            items_html += f"""
      <div class="item">
        <div>
          <div class="item-name">{_html_escape(task_name)}</div>
          <div class="item-meta">{_html_escape(session_name)}</div>
        </div>
        <a class="btn" href="{_html_attr_escape(viewer_url)}" target="_blank" rel="noreferrer">Open Viewer</a>
      </div>"""

        style_url = httpd.add_asset("trajectory_index.css", CSS)
        index_html = f"""<!doctype html>
<html>
<head>
  <meta charset="utf-8"/>
  <title>Trajectories \u2014 Run {_html_escape(identifier)}</title>
  <link rel="icon" href="data:,"/>
  <link rel="stylesheet" href="{_html_attr_escape(style_url)}"/>
</head>
<body>
  <h1>Trajectories \u2014 Run {_html_escape(identifier)}</h1>
  <div class="list">{items_html}
  </div>
</body>
</html>"""

        httpd.files[""] = (HTML, index_html.encode("utf-8"))

        t = threading.Thread(target=httpd.serve_forever, daemon=True)
        t.start()

        # Single session: open the viewer directly; multiple: open the index
        webbrowser.open(viewer_urls[0][2] if len(viewer_urls) == 1 else httpd.url())

        n = len(viewer_urls)
        print(f"{CYAN}Serving {n} trajectory session{'s' if n != 1 else ''}:{RESET}")
        if n != 1:
            print(f"  {GREY}all:{RESET} {httpd.url()}")
        for task_name, _, viewer_url in viewer_urls:
            print(f"  {GREY}{task_name}:{RESET} {viewer_url}")
        print(f"\n{GREY}Press Enter to stop...{RESET}")

        try:
            input()
        except KeyboardInterrupt:
            pass
        finally:
            httpd.shutdown()
            httpd.server_close()

    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    return 0

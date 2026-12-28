"""Trace command - View and analyze trace datasets.

Usage:
    cb trace view <id>   # View a single trace (run_id or session_id)
    cb trace traj <id>   # View agent trajectories from a run in cua.ai/trajectory-viewer
"""

from __future__ import annotations
from ._help import examples

import base64
import hmac
import json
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
from typing import Any, Dict, List, Optional, Tuple, Union

from datasets import load_from_disk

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
        return f"http://127.0.0.1:{self.port}/{urllib.parse.quote(name)}?token={self.token}"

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

    def _reply(self, status: int, body: bytes = b"", content_type: str = "text/plain") -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("X-Content-Type-Options", "nosniff")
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


def _resolve_trace_path(identifier: str) -> Optional[Path]:
    """Resolve a run_id or session_id to a trace path.

    Args:
        identifier: Either a run_id (8 chars) or session_id (task-<run_id>-<task>-v<variant>)

    Returns:
        Path to the trace directory, or None if not found
    """
    runs_dir = _get_runs_dir()

    # Check if it's a session_id (contains "task-")
    if identifier.startswith("task-"):
        # Parse session_id: task-<run_id>-<task_name>-v<variant>
        parts = identifier.split(
            "-", 2
        )  # Split into ["task", "<run_id>", "<task_name>-v<variant>"]
        if len(parts) < 3:
            return None

        run_id = parts[1]
        task_variant = parts[2]  # e.g., "click-button-v0" or could have dashes in task name

        # Find the variant number (last -v<N>)
        import re

        match = re.match(r"(.+)-v(\d+)$", task_variant)
        if not match:
            return None

        task_name = match.group(1)
        variant = match.group(2)

        # Build path: <runs_dir>/<run_id>/<task_name>_v<variant>/task_<variant>_trace
        task_dir = runs_dir / run_id / f"{task_name}_v{variant}"
        return _variant_trace_dir(task_dir, int(variant))
    else:
        # Assume it's a run_id - just check if the directory exists
        run_dir = runs_dir / identifier
        if run_dir.exists():
            return run_dir
        return None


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

    # Each task variant directory is named <task_name>_v<variant>
    for task_dir in sorted(run_dir.iterdir()):
        if not task_dir.is_dir():
            continue

        # The episode writes task_<variant>_trace (older runs: task_0_trace)
        match = re.search(r"_v(\d+)$", task_dir.name)
        trace_dir = _variant_trace_dir(task_dir, int(match.group(1)) if match else 0)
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
                session_id = f"task-{identifier}-{name.replace('_v', '-v')}"
                print(f"  cb trace view {session_id}")
            if len(traces) > 5:
                print(f"  {GREY}... and {len(traces) - 5} more{RESET}")
            print(f"\n{GREY}Or use grid to view all:{RESET}")
            print(f"  cb trace grid {identifier}")
            return 1

    path = trace_path

    ds = load_from_disk(str(path))

    # Set image format to PIL for convenience
    try:
        ds = ds.cast_column("data_images", ds.features["data_images"])
        ds.set_format(type=None, columns=None)
    except Exception:
        pass

    rows: List[str] = []
    row_meta: List[dict] = []
    row_data: List[dict] = []

    for i, row in enumerate(ds):
        imgs_html: List[str] = []
        imgs = row.get("data_images") or []
        for j, img in enumerate(imgs):
            try:
                if hasattr(img, "save"):
                    import io

                    buf = io.BytesIO()
                    img.save(buf, format="PNG")
                    b64 = base64.b64encode(buf.getvalue()).decode("ascii")
                    imgs_html.append(
                        f'<div class="img-container"><img class="trace-img" data-row="{i}" data-img="{j}" src="data:image/png;base64,{b64}" style="max-width:300px; max-height:300px; cursor: zoom-in;"/></div>'
                    )
                elif isinstance(img, dict):
                    data = img.get("bytes")
                    if data:
                        b64 = base64.b64encode(data).decode("ascii")
                        imgs_html.append(
                            f'<div class="img-container"><img class="trace-img" data-row="{i}" data-img="{j}" src="data:image/png;base64,{b64}" style="max-width:300px; max-height:300px; cursor: zoom-in;"/></div>'
                        )
                    else:
                        pth = img.get("path")
                        if pth and Path(pth).exists():
                            data = Path(pth).read_bytes()
                            b64 = base64.b64encode(data).decode("ascii")
                            imgs_html.append(
                                f'<div class="img-container"><img class="trace-img" data-row="{i}" data-img="{j}" src="data:image/png;base64,{b64}" style="max-width:300px; max-height:300px; cursor: zoom-in;"/></div>'
                            )
            except Exception:
                continue

        meta = {
            "event_name": row.get("event_name"),
            "timestamp": row.get("timestamp"),
            "trajectory_id": row.get("trajectory_id"),
        }
        row_meta.append(
            {
                "timestamp": meta["timestamp"],
                "trajectory_id": meta["trajectory_id"],
            }
        )

        data_json = row.get("data_json")
        parsed_data: Any
        if isinstance(data_json, (dict, list)):
            parsed_data = data_json
        elif isinstance(data_json, str):
            try:
                parsed_data = json.loads(data_json)
            except Exception:
                parsed_data = data_json
        else:
            parsed_data = data_json

        row_data.append(parsed_data if isinstance(parsed_data, dict) else {})
        data_str = (
            json.dumps(parsed_data, ensure_ascii=False, indent=2)
            if not isinstance(parsed_data, str)
            else str(parsed_data)
        )

        rows.append(
            """
            <tr>
              <td>
                <andypf-json-viewer indent="2" expanded="3" theme="monokai" show-data-types="true" show-toolbar="false" expand-icon-type="arrow" show-copy="true" show-size="true" data="{meta_json}"></andypf-json-viewer>
              </td>
              <td>
                <andypf-json-viewer indent="2" expanded="3" theme="monokai" show-data-types="true" show-toolbar="false" expand-icon-type="arrow" show-copy="true" show-size="true" data="{data}"></andypf-json-viewer>
              </td>
              <td>{images}</td>
            </tr>
            """.format(
                meta_json=_html_attr_escape(json.dumps(meta, ensure_ascii=False)),
                data=_html_attr_escape(data_str),
                images="<br/>".join(imgs_html) if imgs_html else "",
            )
        )

    template_path = Path(__file__).resolve().parents[2] / "www" / "trace_viewer.html"
    html_template = template_path.read_text(encoding="utf-8")
    row_data_b64 = base64.b64encode(json.dumps(row_data).encode("utf-8")).decode("ascii")

    html = (
        html_template.replace("__PATH_NAME__", str(path.name))
        .replace("__PATH__", str(path))
        .replace("__ROWS__", "".join(rows))
        .replace("__ROW_META__", json.dumps(row_meta))
        .replace("__ROW_DATA__", f'"{row_data_b64}"')
    )

    httpd = _TraceServer()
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

        index_html = f"""<!doctype html>
<html>
<head>
  <meta charset="utf-8"/>
  <title>Trajectories \u2014 Run {_html_escape(identifier)}</title>
  <style>
    body{{margin:24px;background:#0e0e0c;color:#e5e7eb;font-family:ui-sans-serif,system-ui,-apple-system,Segoe UI,Roboto,Ubuntu,Cantarell,Noto Sans,Helvetica Neue,Arial;}}
    h1{{font-size:18px;margin:0 0 16px 0;font-weight:600;}}
    .list{{display:flex;flex-direction:column;gap:8px;}}
    .item{{background:#1b1b18;border:1px solid #333;border-radius:6px;padding:14px 16px;display:flex;align-items:center;justify-content:space-between;}}
    .item-name{{font-weight:600;margin-bottom:3px;}}
    .item-meta{{color:#94a3b8;font-size:12px;}}
    .btn{{background:#2563eb;color:#fff;border:none;border-radius:5px;padding:8px 14px;cursor:pointer;font-size:13px;text-decoration:none;display:inline-block;}}
    .btn:hover{{background:#1d4ed8;}}
  </style>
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

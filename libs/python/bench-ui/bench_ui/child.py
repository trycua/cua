import asyncio
import hmac
import json
import os
import re
import socket
import sys
import threading
from pathlib import Path
from typing import Optional

import webview
from aiohttp import web

_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "[::1]")


def _listen() -> socket.socket:
    """A listening loopback socket.

    It stays open until the server takes it, so no other process can get the
    port in between and receive the token.
    """
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        if hasattr(socket, "SO_EXCLUSIVEADDRUSE"):  # Windows
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        sock.bind(("127.0.0.1", 0))
        sock.listen(128)
    except BaseException:
        sock.close()
        raise
    return sock


def _is_loopback_host(host: str) -> bool:
    """Whether a ``Host`` header names this machine's loopback, with or without a port."""
    host = host.lower()
    return any(
        host == name or re.fullmatch(re.escape(name) + r":[0-9]{1,5}", host)
        for name in _LOOPBACK_HOSTS
    )


@web.middleware
async def _require_loopback_host(request: web.Request, handler):
    # A web page can point its own domain at 127.0.0.1 (DNS rebinding).
    hosts = request.headers.getall("Host", [])
    if len(hosts) != 1 or not _is_loopback_host(hosts[0]):
        return web.json_response({"error": "forbidden_host"}, status=403)
    return await handler(request)


def _require_control_access(token: str):
    if not token:
        raise ValueError("the control server needs a token")
    expected = f"Bearer {token}".encode("utf-8")

    @web.middleware
    async def middleware(request: web.Request, handler):
        own_origin = f"http://{request.headers['Host']}".lower()
        if any(o.lower() != own_origin for o in request.headers.getall("Origin", [])):
            return web.json_response({"error": "forbidden_origin"}, status=403)
        given = request.headers.get("Authorization", "").encode("utf-8", "surrogateescape")
        if not hmac.compare_digest(given, expected):
            return web.json_response(
                {"error": "unauthorized"}, status=401, headers={"WWW-Authenticate": "Bearer"}
            )
        return await handler(request)

    return middleware


def _content_app(html_content: str | None = None, folder_path: str | None = None):
    """What the window shows. It is untrusted, so it has its own server and origin."""
    app = web.Application(middlewares=[_require_loopback_host])
    if folder_path:
        app.router.add_static("/", folder_path, show_index=True)
    else:

        async def index_handler(request: web.Request):
            return web.Response(text=html_content or "", content_type="text/html")

        app.router.add_get("/", index_handler)
    return app


async def _json_object(request: web.Request) -> Optional[dict]:
    """The JSON object in the body of ``request``, or None."""
    try:
        data = await request.json()
    except (ValueError, LookupError, RecursionError):  # LookupError: an unknown charset
        return None
    return data if isinstance(data, dict) else None


def _control_app(window: webview.Window, ready_event: threading.Event, token: str):
    """``/rect`` and ``/eval``, only for callers that have ``token``.

    Calls into the window block until the page answers, which can be never, so
    they run in threads (pywebview allows that) and not on the server's loop.
    """

    async def rect_handler(request: web.Request):
        data = await _json_object(request)
        if data is None:
            return web.json_response({"error": "invalid_json"}, status=400)
        selector = data.get("selector")
        space = data.get("space", "window")
        if not isinstance(selector, str):
            return web.json_response({"error": "selector_required"}, status=400)
        if space not in ("window", "screen"):
            return web.json_response({"error": "unknown_space"}, status=400)

        # Ensure window content is loaded
        if not ready_event.is_set():
            # give it a short chance to finish loading
            await asyncio.to_thread(ready_event.wait, 2.0)
        if not ready_event.is_set():
            return web.json_response({"error": "window_not_ready"}, status=409)

        # Safely embed selector into JS
        selector_js = json.dumps(selector)
        origin = await asyncio.to_thread(_client_origin, window) if space == "screen" else None
        if origin is not None:
            # The toolkit knows where the page's client area is on screen;
            # window.screenX/screenY are the frame's origin (decorations
            # included) and WebKitGTK reports outerHeight == innerHeight.
            js = (
                "(function(){"
                f"const s = {selector_js};"
                "const el = document.querySelector(s);"
                "if(!el){return null;}"
                "const r = el.getBoundingClientRect();"
                f"return {{x:{origin[0]} + r.left, y:{origin[1]} + r.top, width:r.width, height:r.height}};"
                "})()"
            )
        elif space == "screen":
            # Compute approximate screen coordinates using window metrics
            js = (
                "(function(){"
                f"const s = {selector_js};"
                "const el = document.querySelector(s);"
                "if(!el){return null;}"
                "const r = el.getBoundingClientRect();"
                "const sx = (window.screenX ?? window.screenLeft ?? 0);"
                "const syRaw = (window.screenY ?? window.screenTop ?? 0);"
                "const frameH = (window.outerHeight - window.innerHeight) || 0;"
                "const sy = syRaw + frameH;"
                "return {x:sx + r.left, y:sy + r.top, width:r.width, height:r.height};"
                "})()"
            )
        else:
            js = (
                "(function(){"
                f"const s = {selector_js};"
                "const el = document.querySelector(s);"
                "if(!el){return null;}"
                "const r = el.getBoundingClientRect();"
                "return {x:r.left,y:r.top,width:r.width,height:r.height};"
                "})()"
            )
        try:
            result = await asyncio.to_thread(window.evaluate_js, js)
        except Exception as e:
            return web.json_response({"error": str(e)}, status=500)
        return web.json_response({"rect": result})

    async def eval_handler(request: web.Request):
        data = await _json_object(request)
        if data is None:
            return web.json_response({"error": "invalid_json"}, status=400)
        code = data.get("javascript") or data.get("code")
        if not isinstance(code, str):
            return web.json_response({"error": "javascript_required"}, status=400)
        if not code.isascii():
            # pywebview on GTK gives WebKit the script's length in characters,
            # but WebKit counts UTF-8 bytes and would cut off the end.
            code = f"eval({json.dumps(code)})"

        if not ready_event.is_set():
            await asyncio.to_thread(ready_event.wait, 2.0)
        if not ready_event.is_set():
            return web.json_response({"error": "window_not_ready"}, status=409)

        try:
            result = await asyncio.to_thread(window.evaluate_js, code)
        except Exception as e:
            return web.json_response({"error": str(e)}, status=500)
        return web.json_response({"result": result})

    app = web.Application(
        middlewares=[_require_loopback_host, _require_control_access(token)],
        # Only the holder of the token gets to send a body, and a script may be
        # larger than aiohttp's default of 1 MiB. 0: no limit.
        client_max_size=0,
    )
    app.router.add_post("/rect", rect_handler)
    app.router.add_post("/eval", eval_handler)
    return app


def _serve(app: web.Application, sock: socket.socket) -> None:
    """Serve ``app`` on ``sock`` from a thread of its own."""
    loop = asyncio.new_event_loop()

    def run_loop():
        asyncio.set_event_loop(loop)
        runner = web.AppRunner(app)
        loop.run_until_complete(runner.setup())
        site = web.SockSite(runner, sock)
        loop.run_until_complete(site.start())
        loop.run_forever()

    t = threading.Thread(target=run_loop, daemon=True)
    t.start()


def _client_origin(window) -> Optional[tuple]:
    """Screen position of the web view's top-left corner, from the GTK
    toolkit (Linux), or None where it is not available (the JS estimate is
    used then). Runs on the GTK main thread; bounded to 2 s."""
    if not sys.platform.startswith("linux"):
        return None
    try:
        from gi.repository import GLib
    except Exception:
        return None
    native = getattr(window, "native", None)
    widget = getattr(native, "webview", None) or native
    if widget is None or not hasattr(widget, "get_window"):
        return None
    result: dict = {}
    done = threading.Event()

    def read() -> bool:
        try:
            gdk_window = widget.get_window()
            if gdk_window is not None:
                origin = gdk_window.get_origin()
                # PyGObject: (x, y) or (ok, x, y) depending on the GDK version.
                xy = tuple(origin)[-2:]
                alloc = widget.get_allocation() if widget is not native else None
                dx, dy = (alloc.x, alloc.y) if alloc is not None else (0, 0)
                result["xy"] = (int(xy[0]) + dx, int(xy[1]) + dy)
        except Exception:
            pass
        finally:
            done.set()
        return False

    GLib.idle_add(read)
    done.wait(2.0)
    return result.get("xy")


def main():
    if len(sys.argv) < 2:
        print("Usage: python child.py <config.json>", file=sys.stderr)
        sys.exit(2)

    cfg_path = Path(sys.argv[1])
    cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
    token: str = cfg["token"]

    html: Optional[str] = cfg.get("html") or ""
    url: Optional[str] = cfg.get("url")
    folder: Optional[str] = cfg.get("folder")
    title: str = cfg.get("title", "Window")
    x: Optional[int] = cfg.get("x")
    y: Optional[int] = cfg.get("y")
    width: int = int(cfg.get("width", 600))
    height: int = int(cfg.get("height", 400))
    icon: Optional[str] = cfg.get("icon")
    use_inner_size: bool = bool(cfg.get("use_inner_size", False))
    title_bar_style: str = cfg.get("title_bar_style", "default")

    # Track when the page is loaded so JS execution succeeds
    window_ready = threading.Event()

    control_socket = _listen()

    # Inline HTML and folders get a server of their own; the window points to it
    if not url:
        content_socket = _listen()
        content_url = f"http://127.0.0.1:{content_socket.getsockname()[1]}/"
        _serve(_content_app(html_content=html, folder_path=folder), content_socket)

    # Create window
    if url:
        window = webview.create_window(
            title,
            url=url,
            width=width,
            height=height,
            x=x,
            y=y,
            confirm_close=False,
            text_select=True,
            background_color="#FFFFFF",
        )
    elif folder:
        resolved_url = f"{content_url}index.html"
        window = webview.create_window(
            title,
            url=resolved_url,
            width=width,
            height=height,
            x=x,
            y=y,
            confirm_close=False,
            text_select=True,
            background_color="#FFFFFF",
        )
    else:
        window = webview.create_window(
            title,
            url=content_url,
            width=width,
            height=height,
            x=x,
            y=y,
            confirm_close=False,
            text_select=True,
            background_color="#FFFFFF",
        )

    def _on_loaded():
        window_ready.set()

    window.events.loaded += _on_loaded  # type: ignore[attr-defined]

    _serve(_control_app(window, window_ready, token), control_socket)

    def _on_shown():
        # Startup info for the parent. Not earlier: without a display or a GUI
        # toolkit, webview.start() fails and there is no window to report.
        port = control_socket.getsockname()[1]
        print(json.dumps({"pid": os.getpid(), "port": port}), flush=True)

    window.events.shown += _on_shown  # type: ignore[attr-defined]

    # Start GUI (blocking)
    webview.start(debug=os.environ.get("CUA_BENCH_UI_DEBUG", "false").lower() in ("true", "1"))


if __name__ == "__main__":
    main()

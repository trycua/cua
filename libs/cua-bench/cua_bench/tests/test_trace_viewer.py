"""`cb trace` pages are self-contained and treat trace content as untrusted data."""

import base64
import http.client
import io
import json
import re
import shutil
import subprocess
import threading
import urllib.parse
from html.parser import HTMLParser
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_bench.cli.commands import trace
from datasets import Dataset, Features
from datasets import Image as HFImage
from datasets import Sequence, Value
from PIL import Image

WWW = Path(trace.__file__).resolve().parents[2] / "www"
ASSETS = ["trace_viewer.html", "trace_viewer.css", "trace_viewer.js", "trajectory_index.css"]
PAYLOADS = [
    "</script><img src=x onerror=alert(1)>",
    "</SCRIPT ><script>alert(1)</script>",
    "<!--<script>",
    '"; alert(1); //',
    "'\"&lt;/script&gt;&amp;",
    "line\u2028and\u2029paragraph",
    "__TRACE_ROWS__ __TRACE_DATA__ __SCRIPT_URL__ __STYLE_URL__",
    "__PATH__ __ROWS__ __ROW_META__ __ROW_DATA__ __UNKNOWN__",
    r"\1 \g<0> \u003c/script\u003e",
]


class Page(HTMLParser):
    """Every tag of a page, and the text of its JSON data blocks."""

    def __init__(self, html):
        super().__init__()
        self.tags = []
        self.blocks = []
        self._in_block = False
        self.feed(html)
        self.close()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        self.tags.append((tag, attrs))
        self._in_block = tag == "script" and attrs.get("type") == "application/json"
        if self._in_block:
            self.blocks.append("")

    def handle_data(self, data):
        if self._in_block:
            self.blocks[-1] += data

    def handle_endtag(self, tag):
        self._in_block = False

    def assets(self):
        for tag, attrs in self.tags:
            if tag == "script" and "src" in attrs:
                yield attrs["src"]
            if tag == "link" and attrs.get("rel") == "stylesheet":
                yield attrs["href"]


def _get(url):
    parts = urllib.parse.urlsplit(url)
    conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10)
    conn.request("GET", f"{parts.path}?{parts.query}")
    reply = conn.getresponse()
    body = reply.read()
    conn.close()
    return reply.status, reply.headers, body


def _serve(monkeypatch, command, identifier):
    """Run a `cb trace` command and fetch its page and assets while it serves."""
    opened = []
    seen = {}
    monkeypatch.setattr(trace.webbrowser, "open", opened.append)

    def while_serving(*args):
        seen["replies"] = [_get(opened[0])]
        seen["html"] = seen["replies"][0][2].decode("utf-8")
        for src in Page(seen["html"]).assets():
            seen["replies"].append(_get(urllib.parse.urljoin(opened[0], src)))
        return ""

    monkeypatch.setattr("builtins.input", while_serving)
    assert command(SimpleNamespace(identifier=str(identifier), port=0)) == 0
    return seen


def _save_trace(path, rows):
    features = Features(
        {
            "event_name": Value("string"),
            "data_json": Value("string"),
            "data_images": Sequence(HFImage()),
            "trajectory_id": Value("string"),
            "timestamp": Value("string"),
        }
    )
    defaults = {
        "event_name": "e",
        "data_json": "{}",
        "data_images": [],
        "trajectory_id": "t",
        "timestamp": "2026-01-01T00:00:00Z",
    }
    Dataset.from_list([{**defaults, **row} for row in rows], features=features).save_to_disk(
        str(path)
    )
    return path


def _assert_locked_down(headers):
    policies = headers.get_all("Content-Security-Policy")
    assert policies is not None and len(policies) == 1
    directives = [directive.split() for directive in policies[0].split(";")]
    policy = {name: sources for name, *sources in directives}
    assert len(policy) == len(directives)
    assert policy["default-src"] == ["'none'"]
    assert policy["script-src"] == ["'self'"]
    assert policy["style-src"] == ["'self'"]
    assert policy["connect-src"] == ["'self'"]
    for name in ("object-src", "base-uri", "form-action", "frame-ancestors"):
        assert policy[name] == ["'none'"]
    sources = {source for values in policy.values() for source in values}
    assert sources <= {"'none'", "'self'", "data:", "blob:"}
    assert headers.get_all("X-Content-Type-Options") == ["nosniff"]
    assert headers.get_all("Referrer-Policy") == ["no-referrer"]


@pytest.mark.parametrize("name", ASSETS)
def test_assets_reference_no_other_host(name):
    text = (WWW / name).read_text(encoding="utf-8")
    assert not re.search(r"https?:|wss?:|[\"'(=]\s*//\w|@import|andypf", text, re.I)


def test_template_works_without_inline_script_or_style():
    template = (WWW / "trace_viewer.html").read_text(encoding="utf-8")
    for tag, attrs in Page(template).tags:
        assert tag != "style" and "style" not in attrs
        assert not [name for name in attrs if name.startswith("on")]
        assert tag != "script" or "src" in attrs or attrs["type"] == "application/json"


def test_viewer_script_never_parses_trace_content_as_page_markup():
    script = (WWW / "trace_viewer.js").read_text(encoding="utf-8")
    sinks = r"innerHTML|outerHTML|insertAdjacentHTML|document\.write|createContextualFragment"
    assert not re.search(sinks + r"|\beval\(|new Function|setHTMLUnsafe|srcdoc", script)


def test_view_page_and_assets_are_served_under_the_policy(monkeypatch, tmp_path):
    seen = _serve(monkeypatch, trace.cmd_view, _save_trace(tmp_path / "t", [{}]))
    assert [status for status, _, _ in seen["replies"]] == [200, 200, 200]
    for _, headers, _ in seen["replies"]:
        _assert_locked_down(headers)
    _, css, js = seen["replies"]
    assert css[1]["Content-Type"] == trace.CSS
    assert css[2] == (WWW / "trace_viewer.css").read_bytes()
    assert js[1]["Content-Type"] == trace.JAVASCRIPT
    assert js[2] == (WWW / "trace_viewer.js").read_bytes()


def test_trajectory_index_is_served_under_the_policy(monkeypatch, tmp_path):
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
    logs = tmp_path / "cua-bench/runs/run1/<b>_v0/task_0_agent_logs/trajectories"
    for name in ("s1", "<img src=x onerror=alert(1)>"):
        (logs / name).mkdir(parents=True)
    seen = _serve(monkeypatch, trace.cmd_traj, "run1")
    assert [status for status, _, _ in seen["replies"]] == [200, 200]
    for _, headers, _ in seen["replies"]:
        _assert_locked_down(headers)
    tags = Page(seen["html"]).tags
    assert not {"script", "style", "img", "b"} & {tag for tag, _ in tags}
    assert not [attrs for _, attrs in tags if "style" in attrs]


@pytest.mark.parametrize(
    "method, target, host, status",
    [
        ("GET", "/", None, 401),
        ("GET", "/missing?token={token}", None, 404),
        ("GET", "/", "evil.test", 403),
        ("OPTIONS", "/", None, 200),
        ("POST", "/", None, 501),
    ],
)
def test_every_other_response_has_the_policy(method, target, host, status):
    httpd = trace._TraceServer()
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    try:
        conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=10)
        headers = {"Host": host} if host else {}
        conn.request(method, target.format(token=httpd.token), headers=headers)
        reply = conn.getresponse()
        assert reply.status == status
        _assert_locked_down(reply.headers)
        conn.close()
    finally:
        httpd.shutdown()
        httpd.server_close()


@pytest.mark.parametrize("payload", PAYLOADS)
def test_trace_fields_cannot_leave_their_data_block(monkeypatch, tmp_path, payload):
    data = {payload: [payload, {"snapshot": payload}]}
    rows = [
        {
            "event_name": payload,
            "trajectory_id": payload,
            "timestamp": payload,
            "data_json": json.dumps(data, ensure_ascii=False),
        },
        {"data_json": payload},
    ]
    clean = _serve(monkeypatch, trace.cmd_view, _save_trace(tmp_path / "clean", [{}, {}]))
    seen = _serve(monkeypatch, trace.cmd_view, _save_trace(tmp_path / "t", rows))
    page, expected = Page(seen["html"]), Page(clean["html"])

    # Same elements as a harmless trace: nothing in a value became markup.
    assert [tag for tag, _ in page.tags] == [tag for tag, _ in expected.tags]
    assert seen["html"].count("</script") == clean["html"].count("</script")
    assert not re.search("[<>&\u2028\u2029]", "".join(page.blocks))

    # And the values arrive exactly, with no placeholder in them expanded.
    header, first, second = map(json.loads, page.blocks)
    assert header == {"name": "t", "path": str(tmp_path / "t")}
    meta = {"event_name": payload, "timestamp": payload, "trajectory_id": payload}
    assert first == {"meta": meta, "data": data, "images": []}
    assert second["data"] == payload


def test_trace_path_cannot_leave_its_data_block(monkeypatch, tmp_path):
    name = "<img src=x onerror=alert(1)> __TRACE_ROWS__"
    seen = _serve(monkeypatch, trace.cmd_view, _save_trace(tmp_path / name, [{}]))
    assert "onerror=alert(1)>" not in seen["html"]
    header = json.loads(Page(seen["html"]).blocks[0])
    assert header == {"name": name, "path": str(tmp_path / name)}


def test_values_browsers_cannot_parse_are_shown_as_text(monkeypatch, tmp_path):
    deep = "[" * 100_000 + "]" * 100_000
    rows = [{"data_json": '{"a": [NaN, -Infinity, 1e999, 1.5]}'}, {"data_json": deep}]
    seen = _serve(monkeypatch, trace.cmd_view, _save_trace(tmp_path / "t", rows))

    def reject(constant):
        raise AssertionError(constant)

    _, first, second = (json.loads(b, parse_constant=reject) for b in Page(seen["html"]).blocks)
    assert first["data"] == {"a": ["nan", "-inf", "inf", 1.5]}
    assert second["data"] == deep


def test_images_are_embedded_in_their_row(monkeypatch, tmp_path):
    shots = [Image.new("RGB", (4, 3)), Image.new("RGB", (5, 3))]
    rows = [{}, {"data_images": shots}]
    seen = _serve(monkeypatch, trace.cmd_view, _save_trace(tmp_path / "t", rows))
    _, first, second = map(json.loads, Page(seen["html"]).blocks)
    assert first["images"] == [] and len(second["images"]) == 2
    assert all(src.startswith("data:image/png;base64,") for src in second["images"])


def _encoded(image, **options):
    out = io.BytesIO()
    image.save(out, **options)
    return out.getvalue()


def _shown(monkeypatch, path):
    """The bytes of every image on the page of the trace at ``path``."""
    seen = _serve(monkeypatch, trace.cmd_view, path)
    images = [src for block in Page(seen["html"]).blocks[1:] for src in json.loads(block)["images"]]
    prefix = "data:image/png;base64,"
    assert all(src.startswith(prefix) for src in images)
    return [base64.b64decode(src.removeprefix(prefix)) for src in images]


def test_png_screenshots_are_shown_as_stored_without_decoding(monkeypatch, tmp_path):
    # No compression: encoding these again would give other bytes.
    shots = [
        _encoded(Image.new(mode, (40, 30), "teal"), format="PNG", compress_level=0)
        for mode in ("RGB", "RGBA")
    ]
    rows = [{"data_images": [{"bytes": shot, "path": None} for shot in shots]}, {}]
    path = _save_trace(tmp_path / "t", rows)

    def decode(*args, **kwargs):
        raise AssertionError("decoded a stored PNG")

    monkeypatch.setattr(HFImage, "decode_example", decode)
    assert _shown(monkeypatch, path) == shots


def test_other_images_are_converted_to_upright_png(monkeypatch, tmp_path):
    exif = Image.Exif()
    exif[274] = 6  # Orientation: turn 90 degrees to show it upright.
    wide = Image.new("RGB", (40, 30), "teal")
    stored = [
        _encoded(wide, format="JPEG"),
        _encoded(wide, format="JPEG", exif=exif),
        _encoded(wide, format="PNG", exif=exif),
    ]
    rows = [{"data_images": [{"bytes": data, "path": None} for data in stored]}]
    shown = _shown(monkeypatch, _save_trace(tmp_path / "t", rows))
    images = [Image.open(io.BytesIO(data)) for data in shown]
    assert [(image.format, image.size) for image in images] == [
        ("PNG", (40, 30)),
        ("PNG", (30, 40)),
        ("PNG", (30, 40)),
    ]


def test_an_unreadable_image_does_not_hide_the_trace(monkeypatch, tmp_path):
    good = _encoded(Image.new("RGB", (4, 3)), format="PNG")
    rows = [{"data_images": [{"bytes": data, "path": None} for data in (b"not an image", good)]}]
    assert _shown(monkeypatch, _save_trace(tmp_path / "t", rows)) == [good]


def test_template_is_filled_in_one_pass_and_unknown_names_fail():
    assert trace._fill_template("__A__ __B_C__", {"A": "__B_C__", "B_C": "x"}) == "__B_C__ x"
    with pytest.raises(KeyError):
        trace._fill_template("__A__", {})


#: Just enough of a page for the viewer: elements, their classes and children.
PAGE = r"""
class Element {
  constructor(tag) {
    Object.assign(this, { tag, className: '', dataset: {}, style: {}, children: [] });
    Object.assign(this, { listeners: {}, checked: true, textContent: '' });
    Object.assign(this, { naturalWidth: 100, naturalHeight: 100 });
    Object.assign(this, { clientWidth: 100, clientHeight: 100, complete: true });
    const names = () => this.className.split(' ').filter(Boolean);
    this.classList = {
      contains: (name) => names().includes(name),
      add: (name) => (this.className += ' ' + name),
    };
  }
  append(...nodes) {
    for (const node of nodes) {
      if (node instanceof Element) node.parentElement = this;
      this.children.push(node);
    }
  }
  appendChild(node) { this.append(node); }
  replaceChildren() { this.children = []; }
  remove() {
    this.parentElement.children = this.parentElement.children.filter((el) => el !== this);
  }
  all() {
    const nodes = this.children.filter((el) => el instanceof Element);
    return nodes.flatMap((el) => [el, ...el.all()]);
  }
  querySelectorAll(selector) {
    const classes = selector.split(', ').map((part) => part.slice(1));
    return this.all().filter((el) => classes.some((name) => el.classList.contains(name)));
  }
  getAttribute(name) { return this.dataset[name.slice(5)]; }
  addEventListener(name, call) { (this.listeners[name] ??= []).push(call); }
  scrollIntoView() {}
}
const ids = {};
const byId = (id) => (ids[id] ??= new Element(id));
const blocks = ROWS.map((row) => ({ textContent: JSON.stringify(row) }));
byId('trace-data').textContent = '{"name": "n", "path": "p"}';
const images = () => byId('rows').all().filter((el) => el.tag === 'img');
const listeners = {};
const listen = (name, call) => (listeners[name] ??= []).push(call);
globalThis.window = { addEventListener: listen };
globalThis.document = {
  getElementById: byId,
  createElement: (tag) => new Element(tag),
  createDocumentFragment: () => new Element('fragment'),
  addEventListener: listen,
  querySelectorAll(selector) {
    if (selector === 'script.trace-row') return blocks;
    if (selector === 'tbody tr') return byId('rows').children;
    const row = /data-row="(\d+)"/.exec(selector);
    return images().filter((img) => !row || String(img.dataset.row) === row[1]);
  },
  querySelector(selector) { return this.querySelectorAll(selector)[0]; },
};
// A snapshot's "HTML" is the label of its only box.
globalThis.DOMParser = class {
  parseFromString(label) {
    const attributes = { 'aria-label': label, 'data-bbox-width': '10', 'data-bbox-height': '10' };
    const box = {
      children: [],
      hasAttribute: (name) => name in attributes,
      getAttribute: (name) => attributes[name] ?? null,
    };
    return { querySelector: () => ({ getAttribute: () => null, querySelectorAll: () => [box] }) };
  }
};
const image = byId('overlayImg');
const labels = () =>
  byId('overlayImgContainer').querySelectorAll('.overlay-label').map((el) => el.textContent);
const press = (key) =>
  listeners.keydown.forEach((call) => call({ key, preventDefault() {} }));
"""


@pytest.mark.skipif(not shutil.which("node"), reason="needs node")
def test_full_screen_progress_width_tracks_single_event_trajectory():
    rows = json.dumps(
        [
            {"meta": {"trajectory_id": tid, "timestamp": t}, "data": {}, "images": [str(t)]}
            for tid, t in [("a", 0), ("a", 1000), ("b", 2000)]
        ]
    )
    steps = """
    image.clientWidth = 560;
    listeners.click.forEach((call) => call({ target: images()[1] }));
    const progress = byId('progressWrap');
    const widths = [progress.style.width];
    image.complete = false;
    press('ArrowDown');
    image.clientWidth = 360;
    image.complete = true;
    image.onload();
    console.log(JSON.stringify([...widths, progress.style.width]));
    """
    source = f"const ROWS = {rows};\n{PAGE}\n{(WWW / 'trace_viewer.js').read_text()}\n{steps}"
    done = subprocess.run(["node", "-"], input=source, capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    assert json.loads(done.stdout) == ["560px", "360px"]


@pytest.mark.skipif(not shutil.which("node"), reason="needs node")
def test_full_screen_boxes_belong_to_the_image_shown():
    def row(html=None):
        data = {"snapshot": {"windows": [{"html": html}]}} if html else {}
        return {"meta": {}, "data": data, "images": ["data:image/png;base64,"]}

    steps = """
    const shown = [];
    images()[0].classList.add('trace-img');
    listeners.click.forEach((call) => call({ target: images()[0] }));
    shown.push(labels());
    press('ArrowDown');           // a row without a snapshot
    shown.push(labels());
    press('ArrowUp');
    image.complete = false;       // the next image is still loading
    press('ArrowDown');
    shown.push(labels());
    image.complete = true;
    if (image.onload) image.onload();
    shown.push(labels());
    press('ArrowDown');
    shown.push(labels());
    console.log(JSON.stringify(shown));
    """
    rows = json.dumps([row("Save"), row(), row("Open")])
    source = f"const ROWS = {rows};\n{PAGE}\n{(WWW / 'trace_viewer.js').read_text()}\n{steps}"
    done = subprocess.run(["node", "-"], input=source, capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    assert json.loads(done.stdout) == [["Save"], [], [], [], ["Open"]]

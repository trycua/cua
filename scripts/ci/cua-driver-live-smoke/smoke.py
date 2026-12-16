#!/usr/bin/env python3
"""Live smoke for the cua-driver agent loop on a real desktop.

Starts a cua-driver daemon, talks MCP to it over `cua-driver mcp`, opens the
fixture window (GTK3 on Linux, WinForms on Windows) and checks:

  * get_window_state's default (lean) output and `full_output: true`,
  * the act-by-element_token loop (snapshot, click a token, fresh snapshot),
  * `since` (a diff against an earlier snapshot, and `no change`),
  * run_steps (one batch with an end-of-batch observation),
  * run_script (listed by default; a script loop clicks by token; no I/O),
  * set_value on a drop-down combo box and on an editable combo box,
  * set_value on a multiline native edit (Windows): the row lists set_value
    and the app's TextChanged handler sees the lines; on a 3-character text
    box a longer value is refused as write_not_applied, not reported as set,
  * set_value in the foreground on a combo box with no options (Linux) is
    refused as option_not_found and leaves no popup behind,
  * display_only previews (and plain screenshot-only reads) keep the agent's
    element tokens valid,
  * with --check-live, the experimental stdio host can publish a preview,
    click exactly once and revoke both view and preview access.

Also checked: an element_token alone (no pid) acts and a stale one is
refused as `stale_element_token`. Those are required: each is `pass` or
`fail`. set_value on combo boxes (including delivery_mode foreground and an
unknown option) is required on the platforms in COMBO_HARD and best effort
elsewhere, where it is `pass`, `not_possible` (the driver refused with an
explicit error) or `bug` (the driver claimed success, or failed internally
after acting, and the app's change handler never saw the value).

Writes results.json, summary.md and the raw responses to --out, and appends
summary.md to $GITHUB_STEP_SUMMARY when set. Exits 1 when any check fails.
"""

import argparse
import base64
import contextlib
import csv
import errno
import json
import os
import queue
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
TITLE = "Cua Live Smoke"
WINDOWS = sys.platform == "win32"

# Row roles, matched against the role words before the quoted name. AT-SPI
# names a GtkEntry `text` and a label `label`; UIA calls a text box `Edit`
# and a label `Text`.
BUTTON = r"(push )?button"
ENTRY = r"edit" if WINDOWS else r"text|entry"
COMBO = r"combo ?box"
# Platforms where set_value on a combo box must reach the app's change
# handler: a failure there fails the job instead of being recorded.
COMBO_HARD = WINDOWS or sys.platform.startswith("linux")


class Mcp:
    """Line-delimited JSON-RPC over the stdio of `cua-driver mcp`."""

    def __init__(self, driver, socket, env, log, *, live_pid=None, private_xvfb=False, foreground=False):
        command = ["mcp", "--socket", socket] if live_pid is None else ["live", "--pid", str(live_pid)]
        if private_xvfb:
            command.append("--private-xvfb")
        if foreground:
            command.append("--foreground")
        self.proc = subprocess.Popen(
            [driver, *command],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=log,
            env=env,
            text=True,
            encoding="utf-8",
        )
        self.lines = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
        self.next_id = 1

    def _read(self):
        for line in self.proc.stdout:
            self.lines.put(line)

    def request(self, method, params, timeout=120):
        rid = self.next_id
        self.next_id += 1
        self.proc.stdin.write(
            json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
            + "\n"
        )
        self.proc.stdin.flush()
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError(f"{method} timed out after {timeout}s")
            try:
                line = self.lines.get(timeout=left)
            except queue.Empty:
                continue
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if message.get("id") == rid:
                return message

    def close(self):
        try:
            self.proc.stdin.close()
            self.proc.wait(timeout=10)
        except Exception:
            self.proc.kill()


class Call:
    def __init__(self, tool, args, message):
        self.tool = tool
        self.args = args
        result = message.get("result") or {}
        error = message.get("error")
        self.is_error = bool(error) or bool(result.get("isError"))
        self.structured = result.get("structuredContent") or {}
        self.text = "\n".join(
            part.get("text", "")
            for part in result.get("content") or []
            if part.get("type") == "text"
        )
        if error:
            self.text = json.dumps(error)
        self.size = len(self.text) + len(json.dumps(self.structured))

    def first_line(self):
        return (self.text.strip().splitlines() or [""])[0][:300]


class Smoke:
    def __init__(self, mcp, out, open_session=None):
        self.mcp = mcp
        self.out = out
        # Opens another initialized MCP session (its own session id) on the daemon.
        self.open_session = open_session
        self.results = []
        self.calls = []
        self.pid = None
        self.window_id = None

    def call(self, tool, args, timeout=120):
        message = self.mcp.request(
            "tools/call", {"name": tool, "arguments": args}, timeout=timeout
        )
        result = Call(tool, args, message)
        self.calls.append(
            {
                "tool": tool,
                "args": args,
                "is_error": result.is_error,
                "text": result.text[:4000],
                "structured": result.structured,
            }
        )
        return result

    def record(self, check, status, evidence):
        self.results.append({"check": check, "status": status, "evidence": evidence})
        print(f"[{status.upper()}] {check}: {evidence}", flush=True)

    def read(self, **extra):
        args = {"pid": self.pid, "window_id": self.window_id}
        args.update(extra)
        return self.call("get_window_state", args)

    def wait_for_text(self, needle, timeout=10):
        """Fresh full reads until `needle` shows up; returns the last read."""
        deadline = time.monotonic() + timeout
        while True:
            state = self.read()
            if needle in tree(state):
                return state
            if time.monotonic() >= deadline:
                return state
            time.sleep(0.5)


def tree(state):
    return state.structured.get("tree_markdown") or state.text


def rows(markdown):
    for line in markdown.splitlines():
        match = re.match(r"\s*-\s*\[(\d+)\]\s*(.*)", line)
        if match:
            yield int(match.group(1)), match.group(2)


def find_row(markdown, role, label=None, after=None):
    """Index of the first row whose role fully matches `role` (regex) and
    whose text contains `label`, optionally only rows after index `after`."""
    for index, text in rows(markdown):
        if after is not None and index <= after:
            continue
        row_role = re.split(r'["\[]', text, maxsplit=1)[0].strip()
        if not re.fullmatch(role, row_role, re.IGNORECASE):
            continue
        if label is None or label.lower() in text.lower():
            return index
    return None


def first(*values):
    return next((v for v in values if v is not None), None)


def token(state, index):
    return f"{state.structured['snapshot_id']}:{index}"


def start_daemon(driver, socket, env, log):
    daemon = subprocess.Popen(
        [driver, "serve", "--socket", socket, "--no-permissions-gate", "--no-overlay"],
        stdin=subprocess.DEVNULL,
        stdout=log,
        stderr=log,
        env=env,
    )
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if daemon.poll() is not None:
            raise RuntimeError(f"daemon exited with {daemon.returncode} during startup")
        probe = subprocess.run(
            [driver, "--socket", socket, "call", "get_config", "{}"],
            capture_output=True,
            env=env,
        )
        if probe.returncode == 0:
            return daemon
        time.sleep(1)
    raise RuntimeError("daemon did not answer get_config within 90 s")


def start_fixture(log):
    if WINDOWS:
        command = [
            "powershell.exe", "-NoProfile", "-STA", "-ExecutionPolicy", "Bypass",
            "-File", str(HERE / "fixture_winforms.ps1"),
        ]
        return subprocess.Popen(
            command, stdout=log, stderr=log, creationflags=0x08000000  # CREATE_NO_WINDOW
        )
    return subprocess.Popen(
        ["/usr/bin/python3", str(HERE / "fixture_gtk3.py")], stdout=log, stderr=log
    )


def find_window(smoke, pid, *, process=None):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            raise RuntimeError(f"fixture process {pid} exited with {process.returncode} before opening a window")
        listed = smoke.call("list_windows", {"pid": pid})
        for window in listed.structured.get("windows") or []:
            if window.get("pid") == pid and TITLE in (window.get("title") or ""):
                return window["window_id"]
        time.sleep(1)
    raise RuntimeError(f"no '{TITLE}' window for pid {pid} within 60 s")


def run_checks(smoke):
    # Wait until the accessibility tree is populated.
    deadline = time.monotonic() + 60
    while True:
        lean = smoke.read()
        if find_row(tree(lean), BUTTON, "Increment") is not None:
            break
        if time.monotonic() >= deadline:
            raise RuntimeError("fixture tree never showed the Increment button:\n" + lean.text[:3000])
        time.sleep(1)
    print("---- lean tree ----\n" + tree(lean) + "\n-------------------", flush=True)

    # 1. Lean default.
    s = lean.structured
    problems = []
    if lean.is_error:
        problems.append("call failed: " + lean.first_line())
    if s.get("tree_format") != "markdown":
        problems.append(f"tree_format={s.get('tree_format')!r}")
    if "elements" in s:
        problems.append("structured `elements` present")
    if not s.get("snapshot_id"):
        problems.append("no snapshot_id")
    if "element_token for row [N]" not in lean.text:
        problems.append("no element_token hint in the text block")
    smoke.record(
        "get_window_state default is lean",
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"tree_format=markdown, no `elements`, snapshot_id={s.get('snapshot_id')}, "
        f"{lean.size} chars",
    )

    # 2. full_output: true.
    full = smoke.read(full_output=True)
    f = full.structured
    elements = f.get("elements") or []
    problems = []
    if full.is_error:
        problems.append("call failed: " + full.first_line())
    if not elements:
        problems.append("no `elements`")
    elif not any(e.get("element_token") for e in elements):
        problems.append("`elements` carry no element_token")
    if not f.get("tree_markdown"):
        problems.append("no tree_markdown")
    if full.size <= lean.size:
        problems.append(f"full ({full.size} chars) not larger than lean ({lean.size})")
    smoke.record(
        "get_window_state full_output:true returns the full tree",
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"{len(elements)} elements + tree_markdown, {full.size} chars vs lean {lean.size} "
        f"({full.size / max(lean.size, 1):.1f}x)",
    )

    # 3. Act by element_token, verify with a fresh snapshot.
    before = smoke.read()
    increment = find_row(tree(before), BUTTON, "Increment")
    click_args = {"pid": smoke.pid, "element_token": token(before, increment)}
    click = smoke.call("click", click_args)
    after = smoke.wait_for_text("Count: 1")
    if click.is_error:
        smoke.record("act by element_token (click) + fresh snapshot", "fail",
                     f"click {json.dumps(click_args)} -> {click.first_line()}")
    elif "Count: 1" not in tree(after):
        smoke.record("act by element_token (click) + fresh snapshot", "fail",
                     f"click ok ({click.first_line()}) but fresh snapshot lacks 'Count: 1'")
    else:
        smoke.record("act by element_token (click) + fresh snapshot", "pass",
                     f"click element_token={click_args['element_token']} -> fresh snapshot "
                     f"{after.structured.get('snapshot_id')} shows 'Count: 1'")

    # 4. since: diff against the pre-click snapshot, then `no change`.
    since_id = before.structured["snapshot_id"]
    diff = smoke.read(since=since_id)
    d = diff.structured
    diff_text = d.get("tree_diff") or ""
    problems = []
    if diff.is_error:
        problems.append("call failed: " + diff.first_line())
    if d.get("since_status") != "diff":
        problems.append(f"since_status={d.get('since_status')!r}")
    if "Count: 1" not in diff_text:
        problems.append("diff does not mention 'Count: 1'")
    if "tree_markdown" in d:
        problems.append("diff read still carries the full tree_markdown")
    still = smoke.read(since=d.get("snapshot_id") or "")
    if still.structured.get("since_status") != "no_change":
        problems.append(
            f"second read since={d.get('snapshot_id')} gave "
            f"since_status={still.structured.get('since_status')!r}, expected 'no_change'"
        )
    smoke.record(
        "since returns a diff, then no_change",
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"since={since_id}: diff_counts={d.get('diff_counts')}, {diff.size} chars vs "
        f"full read {after.size}; repeat read: no_change",
    )

    # 5. run_steps: set a field, click Apply, click Increment, observe once.
    state = smoke.read()
    md = tree(state)
    targets = {
        "entry": first(find_row(md, ENTRY, "Name field"), find_row(md, ENTRY)),
        "apply": find_row(md, BUTTON, "Apply"),
        "increment": find_row(md, BUTTON, "Increment"),
    }
    if None in targets.values():
        smoke.record("run_steps batch", "fail", f"fixture rows not found: {targets}")
    else:
        batch_args = {
            "steps": [
                {"tool": "set_value", "args": {"pid": smoke.pid, "element_token": token(state, targets["entry"]), "value": "Ada"}},
                {"tool": "click", "args": {"pid": smoke.pid, "element_token": token(state, targets["apply"])}},
                {"tool": "click", "args": {"pid": smoke.pid, "element_token": token(state, targets["increment"])}},
            ],
            "observe": {"pid": smoke.pid, "window_id": smoke.window_id},
        }
        batch = smoke.call("run_steps", batch_args)
        b = batch.structured
        observed = ((b.get("observation") or {}).get("state") or {}).get("tree_markdown") or ""
        problems = []
        if batch.is_error or not b.get("ok"):
            problems.append(f"batch failed: {json.dumps(b.get('steps'))[:600]} {batch.first_line()}")
        if b.get("executed") != 3:
            problems.append(f"executed={b.get('executed')}")
        if not (b.get("observation") or {}).get("ok"):
            problems.append("no observation")
        lagged = [n for n in ("Applied: Ada", "Count: 2") if n not in observed]
        if lagged and not problems:
            fresh = smoke.wait_for_text("Count: 2")
            missing = [n for n in lagged if n not in tree(fresh)]
            if missing:
                problems.append(f"neither the observation nor a fresh read shows {missing}")
        smoke.record(
            "run_steps batch (set_value + 2 clicks + observe)",
            "fail" if problems else "pass",
            "; ".join(problems)
            or "3/3 steps ok; "
            + ("observation shows 'Applied: Ada' and 'Count: 2'" if not lagged
               else f"observation lagged on {lagged}, fresh read confirms"),
        )

    # 6. set_value on combo boxes.
    combo_check(smoke, "Color", "Blue", editable=False)
    combo_check(smoke, "Size", "Large", editable=True)
    unknown_option_check(smoke)
    if WINDOWS:
        multiline_edit_check(smoke)
        limited_edit_check(smoke)

    # 7. element_token alone, no pid: the token names its pid.
    token_without_pid_check(smoke)

    # 7a. display_only previews leave the agent's snapshot alone.
    display_only_check(smoke)

    # 7b. Lean-read ergonomics from the v035 bench: since:"latest", a bare row
    # number as element_token (one read only), run_steps observe:true,
    # zoom x/y/width/height.
    lean_read_ergonomics_check(smoke)

    # 7c. The pre-0.35 name run_actions still runs, unlisted, with a note.
    renamed_tool_alias_check(smoke)

    # 7d. run_script is on by default: listed, runs a loop, has no I/O.
    run_script_check(smoke)

    # 8. The drop-down combo with delivery_mode foreground (last because a
    # broken route may leave a popup open), then a click by token must still
    # land, which it does not while a popup holds the pointer grab.
    state = smoke.read()
    combo = find_row(tree(state), COMBO, "Color")
    status, evidence = set_value_attempt(
        smoke, state, combo, "Color", "Green", delivery_mode="foreground"
    )
    if status == "pass":
        landed, detail = click_still_lands(smoke)
        if not landed:
            status = "bug"
        evidence += "; " + detail
    smoke.record(
        "set_value on the drop-down combo box with delivery_mode foreground",
        hard(status),
        evidence,
    )

    # 9. A combo box with no options, through the foreground popup fallback.
    if not WINDOWS:
        empty_combo_check(smoke)


def hard(status):
    """A combo-box status under COMBO_HARD: anything but pass fails."""
    return "fail" if COMBO_HARD and status != "pass" else status


def count_value(markdown):
    match = re.search(r"Count: (\d+)", markdown)
    return int(match.group(1)) if match else None


PREVIEW = {"uri": "cua://live/preview"}


def preview_image(live, window):
    deadline = time.monotonic() + 10
    while True:
        image = live.request("resources/read", PREVIEW)
        if image.get("error", {}).get("code") != -32002 or time.monotonic() >= deadline:
            break
        time.sleep(0.1)
    frame, = image["result"]["contents"]
    meta = frame["_meta"]
    if not frame["blob"] or not meta["display_only"] or meta["window"] != window:
        raise RuntimeError("missing or misdirected preview")
    return frame["blob"]


def computer(live, args, *, refusal=None, check_frame=False):
    message = live.request("tools/call", {"name": "computer", "arguments": args})
    reply = Call("computer", args, message)
    if reply.is_error != bool(refusal) or (refusal and refusal not in reply.text):
        raise RuntimeError(f"unexpected reply: {reply.text[:300].replace(chr(10), ' ')}")
    view = message["result"]["_meta"]["ai.cua/live"]
    if check_frame:
        frame, = (part for part in message["result"]["content"] if part["type"] == "image")
        for encoded in (frame["data"], preview_image(live, view["window"])):
            subprocess.run(
                ["/usr/bin/python3", str(HERE / "fixture_gtk3.py"), "--check-frame"],
                input=base64.b64decode(encoded), check=True, timeout=10,
            )
    return view


def live_host_check(smoke):
    """Use the existing daemon as an independent witness of the live host's input."""
    check = "live preview, one-use view and stop"
    before = count_value(tree(smoke.read()))
    if before is None:
        smoke.record(check, "fail", "missing initial count")
        return
    live = smoke.open_session(live_pid=smoke.pid)

    try:
        view = computer(live, {"window": smoke.window_id})
        sources = {"Windows Graphics Capture", "sampled"} if WINDOWS else {"XDamage"}
        if view["source"] not in sources or view["window"] != smoke.window_id:
            raise RuntimeError(f"unexpected stream: {view}")
        preview_image(live, view["window"])
        target = f"Count: {before + 1}"
        plan = {"view": view["view"], "actions": [{"click": "Increment"}, {"expect": target}]}
        if computer(live, plan)["completed"] != 2:
            raise RuntimeError("missing click or expectation receipt")
        fresh = computer(live, plan, refusal="stale or missing view")
        if fresh["attempted"] != 0:
            raise RuntimeError("reused view dispatched input")
        expected = before + 1
        if not WINDOWS:
            # Exercise the exact native GTK menu path on the new view.
            # Windows UIA can activate a window, so only a foreground
            # session may request that route on Windows.
            expected += 1
            target = f"Count: {expected}"
            menu = {"view": fresh["view"], "actions": [
                {"menu": ["Counter", "Add one"]}, {"expect": target},
            ]}
            if computer(live, menu)["completed"] != 2:
                raise RuntimeError("missing menu or expectation receipt")
        computer(live, {"stop": True})
        if live.request("resources/read", PREVIEW).get("error", {}).get("code") != -32002:
            raise RuntimeError("preview survived stop")
        after = count_value(tree(smoke.wait_for_text(target)))
        if after != expected:
            raise RuntimeError(f"expected independent count {expected}, got {after}")
        smoke.record(check, "pass", f"{view['source']}, {before} -> {after}")
    except Exception as error:  # noqa: BLE001 - report a failed row, without image data
        smoke.record(check, "fail", f"{type(error).__name__}: {error}")
    finally:
        live.close()


def xdo(*args):
    return subprocess.check_output(["xdotool", *map(str, args)], text=True, timeout=5).strip()


@contextlib.contextmanager
def browser_profile():
    # Chrome's network service can finish a profile write just after the
    # browser exits. Retry only this directory race, then surface failures.
    profile = tempfile.TemporaryDirectory(prefix="cua-live-chrome-")
    try:
        yield profile.name
    finally:
        for attempt in range(5):
            try:
                profile.cleanup()
                break
            except OSError as error:
                if error.errno != errno.ENOTEMPTY or attempt == 4:
                    raise
                time.sleep(0.1)


def ready_view(live, window, *labels, hint="", check=None):
    """Wait for one usable observation on busy desktops. Never retry input."""
    deadline = time.monotonic() + 20
    while True:
        args = {"window": window}
        message = live.request("tools/call", {"name": "computer", "arguments": args})
        reply = Call("computer", args, message)
        if check:
            check()
        if reply.is_error or time.monotonic() > deadline:
            raise RuntimeError(f"missing {labels or hint}: {reply.text[:300]}")
        indices = {name: find_row(reply.text, ".+", f'"{name}"') for name in labels}
        if hint in reply.text and None not in indices.values():
            return message["result"]["_meta"]["ai.cua/live"]["view"], indices
        time.sleep(0.15)


def covered_form_check(smoke):
    """A real browser under the GTK fixture, verified by the page and X11."""
    check = "Chromium covered form on private Xvfb"
    live = browser = None
    with browser_profile() as profile, (smoke.out / "chrome.log").open("wb") as chrome_log:
        try:
            browser = subprocess.Popen(
                ["google-chrome", "--force-renderer-accessibility", "--no-first-run",
                 "--disable-background-networking", "--disable-extensions",
                 f"--user-data-dir={profile}", f"--app={(HERE / 'covered-form.html').as_uri()}"],
                env=dict(os.environ, ACCESSIBILITY_ENABLED="1", NO_AT_BRIDGE="0"),
                stdout=subprocess.DEVNULL, stderr=chrome_log,
            )
            window = find_window(smoke, browser.pid, process=browser)
            xdo("windowsize", window, 820, 620, "windowmove", window, 60, 60)
            xdo("windowmove", smoke.window_id, 60, 60, "windowactivate", "--sync", smoke.window_id)
            if int(xdo("getwindowfocus")) != smoke.window_id:
                raise RuntimeError("GTK window could not take focus")
            pointer = xdo("getmouselocation")
            live = smoke.open_session(live_pid=browser.pid, private_xvfb=True)
            first, fields = ready_view(live, window, "Protected", "Record entry")
            # An intercepted select-all must not append text or submit.
            denied = computer(live, {"view": first, "actions": [
                {"set": {"row": fields["Protected"], "value": "Forbidden"}}, {"click": fields["Record entry"]},
            ]}, refusal="could not verify field focus or whole-field selection")
            if denied["unattempted"] != 1 or xdo("getwindowname", window) != TITLE:
                raise RuntimeError("continued after a refused edit")
            current, fields = ready_view(live, window, "Priority", "Stage", "Owner", "Record entry")
            result = computer(live, {"view": current, "actions": [
                {"click": fields["Priority"]}, {"set": {"row": fields["Stage"], "value": "reviewed"}},
                {"set": {"row": fields["Owner"], "value": "Ada_4"}}, {"click": fields["Record entry"]},
            ]})
            expected = f"{TITLE} | true | Reviewed | Ada_4 | Unchanged"
            if result["completed"] != 4 or xdo("getwindowname", window) != expected:
                raise RuntimeError("page did not confirm all four actions")
            blocked = computer(live, {"view": result["view"], "actions": [
                {"scroll": [100, 200, "down", 2]},
            ]}, refusal="private input target is covered")
            computer(live, {"view": blocked["view"], "actions": [
                {"scroll": [660, 200, "down", 2]},
            ]})
            if xdo("getwindowname", window) != f"{TITLE} | Scrolled":
                raise RuntimeError("page did not scroll under the exposed point")
            if int(xdo("getwindowfocus")) != smoke.window_id or pointer != xdo("getmouselocation"):
                raise RuntimeError("focus or pointer changed")
            smoke.record(check, "pass", "intercepted edit and covered wheel stopped, option, owner and scroll verified")
        except Exception as error:  # noqa: BLE001 - record a failed smoke row
            smoke.record(check, "fail", f"{type(error).__name__}: {error}")
        finally:
            if live:
                live.close()
            if browser and browser.poll() is None:
                browser.terminate()
                try:
                    browser.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    browser.kill()
                    browser.wait()


def covered_sheet_check(smoke, log):
    """Verify persisted cells independently of the driver's tree and key receipts."""
    check = "Calc under cover on private Xvfb"
    with tempfile.TemporaryDirectory(prefix="cua-live-sheet-") as tmp:
        root = Path(tmp)
        command = ["libreoffice", f"-env:UserInstallation={(root / 'profile').as_uri()}",
                   "--norestore", "--nologo", "--nofirststartwizard"]
        env = dict(os.environ, ACCESSIBILITY_ENABLED="1", NO_AT_BRIDGE="0", SAL_USE_VCLPLUGIN="gtk3")

        def convert(source, fmt):
            subprocess.run([*command, "--headless", "--convert-to", fmt, source],
                           cwd=root, env=env, stdout=log, stderr=log, check=True, timeout=40)

        try:
            source = root / "CuaLive.csv"
            convert(HERE / "covered-grid.fods", "ods")
            (root / "covered-grid.ods").rename(root / "CuaLive.ods")
            book = root / "CuaLive.ods"
            before = book.stat().st_mtime_ns
            app = subprocess.Popen([*command, book], env=env, start_new_session=True,
                                   stdout=log, stderr=log)
            live = None
            try:
                window = int(subprocess.check_output(
                    ["xdotool", "search", "--sync", "--onlyvisible", "--name", "CuaLive.ods.*Calc"],
                    text=True, timeout=30).splitlines()[0])
                pid = int(xdo("getwindowpid", window))
                xdo("windowsize", window, 1000, 720, "windowmove", window, 60, 60)
                live = smoke.open_session(live_pid=pid, foreground=True)
                current, _ = ready_view(live, window, hint='A1="Original"')
                # A different client switches tabs without changing the title.
                # The old address must never be used on the new sheet.
                xdo("windowactivate", "--sync", window, "key", "ctrl+Page_Down")
                time.sleep(0.25)
                computer(live, {"view": current, "actions": [
                    {"click": "A1"}, {"insert": "Wrong"}, {"key": "enter"},
                ]}, refusal="stale_element_token")
                ready_view(live, window, hint='Editor "=1+1"')
                msg = live.request("tools/call", {"name": "computer", "arguments": {}})
                match = re.search(r'\[(\d+)\] "Data"', Call("computer", {}, msg).text)
                if not match:
                    raise RuntimeError("missing Data tab")
                computer(live, {"view": msg["result"]["_meta"]["ai.cua/live"]["view"],
                                "actions": [{"click": int(match[1])}]})
                current, _ = ready_view(live, window, hint='A1="Original"')
                computer(live, {"view": current, "actions": [
                    {"click": "D2"}, {"insert": "First\tNext"}, {"key": "enter"},
                ]})
                live.close()
                live = smoke.open_session(live_pid=pid, private_xvfb=True)

                def check_desktop():
                    if int(xdo("getwindowfocus")) != smoke.window_id or pointer != xdo("getmouselocation"):
                        raise RuntimeError("focus or pointer changed")

                # Calc maps its frame early and can activate it again when
                # the spreadsheet loads. Set up the cover after startup.
                hint = "Spreadsheet. Current cell "
                ready_view(live, window, hint='D2="First"')
                for read in ({"image_only": True}, {"query": "File"}):
                    msg = live.request("tools/call", {"name": "computer", "arguments": read})
                    reply = Call("computer", read, msg)
                    if reply.is_error or hint in reply.text or 'D2="First"' in reply.text:
                        raise RuntimeError(f"grid context leaked into a filtered view: {reply.text[:300]}")
                xdo("windowmove", smoke.window_id, 60, 60, "windowactivate", "--sync", smoke.window_id)
                pointer = xdo("getmouselocation")
                check_desktop()
                for address, value in [("B2", "Near\tEast\nSouth\tWest"), ("BB41", "Far")]:
                    marker = 'E2="Next"' if address == "B2" else 'C3="West"'
                    current, _ = ready_view(live, window, hint=marker, check=check_desktop)
                    view = computer(live, {"view": current, "actions": [
                        {"click": address}, {"insert": value}, {"key": "enter"},
                    ]})
                    check_desktop()
                computer(live, {"view": view["view"], "actions": [{"shortcut": "save"}]})
                check_desktop()
                deadline = time.monotonic() + 5
                while before == book.stat().st_mtime_ns:
                    if time.monotonic() > deadline:
                        raise RuntimeError("workbook was not saved")
                    time.sleep(0.05)
            finally:
                if live:
                    live.close()
                if app.poll() is None:
                    os.killpg(app.pid, signal.SIGTERM)
                    try:
                        app.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        os.killpg(app.pid, signal.SIGKILL)
                        app.wait()
            convert(book, "csv")
            with source.open(encoding="utf-8", newline="") as file:
                rows = list(csv.reader(file))
            actual = {(r, c): v for r, row in enumerate(rows) for c, v in enumerate(row) if v}
            if actual != {
                (0, 0): "Original", (1, 3): "First", (1, 4): "Next",
                (1, 1): "Near", (1, 2): "East", (2, 1): "South", (2, 2): "West",
                (40, 53): "Far",
            }:
                raise RuntimeError(f"unexpected saved cells: {actual}")
            smoke.record(check, "pass", "foreground and covered ranges, filtered views, saved 8 cells, focus and pointer")
        except Exception as error:  # noqa: BLE001 - report a failed row
            smoke.record(check, "fail", f"{type(error).__name__}: {error}")


def private_input_check(smoke, log):
    check = "Xvfb independent pointer and keyboard"
    events = smoke.out / "drag-events.txt"
    fixture = subprocess.Popen(
        ["/usr/bin/python3", str(HERE / "fixture_gtk3.py"), "--drag", str(events)],
        stdout=log, stderr=log,
    )
    live = None
    try:
        window = find_window(smoke, fixture.pid)
        live = smoke.open_session(live_pid=fixture.pid, private_xvfb=True)
        view = computer(live, {"window": window}, check_frame=True)
        # Both endpoints are clear. The middle of the first path is hidden.
        for path, refusal in [
            ([340, 50, 340, 230], "private input target is covered"),
            ([90, 50, 90, 230], None),
            ([90, 230, 90, 50], None),
        ]:
            plan = {"view": view["view"], "actions": [{"drag": path}]}
            view = computer(live, plan, refusal=refusal)
        def current_row(role, label):
            message = live.request("tools/call", {"name": "computer", "arguments": {}})
            index = find_row(Call("computer", {}, message).text, role, label)
            if index is None:
                raise RuntimeError(f"missing {role} {label}")
            return message["result"]["_meta"]["ai.cua/live"]["view"], index

        # A group and a leaf expose exactly the same action names. Only
        # expansion is permitted on a group, and repeating it is idempotent.
        def tree_action(label, action, refusal=None):
            current, index = current_row("table cell", label)
            plan = {"view": current, "actions": [{"tree": {"row": index, "action": action}}]}
            return computer(live, plan, refusal=refusal)

        tree_action("Projects", "open", refusal="expand this group first")
        tree_action("Projects", "expand")
        tree_action("Projects", "expand")
        tree_action("Projects", "collapse")
        tree_action("Projects", "expand")
        tree_action("Demo", "open")
        current, index = current_row(BUTTON, "Review")
        dialog = computer(live, {"view": current, "actions": [{"click": index}]})
        if dialog["window"] == window:
            raise RuntimeError("nested dialog not observed")
        current, index = current_row(BUTTON, "Dismiss")
        computer(live, {"view": current, "actions": [{"click": index}]})
        view = computer(live, {"window": window})
        # set_value must not activate a plain entry. An implicit Enter
        # would log an extra submission before the deliberate one below.
        view = computer(live, {"view": view["view"], "actions": [{"set": {"name": "Draft", "value": "Pending"}}]})
        view = computer(live, {"view": view["view"], "actions": [{"click": [230, 21]}]})
        # A missing keysym must reject the entire string before its prefix lands.
        view = computer(live, {"view": view["view"], "actions": [{"insert": "bad☃"}]},
                        refusal="private keyboard cannot remap keys")
        view = computer(live, {"view": view["view"], "actions": [
            {"shortcut": "select_all"}, {"insert": "Ad_4"}, {"key": "left"}, {"key": "left"},
            {"insert": "a"}, {"key": "end"}, {"key": "enter"},
        ]})
        # A different process owns the foreground. The target will try to
        # take it back, and the final keystroke must not run after that.
        xdo("windowactivate", "--sync", smoke.window_id)
        if int(xdo("getwindowfocus")) != smoke.window_id:
            raise RuntimeError("foreground fixture did not take focus")
        view = computer(live, {"view": view["view"], "actions": [
            {"shortcut": "select_all"}, {"insert": "Present"}, {"key": "enter"}, {"insert": "bad"},
        ]}, refusal="focus_outcome=restored")
        if view["attempted"] != 3 or int(xdo("getwindowfocus")) != smoke.window_id:
            raise RuntimeError("plan continued or foreground was not restored")
        # A numbered button uses the guarded element route. A focus warning
        # must survive run_steps and stop the plan even with a successful click.
        current, index = current_row(BUTTON, "Show window")
        view = computer(live, {"view": current, "actions": [
            {"click": index}, {"click": index},
        ]}, refusal="focus_outcome=restored")
        if view["attempted"] != 1 or int(xdo("getwindowfocus")) != smoke.window_id:
            raise RuntimeError("activation click repeated or foreground was not restored")
        computer(live, {"stop": True})
        actual = events.read_text(encoding="utf-8").splitlines()
        if actual != ["start", "Top to Bottom", "start", "Bottom to Top",
                      "expanded", "collapsed", "expanded", "opened Demo",
                      "review press", "dismissed", "field press", "submitted Ada_4",
                      "present requested", "activation click"]:
            raise RuntimeError(f"unexpected app events: {actual}")
        smoke.record(check, "pass", "two drops and edit kept focus and pointer, self-activation restored and plan stopped")
    except Exception as error:  # noqa: BLE001 - report a failed row
        smoke.record(check, "fail", f"{type(error).__name__}: {error}")
    finally:
        if live is not None:
            live.close()
        fixture.terminate()
        fixture.wait(timeout=10)


def click_still_lands(smoke):
    """Click Increment by token and check the count moves."""
    state = smoke.read()
    before = count_value(tree(state))
    increment = find_row(tree(state), BUTTON, "Increment")
    if before is None or increment is None:
        return False, "no Increment button or Count label to probe with"
    smoke.call("click", {"pid": smoke.pid, "element_token": token(state, increment)})
    after = smoke.wait_for_text(f"Count: {before + 1}")
    if f"Count: {before + 1}" in tree(after):
        return True, f"a following click by token still lands (Count: {before + 1})"
    return False, f"a following click by token did not land (Count stayed {before})"


def token_without_pid_check(smoke):
    check = "act by element_token without pid; a stale token is refused"
    state = smoke.read()
    before = count_value(tree(state))
    increment = find_row(tree(state), BUTTON, "Increment")
    args = {"element_token": token(state, increment)}
    click = smoke.call("click", args)
    after = smoke.wait_for_text(f"Count: {(before or 0) + 1}")
    problems = []
    if click.is_error:
        problems.append(f"click {json.dumps(args)} -> {click.first_line()}")
    elif f"Count: {(before or 0) + 1}" not in tree(after):
        problems.append(f"click ok but the count did not move from {before}")
    stale_args = {"element_token": "s0fffffff:0", "value": "x"}
    stale = smoke.call("set_value", stale_args)
    code = (stale.structured.get("refusal") or {}).get("code")
    if not stale.is_error or code != "stale_element_token":
        problems.append(
            f"set_value {json.dumps(stale_args)} -> is_error={stale.is_error}, "
            f"refusal code {code!r}: {stale.first_line()}"
        )
    smoke.record(
        check,
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"click {json.dumps(args)} -> Count: {(before or 0) + 1}; a stale token -> "
        f"stale_element_token ({stale.first_line()})",
    )


DISPLAY_ONLY_READS = 8


def display_only_check(smoke):
    """A preview polling display_only reads (T3 Code's picture-in-picture)
    must not stale the agent's element tokens; neither may a plain
    screenshot-only read."""
    check = f"tokens stay valid after {DISPLAY_ONLY_READS} display_only reads"
    problems = []
    listed = smoke.mcp.request("tools/list", {})
    tools = (listed.get("result") or {}).get("tools") or []
    schema = next(
        (t.get("inputSchema") or {} for t in tools if t.get("name") == "get_window_state"), {}
    )
    if "display_only" not in (schema.get("properties") or {}):
        problems.append("get_window_state does not advertise display_only")

    state = smoke.read()
    snapshot = state.structured.get("snapshot_id")
    before = count_value(tree(state))
    increment = find_row(tree(state), BUTTON, "Increment")
    preview = {"include_accessibility_tree": False, "include_screenshot": True,
               "max_dimension": 480, "display_only": True}
    for n in range(DISPLAY_ONLY_READS):
        frame = smoke.read(**preview)
        f = frame.structured
        bad = []
        if frame.is_error:
            bad.append(frame.first_line())
        if f.get("display_only") is not True or not f.get("frame_note"):
            bad.append("no display_only/frame_note")
        if not isinstance(f.get("screenshot_width"), int) or not isinstance(f.get("screenshot_height"), int):
            bad.append("no screenshot_width/height")
        for key in ("snapshot_id", "invalidated_snapshot_ids", "capture_id"):
            if key in f:
                bad.append(f"carries {key}={f[key]!r}")
        if bad:
            problems.append(f"display_only read {n + 1}: " + "; ".join(bad))
            break
        time.sleep(0.25)
    refused = smoke.read(display_only=True)
    if not refused.is_error or "display_only requires include_accessibility_tree:false" not in refused.text:
        problems.append(f"display_only with a tree walk was not refused: {refused.first_line()}")

    plain = smoke.read(include_accessibility_tree=False)
    if plain.structured.get("invalidated_snapshot_ids"):
        problems.append(
            f"a plain screenshot-only read invalidated {plain.structured['invalidated_snapshot_ids']}"
        )

    args = {"pid": smoke.pid, "element_token": token(state, increment)}
    click = smoke.call("click", args)
    after = smoke.wait_for_text(f"Count: {(before or 0) + 1}")
    if click.is_error:
        problems.append(f"click with the pre-preview token {args['element_token']} -> {click.first_line()}")
    elif f"Count: {(before or 0) + 1}" not in tree(after):
        problems.append(f"click ok but the count did not move from {before}")
    smoke.record(
        check,
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"schema advertises display_only; {DISPLAY_ONLY_READS} display_only reads of "
        f"snapshot {snapshot} carried no snapshot_id/capture_id; a plain screenshot-only "
        f"read invalidated nothing; click {args['element_token']} -> Count: {(before or 0) + 1}",
    )


def bare_row_problems(smoke):
    """A bare row number names a read only while it is its caller's only read
    of the window. This session has read the window many times, so a fresh
    session reads once and acts on a bare row (must land), then reads again
    and the same bare row must be refused as stale_bare_row, not re-pointed."""
    problems = []
    fresh = Smoke(smoke.open_session(), smoke.out)
    fresh.pid, fresh.window_id = smoke.pid, smoke.window_id
    try:
        state = fresh.read()
        before = count_value(tree(state))
        increment = find_row(tree(state), BUTTON, "Increment")
        args = {"pid": fresh.pid, "window_id": fresh.window_id, "element_token": str(increment)}
        click = fresh.call("click", args)
        after = fresh.wait_for_text(f"Count: {(before or 0) + 1}")
        if click.is_error:
            problems.append(f"bare row after one read: click {json.dumps(args)} -> {click.first_line()}")
        elif f"Count: {(before or 0) + 1}" not in tree(after):
            problems.append(f"bare row click after one read ok but the count did not move from {before}")
        # wait_for_text read the window again: the number no longer names one read.
        stale = fresh.call("click", args)
        reason = stale.structured.get("reason")
        if not stale.is_error or reason != "stale_bare_row":
            problems.append(
                f"bare row after a re-read: click {json.dumps(args)} -> is_error={stale.is_error}, "
                f"reason {reason!r}: {stale.first_line()}"
            )
    finally:
        smoke.calls.extend(fresh.calls)
        fresh.mcp.close()
    return problems


def lean_read_ergonomics_check(smoke):
    check = "since:latest, bare row token, run_steps observe:true, zoom x/y/width/height, scroll dy"
    problems = bare_row_problems(smoke)
    smoke.read()
    latest = smoke.read(since="latest")
    if latest.structured.get("since_status") not in ("diff", "no_change"):
        problems.append(f"since=latest gave since_status={latest.structured.get('since_status')!r}")

    # This session has read the window many times, so act by the full token.
    state = smoke.read()
    before = count_value(tree(state))
    increment = find_row(tree(state), BUTTON, "Increment")
    row_args = {"pid": smoke.pid, "window_id": smoke.window_id, "element_token": token(state, increment)}
    click = smoke.call("click", row_args)
    after = smoke.wait_for_text(f"Count: {(before or 0) + 1}")
    if click.is_error:
        problems.append(f"click {json.dumps(row_args)} -> {click.first_line()}")
    elif f"Count: {(before or 0) + 1}" not in tree(after):
        problems.append(f"full-token click ok but the count did not move from {before}")

    increment = find_row(tree(after), BUTTON, "Increment")
    batch = smoke.call("run_steps", {
        "steps": [{"tool": "click", "args": {"pid": smoke.pid, "window_id": smoke.window_id,
                                             "element_token": token(after, increment)}}],
        "observe": True,
    })
    observed = ((batch.structured.get("observation") or {}).get("state") or {})
    if batch.is_error or observed.get("since_status") not in ("diff", "no_change"):
        problems.append(
            f"run_steps observe:true -> is_error={batch.is_error}, "
            f"since_status={observed.get('since_status')!r}: {batch.first_line()}"
        )

    smoke.read()
    zoom = smoke.call("zoom", {"pid": smoke.pid, "window_id": smoke.window_id,
                               "x": "0", "y": "0", "width": "120", "height": "60"})
    if zoom.is_error and "unknown argument" in zoom.text:
        problems.append(f"zoom x/y/width/height -> {zoom.first_line()}")
    scrolled = smoke.call("scroll", {"pid": smoke.pid, "window_id": smoke.window_id,
                                     "x": 40, "y": 40, "dy": "3"})
    if scrolled.is_error and ("unknown argument" in scrolled.text or "dx/dy" in scrolled.text):
        problems.append(f"scroll dy -> {scrolled.first_line()}")
    smoke.record(
        check,
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"scroll dy:'3' -> {'ok' if not scrolled.is_error else scrolled.first_line()}; "
        f"since=latest -> {latest.structured.get('since_status')}; click element_token "
        f"{row_args['element_token']!r} + window_id -> Count moved; a bare row lands after one "
        f"read and is refused as stale_bare_row after a re-read; observe:true -> "
        f"{observed.get('since_status')}; zoom x/y/width/height -> "
        f"{'ok' if not zoom.is_error else zoom.first_line()}",
    )


def renamed_tool_alias_check(smoke):
    """run_actions was renamed run_steps: only run_steps is listed, and a
    call to the old name still runs and ends with a deprecation note."""
    check = "run_actions alias: unlisted, runs, deprecation note"
    problems = []
    listed = smoke.mcp.request("tools/list", {})
    names = {t.get("name") for t in (listed.get("result") or {}).get("tools") or []}
    if "run_steps" not in names:
        problems.append("tools/list lacks run_steps")
    if "run_actions" in names:
        problems.append("tools/list still lists run_actions")

    state = smoke.read()
    increment = find_row(tree(state), BUTTON, "Increment")
    if increment is None:
        problems.append("fixture Increment row not found")
    else:
        old = smoke.call("run_actions", {
            "steps": [{"tool": "click", "args": {"pid": smoke.pid, "window_id": smoke.window_id,
                                                 "element_token": token(state, increment)}}],
        })
        if old.is_error:
            problems.append(f"run_actions -> {old.first_line()}")
        if "`run_actions` is deprecated" not in old.text or "`run_steps`" not in old.text:
            problems.append(f"no deprecation note in the run_actions result: {old.text[-300:]!r}")
    smoke.record(check, "fail" if problems else "pass", "; ".join(problems) or "listed: run_steps only; run_actions ran with the note")


def run_script_check(smoke):
    """run_script is listed by default, a script clicks Increment twice in a
    loop, and the sandbox has no require, process or fetch."""
    check = "run_script: listed by default, loop of clicks, sandboxed"
    problems = []
    listed = smoke.mcp.request("tools/list", {})
    names = {t.get("name") for t in (listed.get("result") or {}).get("tools") or []}
    if "run_script" not in names:
        problems.append("tools/list lacks run_script")

    state = smoke.read()
    before = count_value(tree(state))
    increment = find_row(tree(state), BUTTON, "Increment")
    if before is None or increment is None:
        problems.append("fixture Increment row or Count label not found")
    else:
        script = (
            f"const app = await cua.getApp({{pid: {smoke.pid}, windowId: {smoke.window_id}}});\n"
            f"for (let i = 0; i < 2; i++) await app.click({json.dumps(token(state, increment))});\n"
            "return {sandbox: [typeof require, typeof process, typeof fetch].join(',')};"
        )
        ran = smoke.call("run_script", {"script": script, "timeout_ms": 30000})
        value = (ran.structured or {}).get("value") or {}
        if ran.is_error:
            problems.append(f"run_script -> {ran.text[:600]!r}")
        elif value.get("sandbox") != "undefined,undefined,undefined":
            problems.append(f"sandbox exposes {value.get('sandbox')!r}")
        after = smoke.wait_for_text(f"Count: {before + 2}")
        if f"Count: {before + 2}" not in tree(after):
            problems.append(f"Count went {before} -> {count_value(tree(after))}, expected {before + 2}")
    smoke.record(
        check,
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"listed; 2 clicks in a script loop moved Count {before} -> {before + 2}; "
        "require/process/fetch undefined",
    )


def unknown_option_check(smoke):
    """set_value with an option the drop-down does not have is refused and
    changes nothing."""
    check = "set_value on a drop-down combo box refuses an unknown option"
    state = smoke.read()
    combo = find_row(tree(state), COMBO, "Color")
    shown = re.search(r"Color: (\w+)", tree(state))
    args = {"pid": smoke.pid, "element_token": token(state, combo), "value": "Purple"}
    result = smoke.call("set_value", args)
    fresh = smoke.read()
    code = result.structured.get("code")
    if not result.is_error:
        status, evidence = "bug", f"set_value 'Purple' reported success: {result.first_line()}"
    elif shown and shown.group(0) not in tree(fresh):
        status, evidence = "bug", f"refused ({result.first_line()}) but the label changed"
    elif code != "option_not_found":
        status, evidence = "not_possible", f"refused with code {code!r}: {result.first_line()}"
    else:
        status, evidence = "pass", f"option_not_found: {result.first_line()}"
    smoke.record(check, hard(status), evidence)


def multiline_edit_check(smoke):
    """A multiline native Edit (classic Notepad's text area is one) lists
    set_value, and set_value reaches the app's TextChanged handler (#7713)."""
    check = "set_value on a multiline edit (listed, and the app sees the lines)"
    state = smoke.read(full_output=True)
    md = tree(state)
    row = find_row(md, ENTRY, "Notes field")
    if row is None:
        smoke.record(check, "fail", "no Edit row named 'Notes field' in the tree")
        return
    problems = []
    listed = row_text(md, row)
    if not re.search(r"actions=\[[^\]]*\bset_value\b", listed):
        problems.append(f"row [{row}] does not list set_value: `{listed}`")
    args = {"pid": smoke.pid, "element_token": token(state, row), "value": "alpha\nbeta"}
    result = smoke.call("set_value", args)
    expected = "Notes: alpha / beta"
    fresh = smoke.wait_for_text(expected)
    if result.is_error:
        problems.append(f"set_value -> {result.first_line()}")
    elif expected not in tree(fresh):
        problems.append(
            f"set_value reported success ({result.first_line()}) but no '{expected}': "
            f"the control reads `{row_text(tree(fresh), row)}`"
        )
    smoke.record(
        check,
        "fail" if problems else "pass",
        "; ".join(problems)
        or f"row [{row}] lists set_value; set_value -> {result.first_line()}; "
        f"fresh snapshot shows '{expected}'",
    )


def limited_edit_check(smoke):
    """A native edit with a text limit truncates the write: set_value must
    fail as write_not_applied, not report success."""
    check = "set_value past a text box's MaxLength is refused as write_not_applied"
    state = smoke.read()
    row = find_row(tree(state), ENTRY, "Code field")
    if row is None:
        smoke.record(check, "fail", "no Edit row named 'Code field' in the tree")
        return
    args = {"pid": smoke.pid, "element_token": token(state, row), "value": "abcdef"}
    result = smoke.call("set_value", args)
    code = result.structured.get("code")
    if not result.is_error:
        status, evidence = "fail", f"reported success: {result.first_line()}"
    elif code != "write_not_applied":
        status, evidence = "fail", f"refused with code {code!r}: {result.first_line()}"
    else:
        status, evidence = "pass", f"write_not_applied: {result.first_line()}"
    smoke.record(check, status, evidence)


def empty_combo_check(smoke):
    """set_value in the foreground on a drop-down that lists no options:
    the popup fallback refuses it as option_not_found, changes nothing and
    leaves no popup holding the pointer."""
    check = "set_value on a combo box with no options refuses it (foreground)"
    state = smoke.read()
    combo = find_row(tree(state), COMBO, "Empty")
    if combo is None:
        smoke.record(check, "fail", "no combo row named 'Empty' in the tree")
        return
    args = {"pid": smoke.pid, "element_token": token(state, combo), "value": "Blue",
            "delivery_mode": "foreground"}
    result = smoke.call("set_value", args)
    fresh = smoke.read()
    code = result.structured.get("code")
    problems = []
    if not result.is_error:
        problems.append(f"reported success: {result.first_line()}")
    elif code != "option_not_found":
        problems.append(f"refused with code {code!r}, expected 'option_not_found': "
                        f"{result.first_line()}")
    if "Empty: none" not in tree(fresh):
        problems.append("the Empty label changed")
    landed, detail = click_still_lands(smoke)
    if not landed:
        problems.append(detail)
    smoke.record(
        check,
        "fail" if problems else "pass",
        "; ".join(problems) or f"option_not_found: {result.first_line()}; {detail}",
    )


def row_text(markdown, index):
    return next((text for i, text in rows(markdown) if i == index), "")


def set_value_attempt(smoke, state, index, name, value, **extra):
    """set_value on row `index`, then a fresh read for '<name>: <value>'.
    Returns (status, evidence): pass, not_possible (explicit refusal), or
    bug (the call claimed success, or failed internally after acting, and the
    app's change handler did not see the new value)."""
    args = {"pid": smoke.pid, "element_token": token(state, index), "value": value}
    args.update(extra)
    result = smoke.call("set_value", args)
    expected = f"{name}: {value}"
    fresh = smoke.wait_for_text(expected, timeout=5 if result.is_error else 10)
    if expected in tree(fresh):
        return "pass", f"set_value on row [{index}] -> fresh snapshot shows '{expected}'"
    control = row_text(tree(fresh), index)
    if result.is_error and result.structured.get("code") != "action_outcome_mismatch":
        return "not_possible", f"[{index}] {result.first_line()}"
    claim = ("failed internally: " if result.is_error else "reported success: ") + result.first_line()
    return "bug", (
        f"set_value{' ' + json.dumps(extra) if extra else ''} on row [{index}] {claim}; "
        f"the control now reads `{control}` but the app's change handler never ran "
        f"(no '{expected}')"
    )


def combo_check(smoke, name, value, editable):
    """set_value on a combo box: required under COMBO_HARD, otherwise best
    effort (pass, not_possible or bug, never failing the job)."""
    kind = "an editable combo box" if editable else "a drop-down combo box"
    check = f"set_value on {kind} ({name} -> {value})"
    state = smoke.read()
    md = tree(state)
    combo = find_row(md, COMBO, name)
    if combo is None:
        smoke.record(check, "fail", f"no combo row named {name!r} in the tree")
        return
    candidates = [combo]
    if editable:
        # GTK exposes the entry as a child row; UIA exposes an Edit child.
        child = find_row(md, ENTRY, after=combo)
        if child is not None:
            candidates.append(child)
    outcomes = []
    for index in candidates:
        status, evidence = set_value_attempt(smoke, state, index, name, value)
        outcomes.append((status, evidence))
        if status == "pass":
            break
        state = smoke.read()
    status = next((s for s in ("pass", "bug", "not_possible") if any(o[0] == s for o in outcomes)))
    smoke.record(check, hard(status), "; ".join(e for st, e in outcomes if st == status))


def write_reports(smoke, out, platform_name):
    out.mkdir(parents=True, exist_ok=True)
    (out / "results.json").write_text(json.dumps(smoke.results, indent=2), encoding="utf-8")
    (out / "calls.json").write_text(json.dumps(smoke.calls, indent=2, default=str), encoding="utf-8")
    lines = [
        f"## cua-driver live smoke: {platform_name}",
        "",
        "`fail` fails the job. `bug` (a best-effort check where the driver claimed "
        "success, or failed internally after acting, without the app seeing the "
        "change) and `not_possible` (an explicit refusal) are recorded only. "
        f"Combo-box checks are {'required' if COMBO_HARD else 'best effort'} here.",
        "",
        "| Check | Result | Evidence |",
        "| --- | --- | --- |",
    ]
    for r in smoke.results:
        evidence = r["evidence"].replace("|", "\\|").replace("\n", " ")
        lines.append(f"| {r['check']} | {r['status']} | {evidence} |")
        if r["status"] == "bug" and os.environ.get("GITHUB_ACTIONS"):
            print(f"::warning title=cua-driver bug: {r['check']}::{evidence}")
    summary = "\n".join(lines) + "\n"
    (out / "summary.md").write_text(summary, encoding="utf-8")
    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as handle:
            handle.write(summary + "\n")
    print(summary)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--driver", required=True, help="path to the cua-driver binary")
    parser.add_argument("--check-live", action="store_true", help="also exercise the experimental-live host")
    parser.add_argument("--check-chromium", action="store_true", help="exercise a covered form on disposable Xvfb")
    parser.add_argument("--check-calc", action="store_true", help="exercise Calc on disposable Xvfb")
    parser.add_argument("--check-private-xvfb", action="store_true", help="exercise independent input on disposable Xvfb")
    parser.add_argument("--out", required=True, help="artifact directory")
    options = parser.parse_args()
    # Tool text carries non-ASCII marks; a Windows console is cp1252.
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")

    out = Path(options.out)
    out.mkdir(parents=True, exist_ok=True)
    driver = str(Path(options.driver).resolve())
    socket = r"\\.\pipe\cua-driver-live-smoke" if WINDOWS else str(out / "d.sock")
    env = dict(os.environ)
    env.update(
        {
            "CUA_DRIVER_RS_TELEMETRY_ENABLED": "false",
            # Disposable CI desktop: no interactive approvals.
            "CUA_DRIVER_PERMISSION_MODE": "unrestricted",
            "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS": "1",
        }
    )
    daemon_log = open(out / "daemon.log", "w", encoding="utf-8")
    mcp_log = open(out / "mcp.log", "w", encoding="utf-8")
    fixture_log = open(out / "fixture.log", "w", encoding="utf-8")

    daemon = start_daemon(driver, socket, env, daemon_log)
    fixture = None

    def open_session(*, live_pid=None, private_xvfb=False, foreground=False):
        mcp = Mcp(driver, socket, env, mcp_log, live_pid=live_pid, private_xvfb=private_xvfb, foreground=foreground)
        init = mcp.request("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "live-smoke", "version": "1"}})
        if "error" in init:
            mcp.close()
            raise RuntimeError(f"initialize failed: {init['error']}")
        mcp.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        mcp.proc.stdin.flush()
        return mcp

    mcp = None
    smoke = Smoke(None, out, open_session)
    platform_name = "Windows (WinForms)" if WINDOWS else "Linux Xvfb (GTK3)"
    try:
        mcp = smoke.mcp = open_session()
        version = smoke.call("get_config", {})
        print("driver config:", version.text[:800], flush=True)

        fixture = start_fixture(fixture_log)
        smoke.pid = fixture.pid
        smoke.window_id = find_window(smoke, fixture.pid)
        print(f"fixture pid={smoke.pid} window_id={smoke.window_id}", flush=True)
        run_checks(smoke)
        if options.check_live:
            live_host_check(smoke)
        if options.check_chromium:
            covered_form_check(smoke)
        if options.check_calc:
            covered_sheet_check(smoke, fixture_log)
        if options.check_private_xvfb:
            private_input_check(smoke, fixture_log)
    except Exception as error:  # noqa: BLE001 - every error becomes a failed row
        smoke.record("smoke harness", "fail", f"{type(error).__name__}: {error}")
    finally:
        write_reports(smoke, out, platform_name)
        if mcp is not None:
            mcp.close()
        for proc in (fixture, daemon):
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()

    return 1 if any(r["status"] == "fail" for r in smoke.results) else 0


if __name__ == "__main__":
    sys.exit(main())

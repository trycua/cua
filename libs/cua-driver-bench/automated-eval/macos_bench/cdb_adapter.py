# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Run a task of the CDB task pack in this runner.

The public task set's pack tasks live in ../../taskpack (MIT; see its README and each task's PROVENANCE.md).
This module is generic: it contains no task content. It reads a task's own launch descriptor
(`platform/launch.macos.json`) from the pack and does what the descriptor says: reset the workspace, start the
apps, run the evaluator, stop the apps. The pack location comes from `CDB_TASKPACK` (default
`$CDB_BENCH_WORK/taskpack` when it exists, else the repository copy ../../taskpack); `task.json` of a task names
the pack task (`pack_task`), and the preflight checks each task's tree digest against `pins.json` `cdb_pack`.

Mechanical adaptations, all recorded in TASKS.md:
* `terminal` and `editor` apps of the descriptor are not started: both arms get the same Bash, Edit and Write tools.
* The brief is the pack's `brief.md` with the MCP server name made neutral (`cua` -> computer-use) plus one
  line giving the workspace path, because the runner's working directory is not the workspace.
* `electron` apps (Amendment 4): the descriptor starts them with `npx electron .`, so every app is a process of
  the one `Electron.app` (bundle id `com.github.Electron`, name "Electron") and Codex computer use cannot tell
  them apart. Each app instead runs from its own copy of the pack's own `Electron.app`, with the app's window
  title as its name and its own bundle id (`com.trycua.cdbbench.<name>`). Same Electron binary, same app code,
  same arguments; only the bundle's name and id differ.
* `browser` and `electron` apps on Linux: Chromium-family browser names (`google-chrome`, `chromium`, etc.)
  resolve across the installed candidates on `PATH` or `CDB_BROWSER_BIN` without altering the digest-pinned
  task pack, and start with `--password-store=basic`, `--no-default-browser-check` and `--disable-gpu` so a
  fresh profile never blocks on a desktop keyring prompt or headless Xvfb GPU-process failures. Electron apps
  also receive `--password-store=basic`.

The task manifest (`taskpack/v2-taskset.json`) also covers pack tasks under `tasks/v2/` that share `tasks/v2/_kit`. Their
descriptors may declare native macOS apps (`kind: native`, exact `process_names`, started with `open -a`) and an
optional `semantics.export` step that reads app data (Calendar, Reminders, Notes, Finder metadata) into the
workspace after the agent and before the evaluator. A task whose selector says `"split": "heldout"` is read from the
held-out pack (`CDB_TASKPACK_HELDOUT`, the same layout as the public pack), so the same adapter, reset, export and
evaluator code runs both splits.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
import urllib.request
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import bench_v2 as v2
import claude_arms as ca
import desktop_runtime as desktop

SKIP_KINDS = {"terminal", "editor"}
EVAL_ENTRY = "/usr/local/libexec/cdb-eval-run"
APP_PATH = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
ELECTRON_DIST = Path("node_modules/electron/dist")


REPO_TASKPACK = Path(__file__).resolve().parents[2] / "taskpack"
FAIRNESS_DIR = Path(__file__).resolve().parents[2] / "fairness"
TASKSET_FILE = REPO_TASKPACK / "v2-taskset.json"


def fairness():  # noqa: ANN201 - the runner-agnostic checks in ../../fairness (standard library only)
    if str(FAIRNESS_DIR) not in sys.path:
        sys.path.insert(0, str(FAIRNESS_DIR))
    import cdb_fairness

    return cdb_fairness


def task_health(task_id: str) -> dict[str, Any]:
    """The task's `health` block of the task-set manifest (automation apps, ready URLs, checker tools)."""
    files = [TASKSET_FILE]
    heldout = os.environ.get("CDB_TASKPACK_HELDOUT")
    if heldout:  # held-out tasks keep their full entries in the held-out pack
        files.insert(0, Path(heldout) / "v2-taskset.heldout.json")
    for path in files:
        if not path.is_file():
            continue
        for entry in json.loads(path.read_text("utf-8"))["tasks"]:
            if entry["id"] == task_id and entry.get("health"):
                return dict(entry["health"])
    return {}


def pack_tasks_root(spec: dict[str, Any] | None = None) -> Path:
    if spec is not None and spec.get("split") == "heldout":
        heldout = os.environ.get("CDB_TASKPACK_HELDOUT")
        if not heldout:
            raise RuntimeError(f"{spec.get('id')}: a held-out task needs CDB_TASKPACK_HELDOUT")
        return Path(heldout) / "tasks"
    env = os.environ.get("CDB_TASKPACK")
    if env:
        return Path(env) / "tasks"
    work = ca.WORK / "taskpack"
    return (work if work.is_dir() else REPO_TASKPACK) / "tasks"


def heldout_pins() -> dict[str, str]:
    """Tree digests of the held-out pack's tasks (`<held-out pack>/pins.heldout.json` `tree_sha256`), else {}."""
    heldout = os.environ.get("CDB_TASKPACK_HELDOUT")
    path = Path(heldout) / "pins.heldout.json" if heldout else None
    if path is None or not path.is_file():
        return {}
    return dict(json.loads(path.read_text("utf-8")).get("tree_sha256", {}))


def shared_kit(spec: dict[str, Any]) -> Path | None:
    """The shared helper tree a `v2/...` task's descriptor uses (`${bundle}/../_kit`), or None."""
    kit = pack_tasks_root(spec) / spec["pack_task"] / ".." / "_kit"
    return kit.resolve() if kit.is_dir() else None


def missing_electron_apps(root: Path | None = None) -> tuple[list[str], list[str]]:
    root = root if root is not None else pack_tasks_root()
    apps = [p.parent for p in sorted(root.glob("*/*/apps/*/package.json"))]
    expected = [str(app.relative_to(root)) for app in apps]
    missing = [name for app, name in zip(apps, expected) if not (app / ELECTRON_DIST).is_dir()]
    return expected, missing


def tree_sha256(path: Path) -> str:
    """Digest of a directory tree: relative paths and file bytes, skipping node_modules and caches."""
    digest = hashlib.sha256()
    for item in sorted(p for p in path.rglob("*") if p.is_file()):
        rel = item.relative_to(path)
        if any(part in ("node_modules", "__pycache__", ".git") for part in rel.parts):
            continue
        digest.update(str(rel).encode())
        digest.update(hashlib.sha256(item.read_bytes()).digest())
    return digest.hexdigest()


def node_facts(node: str = "/usr/local/bin/node") -> dict[str, str]:
    path = Path(node)
    if not path.exists():
        path = Path(shutil.which("node") or "node")
    version = subprocess.run(
        [str(path), "--version"], capture_output=True, text=True
    ).stdout.strip()
    sha = hashlib.sha256(path.resolve().read_bytes()).hexdigest()
    return {"path": str(path.resolve()), "sha256": sha, "version": version}


def _descriptor(spec: dict[str, Any]) -> dict[str, Any]:
    path = (
        pack_tasks_root(spec)
        / spec["pack_task"]
        / f"platform/launch.{desktop.detect_platform()}.json"
    )
    return json.loads(path.read_text("utf-8"))


def allowed_app_names(spec: dict[str, Any]) -> set[str]:
    """Names the host loop may approve for Codex computer use: window titles and app bundle names of the
    descriptor, plus the process names of Electron and LibreOffice. Anything else is declined."""
    names: set[str] = {"electron"}
    for app in _descriptor(spec)["apps"]:
        if app["kind"] in SKIP_KINDS:
            continue
        win = app.get("window") or {}
        for key in ("title", "title_contains"):
            if win.get(key):
                names.add(str(win[key]).lower())
        for part in app["command"]:
            match = re.search(r"/([^/]+)\.app/", part)
            if match:
                names.add(match.group(1).lower())
        if any("soffice" in part for part in app["command"]):
            names.update({"libreoffice", "soffice"})
        if any("gnucash" in part.lower() for part in app["command"]):
            names.add("gnucash")
        # native apps: their exact process names, and the app `open -a` names
        names.update(str(n).lower() for n in app.get("process_names") or [])
        if app["command"][:2] == ["/usr/bin/open", "-a"] and len(app["command"]) > 2:
            names.add(str(app["command"][2]).lower())
        if app.get("kind") == "native" and app.get("role"):
            names.add(str(app["role"]).lower())
    return names


ELECTRON_ID_PREFIX = "com.trycua.cdbbench."
ELECTRON_BASE_ID = "com.github.Electron"
LSREGISTER = Path(
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework"
    "/Support/lsregister"
)


def electron_apps_root() -> Path:
    return Path(os.environ.get("CDB_ELECTRON_APPS") or (ca.WORK / "electron-apps"))


def app_display_name(app: dict[str, Any]) -> str:
    """The name an Electron app gets as its own bundle: its window title, else its role, else its id."""
    win = app.get("window") or {}
    return str(win.get("title") or app.get("role") or app["id"]).strip()


def slug(name: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")


def electron_bundle_id(name: str) -> str:
    return ELECTRON_ID_PREFIX + slug(name)


def _sign(bundle: Path) -> None:
    """Ad-hoc re-sign after the Info.plist edits (the copy's seal no longer matches)."""
    done = subprocess.run(
        ["codesign", "--force", "--deep", "--sign", "-", str(bundle)],
        capture_output=True,
        text=True,
    )
    if done.returncode != 0:
        raise RuntimeError(f"codesign {bundle.name} failed: {done.stderr[-300:]}")


def named_electron_app(source: Path, name: str, root: Path | None = None) -> Path:
    """A copy of ``source`` (an Electron.app) named ``name`` with its own bundle id, made once and reused.

    The main bundle gets CFBundleName/CFBundleDisplayName ``name`` and CFBundleIdentifier
    ``com.trycua.cdbbench.<slug>``; its helper apps get the same id plus their original suffix
    (``.helper``, ``.helper.Renderer`` ...), as electron-packager does. CFBundleExecutable stays ``Electron``,
    so the helpers are found as before and the runner's ``pkill -x Electron`` still clears leftovers."""
    import plistlib

    bundle_id = electron_bundle_id(name)
    target = (root or electron_apps_root()) / slug(name) / f"{name}.app"
    stamp = target.parent / "source.json"
    source_plist = source / "Contents/Info.plist"
    want = {
        "source": str(source.resolve()),
        "source_info_sha256": hashlib.sha256(source_plist.read_bytes()).hexdigest(),
        "name": name,
        "bundle_id": bundle_id,
    }
    if target.is_dir() and stamp.is_file():
        try:
            if json.loads(stamp.read_text("utf-8")) == want:
                return target
        except ValueError:
            pass
    shutil.rmtree(target.parent, ignore_errors=True)
    target.parent.mkdir(parents=True)
    done = subprocess.run(["cp", "-Rc", str(source), str(target)], capture_output=True, text=True)
    if done.returncode != 0:  # no APFS clone (other filesystem): plain copy
        shutil.copytree(source, target, symlinks=True)
    plists = [target / "Contents/Info.plist"] + sorted(
        (target / "Contents/Frameworks").glob("*.app/Contents/Info.plist")
    )
    for path in plists:
        data = plistlib.loads(path.read_bytes())
        old = str(data.get("CFBundleIdentifier", ""))
        suffix = old[len(ELECTRON_BASE_ID) :] if old.startswith(ELECTRON_BASE_ID) else ""
        data["CFBundleIdentifier"] = bundle_id + suffix
        if path.parent.parent == target:
            data["CFBundleName"] = name
            data["CFBundleDisplayName"] = name
        path.write_bytes(plistlib.dumps(data))
    _sign(target)
    if LSREGISTER.exists():
        subprocess.run([str(LSREGISTER), "-f", str(target)], capture_output=True, timeout=60)
    stamp.write_text(json.dumps(want, indent=2) + "\n", "utf-8")
    return target


def electron_argv(argv: list[str], cwd: str, name: str) -> list[str]:
    """Rewrite ``[... npx electron <args>]`` to ``[... <Name>.app/Contents/MacOS/Electron <args>]``.

    ``npx electron`` resolves ``node_modules/electron`` of ``cwd`` and execs its ``dist/Electron.app`` with the
    remaining arguments; this does the same with a named copy of that bundle. Anything before ``npx`` (such as
    ``env -u ELECTRON_RUN_AS_NODE``) is kept."""
    try:
        at = next(i for i in range(len(argv) - 1) if argv[i] == "npx" and argv[i + 1] == "electron")
    except StopIteration:
        return argv
    source = Path(cwd) / ELECTRON_DIST / "Electron.app"
    if not source.is_dir():
        raise RuntimeError(f"Electron.app missing for {name}: {source}")
    bundle = named_electron_app(source, name)
    return argv[:at] + [str(bundle / "Contents/MacOS/Electron")] + argv[at + 2 :]


CHROME_EXE = "/Contents/MacOS/Google Chrome"


def with_force_accessibility(
    argv: list[str], kind: str, flag: str = ca.FORCE_ACCESSIBILITY_FLAG
) -> list[str]:
    """Amendment 9 (arc arm only): start Chromium with its renderer accessibility switched on. Chrome gets the
    switch right after its executable, before the start URL. An Electron app gets it at the end, after the app's
    own arguments (Chromium reads switches anywhere on the line; the pack's apps find theirs by prefix). Other
    apps are unchanged, and so is an argv that already carries the switch."""
    if flag in argv:
        return argv
    if kind == "electron":
        return [*argv, flag]
    if kind == "browser":
        if desktop.detect_platform() == "linux" and argv and desktop.is_linux_chromium(argv[0]):
            return [argv[0], flag, *argv[1:]]
        for i, part in enumerate(argv):
            if part.endswith(CHROME_EXE):
                return [*argv[: i + 1], flag, *argv[i + 1 :]]
    return argv


def kill_policy(spec: dict[str, Any]) -> tuple[list[str], list[int]]:
    """Process names and listening ports to clear before and after a trial (VM only)."""
    text = json.dumps(_descriptor(spec))
    names: list[str] = []
    if "electron" in text:
        names.append("Electron" if desktop.detect_platform() == "macos" else "electron")
    if "Google Chrome" in text:
        names.append("Google Chrome")
    if desktop.detect_platform() == "linux" and any(
        name in text for name in desktop.LINUX_BROWSER_CANDIDATES
    ):
        names += ["chrome", "chromium", "chromium-browse"]
    if "soffice" in text or "libreoffice" in text:
        names += ["soffice", "soffice.bin"]
    if "gnucash" in text.lower():
        names += ["gnucash", "Gnucash"]
    for app in _descriptor(spec)["apps"]:  # native apps declare their exact process names
        for name in app.get("process_names") or []:
            if str(name) not in names:
                names.append(str(name))
    ports = sorted({int(p) for p in re.findall(r"127\.0\.0\.1:(\d+)", text)})
    return names, ports


def clear_leftovers(spec: dict[str, Any]) -> None:
    """Kill leftovers of an earlier trial. Only in a disposable VM (CDB_BENCH_DISPOSABLE=1): by process
    name this would also kill the user's own Chrome."""
    if os.environ.get("CDB_BENCH_DISPOSABLE") != "1":
        return
    names, ports = kill_policy(spec)
    for name in names:
        subprocess.run(["pkill", "-x", name], capture_output=True)
    for port in ports:
        pids = subprocess.run(
            [desktop.tool("lsof"), "-ti", f"tcp:{port}", "-sTCP:LISTEN"],
            capture_output=True,
            text=True,
        ).stdout.split()
        for pid in pids:
            subprocess.run(["kill", "-9", pid], capture_output=True)
    time.sleep(0.5)


def has_browser_window(descriptor: Mapping[str, Any]) -> bool:
    """True when the descriptor declares a browser app with a titled, bounded window to wait for."""
    for app in descriptor.get("apps") or ():
        if app.get("kind") != "browser":
            continue
        win = app.get("window") or {}
        if win.get("bounds") and (win.get("title") or win.get("title_contains")):
            return True
    return False


def _proc_status(proc: subprocess.Popen[bytes] | None) -> str:
    if proc is None:
        return "process=not-started"
    rc = proc.poll()
    if rc is None:
        return f"pid={proc.pid} alive"
    return f"pid={proc.pid} exited rc={rc}"


def _same_app_window(
    entry: Mapping[str, Any], app: Mapping[str, Any], proc: subprocess.Popen[bytes] | None
) -> bool:
    pid = entry.get("pid")
    if proc is not None and isinstance(pid, int):
        if pid == proc.pid:
            return True
        if hasattr(os, "getsid"):
            try:
                if os.getsid(pid) == proc.pid:
                    return True
            except OSError:
                pass
    if app.get("kind") == "browser":
        app_name = str(entry.get("app") or "").lower()
        return any(token in app_name for token in ("chrome", "chromium"))
    return False


def format_window_missing(
    app: Mapping[str, Any],
    proc: subprocess.Popen[bytes] | None,
    observed: Mapping[str, Any] | None = None,
) -> str:
    """Describe why an expected app window was not found, including process liveness and seen titles."""
    win = app.get("window") or {}
    needle = win.get("title") or win.get("title_contains")
    parts: list[str] = []
    if needle:
        parts.append(f"want={needle!r}")
    parts.append(_proc_status(proc))
    if isinstance(observed, Mapping):
        error = observed.get("error")
        entries = observed.get("windows") or []
        if error and not entries:
            parts.append(f"error={error}")
        elif entries:

            def _fmt(entry: Mapping[str, Any]) -> str:
                app_name = entry.get("app")
                if app_name:
                    return f"{entry.get('title', '')!r} ({app_name}, pid={entry.get('pid')})"
                return f"{entry.get('title', '')!r} (pid={entry.get('pid')})"

            mine = [e for e in entries if _same_app_window(e, app, proc)]
            others = [e for e in entries if e not in mine]
            if mine:
                parts.append("app_windows=[" + ", ".join(_fmt(e) for e in mine[:6]) + "]")
            if others:
                parts.append("other_windows=[" + ", ".join(_fmt(e) for e in others[:6]) + "]")
        else:
            parts.append("windows=[]")
    return f"window of app {app['id']} did not appear ({'; '.join(parts)})"


class CdbTask:
    """One task of the pack, driven by its launch descriptor."""

    def __init__(self, spec: dict[str, Any], artifacts: Path, seed: int | None = None) -> None:
        self.spec = spec
        self.seed = seed
        self.bundle = pack_tasks_root(spec) / spec["pack_task"]
        self.descriptor = _descriptor(spec)
        self.artifacts = artifacts
        self.workspace = Path(
            self.descriptor["workspace_root"].replace("${HOME}", str(Path.home()))
        )
        self.node = node_facts()
        self.browser: dict[str, Any] | None = None
        self.procs: list[subprocess.Popen[bytes]] = []
        self.log: list[str] = []

    # ---- substitution
    def sub(self, text: str, **extra: str) -> str:
        values = {
            "python": sys.executable,
            "seed": str(self.seed),
            "workspace": str(self.workspace),
            "workspace_uri": self.workspace.as_uri(),
            "bundle": str(self.bundle),
            "HOME": str(Path.home()),
            "artifacts": str(self.artifacts),
            "evaluator_node": self.node["path"],
            "evaluator_node_sha256": self.node["sha256"],
            "evaluator_node_version": self.node["version"],
            **extra,
        }
        return re.sub(r"\$\{(\w+)\}", lambda m: values.get(m.group(1), m.group(0)), text)

    def _run(
        self, command: list[str], timeout: int = 300, **extra: str
    ) -> subprocess.CompletedProcess[str]:
        argv = [self.sub(part, **extra) for part in command]
        env = desktop.desktop_env(
            Path.home(), {"PATH": APP_PATH} if desktop.detect_platform() == "macos" else None
        )
        return subprocess.run(
            argv, cwd=str(self.bundle), env=env, capture_output=True, text=True, timeout=timeout
        )

    # ---- lifecycle
    def reset(self) -> None:
        """Descriptor setup, then the pack's byte-level reset verification. Raises on failure."""
        clear_leftovers(self.spec)
        sem = self.descriptor["semantics"]["reset"]
        for step in ("setup", "verify"):
            done = self._run(sem[step])
            self.log.append(f"reset.{step} rc={done.returncode}")
            if done.returncode != 0:
                raise RuntimeError(f"reset {step} failed: {(done.stderr or done.stdout)[-400:]}")

    def health_check(self) -> list[dict[str, Any]]:
        """Fairness checks once the reset is done and the apps are up, before the agent (../../fairness/SPEC.md):
        the checker toolchain is on the PATH the evaluator gets, loopback works for tasks with a local web app,
        and every running app the reset or export automates accepts Apple events (macOS). A failed check raises,
        so the trial is a harness error: re-run with the same seed, never scored."""
        fx = fairness()
        health = task_health(str(self.spec.get("id")))
        resolve = {"python": sys.executable, "evaluator_node": self.node["path"]}
        programs = list(health.get("evaluator_tools") or [])
        programs += [
            p for p in fx.programs_of_descriptor(self.descriptor, resolve) if p not in programs
        ]
        checks = fx.toolchain_health(programs, path=APP_PATH)
        if health.get("ready_urls"):
            checks.append(fx.loopback_health())
        if desktop.detect_platform() == "macos" and health.get("automation_apps"):
            checks += fx.appleevents_health(health["automation_apps"])
        bad = [c for c in checks if not c.ok]
        self.log.append(f"health {len(checks) - len(bad)}/{len(checks)} ok")
        if bad:
            raise RuntimeError("harness health: " + "; ".join(f"{c.name}: {c.reason}" for c in bad))
        return [c.to_json() for c in checks]

    def brief(self) -> str:
        brief = self.sub(self.descriptor["semantics"].get("brief", "brief.md"))
        text = (self.bundle / brief).read_text("utf-8")
        text = text.replace("configured `cua` MCP server", "configured computer-use MCP server")
        return text.strip() + f"\n\nYour workspace directory is `{self.workspace}`.\n"

    def apps(self) -> list[dict[str, Any]]:
        return [a for a in self.descriptor["apps"] if a["kind"] not in SKIP_KINDS]

    def start_apps(
        self,
        windows: Any = None,
        force_accessibility: bool = False,
        *,
        only_kinds: set[str] | None = None,
    ) -> None:
        selected = [
            app for app in self.apps() if only_kinds is None or app.get("kind") in only_kinds
        ]
        app_procs: dict[str, subprocess.Popen[bytes]] = {}
        platform_name = desktop.detect_platform()
        for app in selected:
            env = desktop.desktop_env(
                Path.home(), {"PATH": APP_PATH} if platform_name == "macos" else None
            )
            env.update({k: self.sub(v) for k, v in (app.get("env") or {}).items()})
            cwd = self.sub(app["cwd"]) if app.get("cwd") else str(self.bundle)
            argv = [self.sub(p) for p in app["command"]]
            for key in app.get("unset_env", []):
                env.pop(key, None)
            if (
                platform_name == "macos"
                and app.get("kind") == "electron"
                and os.environ.get("CDB_ELECTRON_SHARED") != "1"
            ):
                argv = electron_argv(argv, cwd, app_display_name(app))
                self.log.append(
                    f"electron {app['id']} as {electron_bundle_id(app_display_name(app))}"
                )
            if force_accessibility:
                flagged = with_force_accessibility(argv, app.get("kind", ""))
                if flagged != argv:
                    self.log.append(f"{app['id']}: {ca.FORCE_ACCESSIBILITY_FLAG}")
                argv = flagged
            if platform_name == "linux" and app.get("kind") == "browser":
                argv = desktop.linux_browser_argv(argv, path=env.get("PATH"))
                if argv:
                    facts = desktop.linux_browser_facts(
                        argv[0], path=env.get("PATH"), allow_env=False
                    )
                    if facts is not None:
                        self.browser = facts
                    self.log.append(f"browser {app['id']} as {argv[0]}")
            elif (
                platform_name == "linux"
                and app.get("kind") == "electron"
                and desktop.is_linux_electron(argv)
            ):
                argv = desktop.with_linux_password_store(argv, append=True)
            with (self.artifacts / f"app-{app['id']}.log").open("ab") as out:
                proc = subprocess.Popen(
                    argv,
                    cwd=cwd,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=out,
                    stderr=out,
                    start_new_session=True,
                )
            self.procs.append(proc)
            app_procs[app["id"]] = proc
            desktop.record_pid(proc.pid, app["id"])
            ready = (app.get("ready") or {}).get("url") or (app.get("ready") or {}).get("http")
            if ready:
                self._wait_http(self.sub(ready), float(app["ready"].get("timeout_seconds", 20)))
            self.log.append(f"started {app['id']} pid={proc.pid}")
            time.sleep(1.0)
        if windows is not None:
            for app in selected:
                win = app.get("window")
                if win and win.get("bounds") and windows(win) is False:
                    message = format_window_missing(
                        app, app_procs.get(app["id"]), getattr(windows, "last", None)
                    )
                    self.log.append(message)
                    raise RuntimeError(message)
        time.sleep(1.5)

    @staticmethod
    def _wait_http(url: str, timeout: float) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                with urllib.request.urlopen(url, timeout=2) as r:
                    if r.status == 200:
                        return
            except OSError:
                pass
            time.sleep(0.4)
        raise RuntimeError(f"app not ready: {url}")

    def _digest_hidden(self) -> str | None:
        """Digest of the hidden pack tree through the evaluator entry point (VM isolation mode)."""
        if os.environ.get("CDB_EVAL_SUDO") != "1":
            return None
        done = subprocess.run(
            ["sudo", "-n", "-u", "cdbeval", EVAL_ENTRY, "--digest", self.spec["pack_task"]],
            capture_output=True,
            text=True,
            timeout=120,
        )
        return done.stdout.strip() or None

    def export_state(self) -> int | None:
        """The descriptor's optional `semantics.export` step: read app data the evaluator needs into the
        workspace, as the bench user, after the agent and before the evaluator. None when there is none."""
        command = self.descriptor["semantics"].get("export")
        if not command:
            return None
        done = self._run(command, timeout=240)
        self.log.append(f"export rc={done.returncode}")
        (self.artifacts / "cdb-export.stderr").write_text((done.stderr or "")[-4000:], "utf-8")
        return done.returncode

    def evaluate(self, agent_exit_code: int) -> dict[str, Any]:
        """Run the export step and the evaluator. A result with `harness_error` set means the harness, not the
        agent, failed (no export, no evaluator result): the runner re-runs that trial and never scores it."""
        try:
            export_rc = self.export_state()
        except subprocess.TimeoutExpired:
            export_rc = 124
        if export_rc not in (None, 0):
            return {
                "passed": False,
                "score": None,
                "error": f"export step failed (rc {export_rc})",
                "harness_error": "export_failed",
                "diagnostics": {"export_rc": export_rc},
            }
        result = self.artifacts / "cdb-result.json"
        result.unlink(missing_ok=True)
        try:
            done = self._run_evaluator(result, agent_exit_code)
            (self.artifacts / "cdb-evaluator.stderr").write_text(
                (done.stderr or "")[-4000:], "utf-8"
            )
        except subprocess.TimeoutExpired:
            pass
        data = v2.read_result(result)
        if data is None:
            return {
                "passed": False,
                "score": None,
                "error": "evaluator wrote no result",
                "harness_error": "evaluator_no_result",
                "diagnostics": {"export_rc": export_rc},
            }
        checks_raw = (data.get("detail") or {}).get("checks") or data.get("checks") or {}
        checks = {
            name: bool(c.get("passed")) if isinstance(c, dict) else bool(c)
            for name, c in checks_raw.items()
        }
        passed = data.get("passed")
        if self.seed is not None and any(
            "${seed}" in arg for arg in self.descriptor["semantics"]["reset"]["setup"]
        ):
            checks["seed_identity"] = type(data.get("seed")) is int and data["seed"] == self.seed
            passed = passed and checks["seed_identity"]
        return {
            "seed": data.get("seed"),
            "passed": bool(passed),
            "score": data.get("score"),
            "checks": checks,
            "diagnostics": {
                "raw_keys": sorted(data)[:12],
                # a task's own diagnostics (an IR task's `interruption`, for example) reach the row
                **(data.get("diagnostics") if isinstance(data.get("diagnostics"), dict) else {}),
                "export_rc": export_rc,
            },
        }

    def _run_evaluator(
        self, result: Path, agent_exit_code: int
    ) -> subprocess.CompletedProcess[str]:
        if os.environ.get("CDB_EVAL_SUDO") == "1":
            # The pack's evaluator, oracle and hidden tests live in a home the agent's user cannot read.
            subprocess.run(["chmod", "-R", "a+rwX", str(self.workspace)], capture_output=True)
            done = subprocess.run(
                [
                    "sudo",
                    "-n",
                    "-u",
                    "cdbeval",
                    EVAL_ENTRY,
                    self.spec["pack_task"],
                    str(self.workspace),
                    str(agent_exit_code),
                    self.node["path"],
                    self.node["sha256"],
                    self.node["version"],
                ],
                capture_output=True,
                text=True,
                timeout=300,
            )
            if done.stdout.strip().startswith("{"):
                result.write_text(done.stdout, "utf-8")
            return done
        return self._run(
            self.descriptor["semantics"]["evaluate"],
            timeout=300,
            result=str(result),
            agent_exit_code=str(agent_exit_code),
        )

    def stop_apps(self) -> None:
        for proc in reversed(self.procs):
            desktop.stop_group(proc.pid)
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        self.procs.clear()
        clear_leftovers(self.spec)

    def clean_workspace(self) -> None:
        """Leave no workspace behind (the pack's setup recreates it next trial)."""
        shutil.rmtree(self.workspace, ignore_errors=True)

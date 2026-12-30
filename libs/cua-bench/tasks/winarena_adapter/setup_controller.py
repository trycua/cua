"""Setup controller for WAA tasks, adapted for cua-bench.

Executes config[] setup operations before a task starts, and postconfig[]
before it is graded.

An operation that cannot be carried out raises: the task would otherwise start
from, or be graded in, a state that its author did not mean. As in WAA, the
exit code of a command is not a failure (``taskkill`` finds nothing to stop).
"""

import asyncio
import logging
import shutil
import sqlite3
import time
from datetime import datetime, timedelta
from pathlib import Path
from typing import Any, Dict, List, Optional, Union

from . import run_files
from .commands import command_line
from .downloads import cached_reference
from .evaluators.getters_async.base import ps_quote, run_powershell

logger = logging.getLogger("winarena.setup")

#: How long a command with an ``until`` condition is repeated.
UNTIL_TIMEOUT_S = 300.0
#: How many failed attempts in a row it gets.
UNTIL_ATTEMPTS = 5

#: Minimizing and restoring a window makes it the foreground window, which
#: Windows refuses to a background process that asks for it directly.
_ACTIVATE_WINDOW = """\
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class Windows {
    delegate bool Callback(IntPtr window, IntPtr state);
    [DllImport("user32.dll")] static extern bool EnumWindows(Callback callback, IntPtr state);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int GetWindowText(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr window, int command);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    public static IntPtr Find(string name) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((window, state) => {
            StringBuilder title = new StringBuilder(1024);
            GetWindowText(window, title, title.Capacity);
            if (!IsWindowVisible(window) ||
                title.ToString().IndexOf(name, StringComparison.OrdinalIgnoreCase) < 0)
                return true;
            found = window;
            return false;
        }, IntPtr.Zero);
        return found;
    }
}
'@
$window = [Windows]::Find(__NAME__)
if ($window -eq [IntPtr]::Zero) { [Console]::Error.WriteLine('no such window'); exit 1 }
[void][Windows]::ShowWindow($window, 6)
Start-Sleep -Seconds 1
[void][Windows]::ShowWindow($window, 9)
Start-Sleep -Seconds 1
if ([Windows]::GetForegroundWindow() -ne $window) {
    [Console]::Error.WriteLine('the window did not come to the front'); exit 1
}
"""

_SET_WALLPAPER = """\
Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
public static class Wallpaper {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern int SystemParametersInfo(int action, int size, string path, int flags);
}
'@
if (-not [Wallpaper]::SystemParametersInfo(20, 0, __PATH__, 3)) { throw 'no such wallpaper' }
"""


class WAASetupController:
    """Execute WAA config[] setup operations via cua-bench session."""

    def __init__(self, session):
        """Initialize setup controller.

        Args:
            session: cua-bench DesktopSession (typically RemoteDesktopSession)
        """
        self.session = session

    async def setup(self, config: List[Dict[str, Any]]):
        """Execute setup config operations.

        Args:
            config: List of setup operations, each with:
                - type: Operation type (maps to _{type}_setup method)
                - parameters: Dict of keyword parameters
        """
        for cfg in config:
            config_type: str = cfg["type"]
            parameters: Dict[str, Any] = cfg.get("parameters", {})

            method = getattr(self, f"_{config_type}_setup", None)
            if method is None:
                raise ValueError(f"unknown setup type {config_type!r}")
            await method(**parameters)
            logger.info("SETUP: %s(%s)", config_type, str(parameters)[:100])

    async def _run(self, command: str) -> Dict[str, Any]:
        """Run ``command`` on the VM, whatever its exit code; raises if it could not run."""
        result = await self.session.run_command(command, check=False)
        if isinstance(result, dict):
            return {
                "output": result.get("stdout", result.get("output", "")),
                "error": result.get("stderr", result.get("error", "")),
                "returncode": result.get("exit_code", result.get("returncode", 0)),
            }
        return {
            "output": getattr(result, "stdout", ""),
            "error": getattr(result, "stderr", ""),
            "returncode": getattr(result, "exit_code", 0),
        }

    async def _powershell(self, script: str) -> None:
        """Run a PowerShell script on the VM; raises if it fails."""
        result = await run_powershell(self.session, "$ErrorActionPreference = 'Stop'\n" + script)
        if result["exit_code"] != 0:
            raise RuntimeError(f"the setup script failed: {result['stderr'].strip()[-500:]}")

    # --- File Operations ---

    async def _download_setup(self, files: List[Dict[str, str]]):
        """Download files from URLs to VM.

        Args:
            files: List of {url, path} dicts
        """
        for f in files:
            url: str = f["url"]
            path: str = f["path"]

            if not url or not path:
                raise Exception(f"Setup Download - Invalid URL ({url}) or path ({path}).")

            local_path = await asyncio.to_thread(cached_reference, url)

            await self.session.write_bytes(path, local_path.read_bytes())
            logger.info("Uploaded to VM: %s", path)

    async def _upload_file_setup(self, files: List[Dict[str, str]]):
        """Upload local files to VM.

        Args:
            files: List of {local_path, path} dicts
        """
        for f in files:
            local_path: str = f["local_path"]
            path: str = f["path"]

            await self.session.write_bytes(path, Path(local_path).read_bytes())
            logger.info("Uploaded to VM: %s", path)

    # --- Application Launch ---

    async def _launch_setup(self, command: Union[str, List[str]], shell: bool = False):
        """Launch an application.

        Args:
            command: Application command (str or list)
            shell: Whether to run in shell
        """
        if not command:
            raise Exception("Empty command to launch.")

        cmd = command_line(command)
        await self.session.launch_application(cmd)
        logger.info("Launched: %s", cmd)

    async def _open_setup(self, path: str):
        """Open a file with default application.

        Args:
            path: Path to file on VM
        """
        if not path:
            raise Exception(f"Setup Open - Invalid path ({path}).")

        # Use shell command to open file with default app
        await self._run(f'start "" "{path}"')
        logger.info("Opened: %s", path)
        await asyncio.sleep(2)  # Wait for app to open

    # --- Command Execution ---

    async def _execute_setup(
        self,
        command: Union[str, List[str]],
        stdout: str = "",
        stderr: str = "",
        shell: bool = False,
        until: Optional[Dict[str, Any]] = None,
    ):
        """Execute a shell command.

        Args:
            command: Command to execute
            stdout: File to save stdout
            stderr: File to save stderr
            shell: Whether to use shell
            until: Repeat the command until one of these holds: its
                ``returncode``, or a text in its ``stdout`` or ``stderr``
        """
        if not command:
            raise Exception("Empty command to execute.")

        stdout_file = run_files.new_file(self.session, stdout) if stdout else None
        stderr_file = run_files.new_file(self.session, stderr) if stderr else None
        cmd = command_line(command)
        deadline = time.monotonic() + UNTIL_TIMEOUT_S
        failures = 0

        while True:
            try:
                results = await self._run(cmd)
            except Exception as e:
                failures += 1
                if not until or failures >= UNTIL_ATTEMPTS:
                    raise
                logger.warning("Command failed, trying again: %s", e)
            else:
                failures = 0
                if stdout_file:
                    stdout_file.write_text(results["output"])
                if stderr_file:
                    stderr_file.write_text(results["error"])
                logger.info("Executed: %s -> %s", cmd[:50], results["output"][:100])
                if (
                    not until
                    or ("returncode" in until and results["returncode"] == until["returncode"])
                    or ("stdout" in until and until["stdout"] in results["output"])
                    or ("stderr" in until and until["stderr"] in results["error"])
                ):
                    return
            if time.monotonic() >= deadline:
                raise TimeoutError(f"{cmd[:200]!r} did not reach {until} in {UNTIL_TIMEOUT_S:g} s")
            await asyncio.sleep(0.3)

    async def _command_setup(self, command: List[str], **kwargs):
        """Alias for _execute_setup."""
        await self._execute_setup(command, **kwargs)

    # --- Timing ---

    async def _sleep_setup(self, seconds: float):
        """Wait for specified seconds."""
        await asyncio.sleep(seconds)

    # --- Window Management ---

    async def _activate_window_setup(
        self, window_name: str, strict: bool = False, by_class: bool = False
    ):
        """Bring the first window with ``window_name`` in its title to the front.

        As in WAA's server, the title only has to contain the name, whatever its
        case and ``strict``. A window that is not there (the agent closed it) is
        not an error: the task is graded as it was left.

        Args:
            window_name: Part of the window title
            strict: Accepted for the task files; see above
            by_class: Match by class instead of title (not supported on Windows)
        """
        if not window_name:
            raise Exception(f"Invalid window name: {window_name}")
        if by_class:
            raise NotImplementedError("activate_window by class is not supported on Windows")

        result = await run_powershell(
            self.session, _ACTIVATE_WINDOW.replace("__NAME__", ps_quote(window_name))
        )
        if result["exit_code"] == 0:
            logger.info("Activated window: %s", window_name)
        else:
            logger.warning(
                "Could not activate window %r: %s",
                window_name,
                (result["stderr"] or result["stdout"]).strip()[:500],
            )

    async def _close_window_setup(
        self, window_name: str, strict: bool = False, by_class: bool = False
    ):
        """Close a window by name."""
        if not window_name:
            raise Exception(f"Invalid window name: {window_name}")

        if by_class:
            raise NotImplementedError("close_window by class is not supported on Windows")

        name = ps_quote(window_name)
        matches = (
            f"$_.MainWindowTitle -ceq {name}"
            if strict
            else f"$_.MainWindowTitle.IndexOf({name}, [StringComparison]::OrdinalIgnoreCase) -ge 0"
        )
        # A process that ends by itself in the meantime is closed too.
        await self._powershell(
            f"Get-Process | Where-Object {{ {matches} }} | "
            "Stop-Process -Force -ErrorAction SilentlyContinue"
        )
        logger.info("Closed window: %s", window_name)

    async def _close_all_setup(self):
        """Close all user windows."""
        cmd = "powershell -Command \"Get-Process | Where-Object {$_.MainWindowTitle -ne ''} | Stop-Process -Force\""
        await self._run(cmd)
        logger.info("Closed all windows")

    # --- File System ---

    async def _create_folder_setup(self, path: str):
        """Create a folder on the VM."""
        if not path:
            raise Exception(f"Invalid path: {path}")

        await self._run(f'mkdir "{path}"')
        logger.info("Created folder: %s", path)

    async def _create_file_setup(self, path: str, content: str = ""):
        """Create a file on the VM."""
        if not path:
            raise Exception(f"Invalid path: {path}")

        await self.session.write_file(path, content)
        logger.info("Created file: %s", path)

    async def _recycle_file_setup(self, path: str):
        """Move a file to recycle bin."""
        if not path:
            raise Exception(f"Invalid path: {path}")

        await self._powershell(
            "$folder = (New-Object -ComObject Shell.Application).NameSpace(0)\n"
            f"$item = $folder.ParseName({ps_quote(path)})\n"
            "if ($item) { $item.InvokeVerb('delete') }"
        )
        logger.info("Recycled file: %s", path)

    async def _change_wallpaper_setup(self, path: str):
        """Change desktop wallpaper."""
        if not path:
            raise Exception(f"Invalid path: {path}")

        await self._powershell(_SET_WALLPAPER.replace("__PATH__", ps_quote(path)))
        logger.info("Changed wallpaper to: %s", path)

    # --- Browser Operations ---

    async def _chrome_open_tabs_setup(self, urls_to_open: List[str]):
        """Open Chrome tabs via Playwright.

        Note: This requires Chrome to be launched with --remote-debugging-port
        """
        # Open tabs via shell command
        for url in urls_to_open:
            await self._run(f'start chrome "{url}"')
            await asyncio.sleep(1)
        logger.info("Opened Chrome tabs: %s", urls_to_open)

    async def _edge_open_tabs_setup(self, urls_to_open: List[str]):
        """Open Edge tabs."""
        for url in urls_to_open:
            await self._run(f'start msedge "{url}"')
            await asyncio.sleep(1)
        logger.info("Opened Edge tabs: %s", urls_to_open)

    async def _chrome_close_tabs_setup(self, urls_to_close: List[str]):
        """Close Chrome tabs (not implemented)."""
        raise NotImplementedError("chrome_close_tabs_setup not implemented")

    # --- Browser History ---

    async def _update_browse_history_setup(self, history: List[Dict[str, Any]]):
        """Update Chrome browsing history."""
        # Create history database
        db_template = Path(__file__).parent / "assets" / "history_empty.sqlite"
        cache_path = run_files.new_file(self.session, "history_new.sqlite")
        shutil.copyfile(db_template, cache_path)

        for history_item in history:
            url = history_item["url"]
            title = history_item["title"]
            visit_time = datetime.now() - timedelta(
                seconds=history_item["visit_time_from_now_in_seconds"]
            )

            # Chrome uses microseconds from 1601-01-01
            epoch_start = datetime(1601, 1, 1)
            chrome_timestamp = int((visit_time - epoch_start).total_seconds() * 1000000)

            conn = sqlite3.connect(cache_path)
            cursor = conn.cursor()

            cursor.execute(
                "INSERT INTO urls (url, title, visit_count, typed_count, last_visit_time, hidden) VALUES (?, ?, ?, ?, ?, ?)",
                (url, title, 1, 0, chrome_timestamp, 0),
            )
            url_id = cursor.lastrowid

            cursor.execute(
                "INSERT INTO visits (url, visit_time, from_visit, transition, segment_id, visit_duration) VALUES (?, ?, ?, ?, ?, ?)",
                (url_id, chrome_timestamp, 0, 805306368, 0, 0),
            )

            conn.commit()
            conn.close()

        # Upload to VM
        result = await self._run(
            "python -c \"import os; print(os.path.join(os.getenv('USERPROFILE'), 'AppData', 'Local', 'Google', 'Chrome', 'User Data', 'Default', 'History'))\""
        )
        chrome_history_path = result["output"].strip()
        if not chrome_history_path:
            raise RuntimeError(f"no Chrome history path from the VM: {result['error']}")

        content = cache_path.read_bytes()
        await self.session.write_bytes(chrome_history_path, content)
        logger.info("Updated Chrome history")

    async def _update_browse_history_edge_setup(self, history: List[Dict[str, Any]]):
        """Update Edge browsing history."""
        raise NotImplementedError("update_browse_history_edge_setup not implemented")

    # --- Placeholder for complex operations ---

    async def _set_default_browser_setup(self, browser: str):
        """Set default browser (not implemented)."""
        raise NotImplementedError("set_default_browser_setup not implemented")

    async def _googledrive_setup(self, **config):
        """Google Drive operations (requires pydrive auth)."""
        raise NotImplementedError("googledrive_setup requires manual pydrive configuration")

    async def _login_setup(self, **config):
        """Login to website (requires Playwright)."""
        raise NotImplementedError("login_setup requires Playwright integration")

    async def _act_setup(self, action_seq: List[Union[Dict[str, Any], str]]):
        """Execute action sequence (not implemented)."""
        raise NotImplementedError("act_setup not implemented")

    async def _replay_setup(self, trajectory: str):
        """Replay trajectory (not implemented)."""
        raise NotImplementedError("replay_setup not implemented")

    async def _tidy_desktop_setup(self, **config):
        """Tidy desktop (not implemented)."""
        raise NotImplementedError("tidy_desktop_setup not implemented")

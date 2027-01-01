"""Lume runtime — macOS (and Linux arm64) VMs via Apple Virtualization.framework.

Starts, suspends, resumes and deletes through the cua SDK's Lume backend
(cua-vmm), which installs/starts ``lume serve`` when needed and does the
pull-once + APFS-clone dance. Checkpoint/fork primitives and the noVNC config
delivery talk to ``lume serve`` directly. The guest daemon is cua-spacesd.
"""

from __future__ import annotations

import asyncio
import base64
import logging
import math
import os
import plistlib
import sys
from datetime import datetime, timezone
from typing import TYPE_CHECKING, Any, Iterable, Optional

import httpx
from cua_sandbox._guest_commands import check_env, private_guest_path
from cua_sandbox.image import Image

if TYPE_CHECKING:
    pass
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.images import LUME_API_PORT, LUME_PROVIDER_PORT
from cua_sandbox.runtime.native import NativeRuntime, is_native_state

logger = logging.getLogger(__name__)


def _macos_ref(image: Image) -> str:
    """The Lume image: the registry ref, else the canonical macOS image."""
    from cua_sandbox.image import canonical_image

    return image._registry or canonical_image("macos", image.version or None)


# launchd label of the in-guest daemon installed by libs/lume/scripts/setup-cua.sh.
SPACESD_LAUNCH_AGENT = "com.trycua.spacesd"
# The label images set up before the cua-spacesd rename use.
LEGACY_SPACESD_LAUNCH_AGENT = "com.trycua.env_driver"
# Shell prelude (run in the guest) that sets L to whichever label is
# installed and P to its plist.
_SPACESD_AGENT_SH = (
    f"L={SPACESD_LAUNCH_AGENT}; "
    f'[ -f "$HOME/Library/LaunchAgents/$L.plist" ] || L={LEGACY_SPACESD_LAUNCH_AGENT}; '
    'P="$HOME/Library/LaunchAgents/$L.plist"; '
)


async def _set_agent_env(executor: Any, variables: Iterable[tuple[str, str]]) -> None:
    """Set ``variables`` in the launch agent of cua-spacesd, for its next start.

    They are merged from an uploaded plist: PlistBuddy would parse a value on its
    command line, and every process in the guest could read it there.
    """
    from cua_sandbox.builder.build import _require_success

    values = dict(check_env(variables))
    path = private_guest_path(".plist")
    content = base64.b64encode(plistlib.dumps(values, fmt=plistlib.FMT_BINARY)).decode()
    what = "Setting the environment variables of cua-spacesd"
    _require_success(await executor.write_file(path, content, permissions=0o600), what)
    # Merge keeps existing keys, so the old ones are deleted first.
    _require_success(
        await executor.run_command(
            _SPACESD_AGENT_SH + f"""T={path}; trap 'rm -f "$T"' EXIT; B=/usr/libexec/PlistBuddy
[ -f "$P" ] || {{ echo "cua-spacesd has no launch agent" >&2; exit 1; }}
"$B" -c "Add :EnvironmentVariables dict" "$P" >/dev/null 2>&1
for K in {" ".join(values)}; do
    "$B" -c "Delete :EnvironmentVariables:$K" "$P" >/dev/null 2>&1
done
"$B" -c "Merge $T :EnvironmentVariables" "$P" && chmod 600 "$P\""""
        ),
        what,
    )


def _lume_path() -> str | None:
    """Return the path to the lume binary, or None if not found."""
    # Check PATH first
    import shutil

    if shutil.which("lume"):
        return "lume"
    # Common install location not always in PATH (e.g. ~/.local/bin)
    local_bin = os.path.expanduser("~/.local/bin/lume")
    if os.path.isfile(local_bin) and os.access(local_bin, os.X_OK):
        return local_bin
    return None


_LOOPBACK_HOSTS = ("localhost", "127.0.0.1", "::1", "[::1]")


def _api_token(host: str) -> str | None:
    """The token ``lume serve`` at *host* requires, or None if there is none.

    ``LUME_API_TOKEN``, else the ``server.token`` file Lume keeps in its home.
    The file holds this Mac's token, so it is used for loopback hosts only.
    """
    token = os.environ.get("LUME_API_TOKEN", "").strip()
    if token:
        return token
    if host not in _LOOPBACK_HOSTS:
        return None
    lume_home = os.environ.get("LUME_HOME", "")
    for home in ([lume_home] if lume_home.strip() else []) + ["~/.lume"]:
        try:
            with open(os.path.join(os.path.expanduser(home), "server.token")) as f:
                token = f.read().strip()
        except (OSError, UnicodeDecodeError):
            continue
        if token:
            return token
    return None


def _vm_url(lume_url: str, name: str, action: str = "") -> str:
    """The URL of the VM ``name``. A name that would lead to another URL is
    refused: ``cua-ckpt-x/../box`` is the VM ``box`` once ``..`` is resolved."""
    if name in ("", ".", "..") or any(c in "/\\?#%" or not c.isprintable() for c in name):
        raise ValueError(f"Invalid Lume VM name {name!r}")
    return f"{lume_url}/lume/vms/{name}{action}"


def _base_vm_name(oci_ref: str) -> str:
    """Return a stable base-VM name for an OCI image ref (12-char sha256 prefix)."""
    import hashlib

    digest = hashlib.sha256(oci_ref.encode()).hexdigest()[:12]
    return f"cua-base-{digest}"


def _resp_detail(resp: "httpx.Response") -> str:
    try:
        return str(resp.json())
    except Exception:
        return resp.text


def _is_stopped(status: Optional[str]) -> bool:
    return status in ("stopped", "stop", "suspended")


def _has_run_overrides(opts: dict) -> bool:
    """Whether *opts* asks ``_run_vm`` for settings beyond SDK resume defaults."""
    for key, value in opts.items():
        if key == "no_display" and value is True:
            continue
        if key == "shared_directories" and not value:
            continue
        return True
    return False


def _parse_created_at(vm: dict) -> Optional[float]:
    """Extract a positive Unix-epoch creation timestamp (seconds) from a Lume VM dict."""
    raw = vm.get("created_at")
    if raw is None:
        raw = vm.get("createdAt")
    if raw is None or isinstance(raw, bool):
        return None
    if isinstance(raw, (int, float)):
        value = float(raw)
        return value if math.isfinite(value) and value > 0 else None
    if isinstance(raw, str):
        text = raw.strip()
        if not text:
            return None
        try:
            dt = datetime.fromisoformat(text)
        except ValueError:
            return None
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        value = dt.timestamp()
        return value if math.isfinite(value) and value > 0 else None
    return None


def _has_lume() -> bool:
    return _lume_path() is not None


async def _lume_ssh(name: str, command: str) -> None:
    """Run ``command`` in the VM ``name``; it does not outlive a timeout or a
    cancelled caller. Raises when it fails. Every local user can read
    ``command``: no secrets in it."""
    proc = await asyncio.create_subprocess_exec(
        _lume_path() or "lume",
        "ssh",
        name,
        "--",
        command,
        stdout=asyncio.subprocess.DEVNULL,
        stderr=asyncio.subprocess.DEVNULL,
    )
    try:
        code = await asyncio.wait_for(proc.wait(), timeout=30)
    except BaseException:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()
        raise
    if code != 0:
        raise RuntimeError(f"A command in Lume VM {name!r} failed (exit {code})")


class LumeRuntime(NativeRuntime):
    """Runs macOS VMs via Lume, through the cua SDK."""

    runtime_type = "lume"
    env_ready_timeout = 300.0

    def __init__(
        self,
        *,
        lume_host: str = "localhost",
        lume_port: int = LUME_PROVIDER_PORT,
        api_port: int = LUME_API_PORT,
        ephemeral: bool = True,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
    ):
        super().__init__(ephemeral=ephemeral, cpus=cpus, memory_mb=memory_mb)
        self.lume_host = lume_host
        self.lume_port = lume_port
        self.api_port = api_port

    @property
    def _lume_url(self) -> str:
        return f"http://{self.lume_host}:{self.lume_port}"

    def _client(self, timeout: float) -> httpx.AsyncClient:
        """An HTTP client that sends Lume's API token with every request."""
        token = _api_token(self.lume_host)
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        # A proxy from the environment would receive the token for this Mac's Lume.
        return httpx.AsyncClient(
            timeout=timeout, headers=headers, trust_env=self.lume_host not in _LOOPBACK_HOSTS
        )

    def _is_local_lume(self) -> bool:
        """Whether this runtime targets the local default Lume server.

        The loopback set matches the rest of the file (``_LOOPBACK_HOSTS`` and
        ``_api_token``): an IPv6 loopback host (``::1`` / ``[::1]``) still names
        the local Mac, so sandbox-state lookups and post-restart VNC delivery
        must recognize it as local.
        """
        return self.lume_host in _LOOPBACK_HOSTS and self.lume_port == LUME_PROVIDER_PORT

    def _is_sdk_managed(self, name: str) -> bool:
        """Whether *name* is a local Lume sandbox recorded by the cua SDK."""
        if not self._is_local_lume():
            return False
        from cua_sandbox import sandbox_state

        state = sandbox_state.load(name)
        return (
            state is not None
            and is_native_state(state)
            and state.get("runtime_type") == self.runtime_type
        )

    def _os(self, image: Image) -> str:
        return image.os_type or "macos"

    async def _image_ref(self, image: Image, name: str, **opts) -> str:
        oci_ref = _macos_ref(image)
        return f"lume:{oci_ref}"

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        info = await super().start(image, name, **opts)
        try:
            await self._deliver_vnc_config(name, self._lume_url)
        except BaseException:  # cancelled: the caller gets no handle to end the VM with
            if not info.preexisting:
                await self._delete_quietly(name)
                self._ephemeral_by_name.pop(name, None)
            raise
        return info

    async def _run_vm(self, name: str, lume_url: str, opts: dict) -> None:
        """POST /lume/vms/{name}/run and raise on failure."""
        async with self._client(timeout=120) as client:
            run_resp = await client.post(
                _vm_url(lume_url, name, "/run"),
                json={
                    "noDisplay": opts.get("no_display", True),
                    "sharedDirectories": opts.get("shared_directories", []),
                },
                timeout=120,
            )
        if run_resp.status_code >= 400:
            try:
                detail = run_resp.json()
            except Exception:
                detail = run_resp.text
            raise RuntimeError(f"Lume failed to run VM '{name}': {detail}")

    # ── Checkpoint / fork primitives ─────────────────────────────────────────

    async def ensure_base(self, image: Image, base_name: str):  # -> CheckpointInfo
        """Pull an OCI image into a stopped golden base VM, if it doesn't exist yet.

        Idempotent — if *base_name* already exists and is stopped, returns
        immediately.  Raises if the base VM is running, because cloning a live VM
        can produce dirty or inconsistent clones.
        The base VM is never started; it only serves as a fork source.
        """
        import time

        from cua_sandbox.runtime.base import CheckpointInfo

        lume_url = f"http://{self.lume_host}:{self.lume_port}"
        async with self._client(timeout=30) as client:
            resp = await client.get(_vm_url(lume_url, base_name))
        if resp.status_code == 200:
            vm = resp.json()
            if vm.get("status") == "running":
                raise RuntimeError(
                    f"Base VM '{base_name}' is running — stop it before using as a clone source"
                )
            if vm.get("status") in ("stopped", "suspended"):
                logger.info(f"Base VM '{base_name}' already exists (stopped) — skipping pull")
                created_at = _parse_created_at(vm)
                return CheckpointInfo(
                    name=base_name,
                    runtime_type="lume",
                    created_at=created_at if created_at is not None else 0.0,
                )

        oci_ref = _macos_ref(image)
        logger.info(f"Pulling base image '{oci_ref}' → '{base_name}' (first time only)...")
        pull_payload: dict = {"image": oci_ref, "name": base_name}
        parts = oci_ref.split("/")
        if len(parts) >= 3 and "." in parts[0]:
            pull_payload = {
                "image": "/".join(parts[2:]),
                "name": base_name,
                "registry": parts[0],
                "organization": parts[1],
            }
        await self._pull_vm(base_name, lume_url, pull_payload)
        created_at = await self._fetch_created_at(base_name, lume_url)
        return CheckpointInfo(
            name=base_name,
            runtime_type="lume",
            created_at=created_at if created_at is not None else time.time(),
        )

    async def fork(self, base_name: str, new_name: str, **opts) -> None:
        """Clone a stopped VM *base_name* → *new_name* via APFS clonefile (instant).

        The source VM must be stopped before calling this — cloning a running VM
        risks dirty state or clone failures.
        """
        lume_url = f"http://{self.lume_host}:{self.lume_port}"
        logger.info(f"Cloning base VM '{base_name}' → '{new_name}'")
        async with self._client(timeout=60) as client:
            resp = await client.post(
                f"{lume_url}/lume/vms/clone",
                json={"name": base_name, "newName": new_name},
                timeout=60,
            )
        if resp.status_code >= 400:
            try:
                detail = resp.json()
            except Exception:
                detail = resp.text
            raise RuntimeError(f"Lume clone '{base_name}' → '{new_name}' failed: {detail}")
        logger.info(f"Cloned '{base_name}' → '{new_name}' successfully")

    async def _vm_status(self, name: str, lume_url: str) -> Optional[str]:
        """The VM's Lume status, or None when Lume has no such VM."""
        async with self._client(timeout=30) as client:
            resp = await client.get(_vm_url(lume_url, name))
        if resp.status_code < 400:
            return str(resp.json().get("status") or "").lower()
        detail = _resp_detail(resp)
        # Lume reports a missing VM as an error message, not always as a 404.
        if resp.status_code == 404 or "not found" in detail.lower():
            return None
        raise RuntimeError(f"Lume could not read VM '{name}': {detail}")

    async def _wait_for_stop(self, name: str, lume_url: str, *, failure: str = "") -> None:
        """Wait until Lume reports *name* stopped and still present."""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + self._STOP_SETTLE_TIMEOUT
        while True:
            status = await self._vm_status(name, lume_url)
            if status is None:
                raise RuntimeError(f"Lume VM '{name}' no longer exists after stopping it")
            if _is_stopped(status):
                return
            if loop.time() >= deadline:
                reason = f": {failure}" if failure else ""
                raise RuntimeError(f"Lume VM '{name}' did not stop (status {status!r}){reason}")
            await asyncio.sleep(self._STOP_POLL_INTERVAL)

    async def _stop_vm(self, name: str, lume_url: str) -> None:
        """Stop the VM and return once Lume reports it stopped. Never deletes it."""
        failure = ""
        try:
            async with self._client(timeout=self._STOP_TIMEOUT) as client:
                resp = await client.post(_vm_url(lume_url, name, "/stop"), json={})
            if resp.status_code >= 400:
                failure = _resp_detail(resp)
        except httpx.TransportError as exc:
            # Lume can drop the connection of a stop it carries out.
            failure = str(exc) or type(exc).__name__
        await self._wait_for_stop(name, lume_url, failure=failure)

    async def _restart_vm(self, name: str, lume_url: str, opts: dict, *, recorded: bool) -> None:
        """Boot *name* again after a checkpoint, unless it is still running.

        SDK-managed local VMs resume through the SDK so they keep their setup
        share (the cua-spacesd token), published ports and network settings.
        Default-equivalent options (``no_display=True`` and empty
        ``shared_directories``) still use SDK resume; non-default run options
        (such as ``no_display=False`` or non-empty ``shared_directories``) call
        ``lume serve`` directly without the SDK setup share, published ports or
        network gateway.
        """
        if not _is_stopped(await self._vm_status(name, lume_url)):
            return
        if recorded and not _has_run_overrides(opts):
            # The SDK boots it as start() did: with its setup share (the
            # cua-spacesd token) and its published ports.
            await self.resume(None, name)
        else:
            await self._run_vm(name, lume_url, opts)
        if self._is_local_lume():
            await self._deliver_vnc_config(name, lume_url)

    # `lume serve` answers a stop within its own shutdown budget.
    _STOP_TIMEOUT = 120.0
    # How long the VM may take to be reported stopped after that answer.
    _STOP_SETTLE_TIMEOUT = 15.0
    _STOP_POLL_INTERVAL = 0.5

    # Prefix used to distinguish checkpoint VMs from ordinary sandboxes
    _CHECKPOINT_PREFIX = "cua-ckpt-"

    async def checkpoint(self, name: str, checkpoint_name: str, **opts):  # -> CheckpointInfo
        """Stop *name*, clone it into a checkpoint, then restart *name*.

        Stops, clones and restarts, so clones are always taken from a stopped
        VM. *name* is never deleted, ephemeral or not. Raises ``RuntimeError``
        without cloning when *name* does not exist or cannot be stopped.

        Local SDK-managed VMs are suspended and resumed through the SDK so they
        keep their setup share, published ports and network settings, unless
        ``opts`` passes non-default run options (anything other than
        ``no_display=True`` and an empty ``shared_directories``).
        """
        import time

        from cua_sandbox.runtime.base import CheckpointInfo

        lume_url = f"http://{self.lume_host}:{self.lume_port}"

        # Enforce the naming prefix so list/delete_checkpoint stay scoped
        if not checkpoint_name.startswith(
            self._CHECKPOINT_PREFIX
        ) and not checkpoint_name.startswith("cua-base-"):
            checkpoint_name = f"{self._CHECKPOINT_PREFIX}{checkpoint_name}"

        status = await self._vm_status(name, lume_url)
        if status is None:
            raise RuntimeError(f"Cannot checkpoint '{name}': Lume has no such VM")
        if status == "running":
            recorded = self._is_sdk_managed(name)
            use_sdk = recorded and not _has_run_overrides(opts)
            try:
                logger.info(f"Stopping '{name}' before checkpoint clone")
                if use_sdk:
                    # Suspend via the SDK while running so its state file,
                    # network gateway and cached handle stay in sync.
                    await self.suspend(name)
                    await self._wait_for_stop(name, lume_url)
                else:
                    await self._stop_vm(name, lume_url)
                await self.fork(name, checkpoint_name)
            finally:
                logger.info(f"Restarting '{name}' after checkpoint clone")
                await self._restart_vm(name, lume_url, opts, recorded=recorded)
        elif _is_stopped(status):
            await self.fork(name, checkpoint_name)
        else:
            raise RuntimeError(f"Cannot checkpoint '{name}' while its status is {status!r}")

        created_at = await self._fetch_created_at(checkpoint_name, lume_url)
        return CheckpointInfo(
            name=checkpoint_name,
            runtime_type="lume",
            created_at=created_at if created_at is not None else time.time(),
            metadata={"source": name},
        )

    async def _fetch_created_at(self, name: str, lume_url: str) -> Optional[float]:
        """Read a VM's creation timestamp from Lume, or None if unavailable."""
        try:
            async with self._client(timeout=10) as client:
                resp = await client.get(_vm_url(lume_url, name))
            if resp.status_code == 200:
                data = resp.json()
                if isinstance(data, dict):
                    return _parse_created_at(data)
        except (httpx.HTTPError, ValueError) as exc:
            logger.debug(f"Could not read createdAt for '{name}': {exc}")
        return None

    async def list_checkpoints(self):  # -> list[CheckpointInfo]
        """Return VMs that are checkpoints (cua-base-* or cua-ckpt-* prefix)."""
        from cua_sandbox.runtime.base import CheckpointInfo

        vms = await self.list()
        checkpoints = []
        for v in vms:
            name = v["name"]
            if name.startswith("cua-base-") or name.startswith(self._CHECKPOINT_PREFIX):
                created_at = _parse_created_at(v)
                checkpoints.append(
                    CheckpointInfo(
                        name=name,
                        runtime_type="lume",
                        created_at=created_at if created_at is not None else 0.0,
                    )
                )
        return checkpoints

    async def delete_checkpoint(self, checkpoint_name: str) -> None:
        """Delete a checkpoint VM. Only operates on cua-base-* / cua-ckpt-* names."""
        if not checkpoint_name.startswith("cua-base-") and not checkpoint_name.startswith(
            self._CHECKPOINT_PREFIX
        ):
            raise ValueError(
                f"'{checkpoint_name}' does not look like a checkpoint "
                f"(expected 'cua-base-' or '{self._CHECKPOINT_PREFIX}' prefix)"
            )
        # By the same server that made and lists it, which need not be this Mac's.
        lume_url = f"http://{self.lume_host}:{self.lume_port}"
        async with self._client(timeout=60) as client:
            resp = await client.delete(_vm_url(lume_url, checkpoint_name))
        if resp.status_code >= 400:
            raise RuntimeError(
                f"Lume could not delete checkpoint '{checkpoint_name}': {_resp_detail(resp)}"
            )

    # ── Internal pull helper ──────────────────────────────────────────────────

    async def _pull_vm(self, name: str, lume_url: str, pull_payload: dict) -> None:
        """Pull an OCI image into a stopped VM named *name*.

        Tries /lume/pull/start (async with progress polling) first, falls back
        to the synchronous /lume/pull for older lume versions.
        """
        async with self._client(timeout=30) as client:
            try:
                start_resp = await self._pull_start_with_retry(lume_url, pull_payload)
            except (httpx.ReadError, httpx.RemoteProtocolError):
                # lume v0.3.x — sync pull
                logger.info("Lume /pull/start unavailable, falling back to synchronous pull...")
                print("\rPulling macOS image...", end="", flush=True, file=sys.stderr)
                try:
                    sync_resp = await client.post(
                        f"{lume_url}/lume/pull", json=pull_payload, timeout=1800
                    )
                    if sync_resp.status_code >= 400:
                        raise RuntimeError(
                            f"Lume pull failed for '{name}': {_resp_detail(sync_resp)}"
                        )
                except (httpx.ReadError, httpx.RemoteProtocolError):
                    check = await client.get(_vm_url(lume_url, name), timeout=10)
                    if check.status_code != 200 or check.json().get("status") in (
                        "",
                        None,
                        "error",
                    ):
                        raise RuntimeError(
                            f"Lume pull failed for '{name}': connection dropped and VM not found"
                            " (check GITHUB_TOKEN is set in lume's LaunchAgent plist)"
                        )
                print(file=sys.stderr)
                return

            if start_resp.status_code == 404:
                # Older lume without /pull/start
                try:
                    pull_resp = await client.post(
                        f"{lume_url}/lume/pull", json=pull_payload, timeout=1800
                    )
                except (httpx.ReadError, httpx.RemoteProtocolError):
                    check = await client.get(_vm_url(lume_url, name), timeout=10)
                    if check.status_code != 200 or check.json().get("status") in (
                        "",
                        None,
                        "error",
                    ):
                        raise RuntimeError(
                            f"Lume pull failed for '{name}': connection dropped and VM not found"
                        )
                    return
                if pull_resp.status_code >= 400:
                    raise RuntimeError(f"Lume pull failed for '{name}': {_resp_detail(pull_resp)}")
                return

            if start_resp.status_code >= 400:
                raise RuntimeError(
                    f"Lume pull/start failed for '{name}': {_resp_detail(start_resp)}"
                )

            # Poll until pull completes
            logger.info(f"Pulling image for '{name}'...")
            pull_deadline = asyncio.get_event_loop().time() + 1800
            last_progress = -1.0
            while asyncio.get_event_loop().time() < pull_deadline:
                try:
                    poll = await client.get(_vm_url(lume_url, name), timeout=10)
                except httpx.TransportError:  # one slow or dropped poll; the pull goes on
                    await asyncio.sleep(3)
                    continue
                if poll.status_code == 200:
                    data = poll.json()
                    status = data.get("status", "")
                    progress = data.get("downloadProgress")
                    if progress is not None and progress != last_progress:
                        print(
                            f"\rPulling macOS image: {progress:.0f}%",
                            end="",
                            flush=True,
                            file=sys.stderr,
                        )
                        last_progress = progress
                    if status == "pulling":
                        await asyncio.sleep(3)
                        continue
                    if "error" in status.lower():
                        raise RuntimeError(
                            f"Lume pull failed for '{name}': {data.get('message', status)}"
                        )
                    break
                elif poll.status_code >= 400:
                    data = {}
                    try:
                        data = poll.json()
                    except Exception:
                        pass
                    raise RuntimeError(
                        f"Lume pull failed for '{name}': {data.get('message', poll.text)}"
                    )
                await asyncio.sleep(3)
            else:
                raise TimeoutError(f"Lume pull for '{name}' did not complete within 1800s")
            if last_progress >= 0:
                print(file=sys.stderr)

    async def _pull_start_with_retry(
        self, lume_url: str, payload: dict, retries: int = 3
    ) -> httpx.Response:
        """POST /lume/pull/start with retry for spurious 'Invalid request body' 400s.

        Lume's custom HTTP server reads with minimumIncompleteLength=1, so on a
        fresh TCP connection the body can arrive after the first receive() returns,
        causing a spurious 400.  A brief pause + retry recovers reliably.
        """
        last_resp: httpx.Response | None = None
        for attempt in range(retries):
            if attempt > 0:
                await asyncio.sleep(1)
            async with self._client(timeout=30) as pull_client:
                resp = await pull_client.post(
                    f"{lume_url}/lume/pull/start",
                    json=payload,
                    timeout=30,
                )
            if resp.status_code != 400 or "Invalid request body" not in resp.text:
                return resp  # success or a real error
            logger.warning(
                "pull/start got 'Invalid request body' (attempt %d/%d), retrying...",
                attempt + 1,
                retries,
            )
            last_resp = resp
        return last_resp  # type: ignore[return-value]

    async def _apply_layers(self, info: RuntimeInfo, image: "Image") -> None:
        """Apply image layers (run, brew_install, env, copy, etc.) via cua-spacesd."""
        env_items = getattr(image, "_env", ())
        file_items = getattr(image, "_files", ())
        has_work = image._layers or file_items
        if not has_work and not env_items:
            return
        from cua_sandbox.builder.executor import LayerExecutor

        executor = await LayerExecutor.for_sandbox(
            info.native, os_type=image.os_type, ready_timeout=self.env_ready_timeout
        )
        if env_items:
            from cua_sandbox.builder.build import _apply_env

            await _apply_env(executor, image)
            if image.os_type == "macos":
                # The guest daemon (cua-spacesd) runs under launchd with an
                # explicit EnvironmentVariables dict in its plist and ignores
                # launchctl setenv, so the variables go into the plist too.
                await _set_agent_env(executor, env_items)
                # Reload via lume ssh from the host — bootout from inside the
                # guest would kill the daemon that is executing this command.
                reload_cmd = (
                    _SPACESD_AGENT_SH + 'launchctl bootout "gui/$(id -u)/$L" 2>/dev/null; '
                    'launchctl bootstrap "gui/$(id -u)" "$P"'
                )
                await _lume_ssh(info.name, reload_cmd)
                # The driver restarted: reconnect once it answers again.
                executor = await LayerExecutor.for_sandbox(
                    info.native, os_type=image.os_type, ready_timeout=self.env_ready_timeout
                )
        for src, dst in file_items:
            await executor.execute_layers([{"type": "copy", "src": src, "dst": dst}])
        if image._layers:
            await executor.execute_layers(list(image._layers))

    async def _deliver_vnc_config(self, name: str, lume_url: str) -> None:
        """Write the current VNC port into ~/.vnc.env inside the VM.

        Lume v0.3.x doesn't auto-deliver VNC config via VirtioFS, so the noVNC
        proxy (websockify) inside the VM may use a stale cached port from a
        previous run.  We push the live port via `lume ssh` and restart
        websockify so noVNC always connects to the correct VNC endpoint.
        cua-spacesd captures the display natively and needs no VNC config.

        The password stays on this host. websockify only forwards bytes and does
        not need it, and every local user can read a command line.
        """
        try:
            async with self._client(timeout=10) as client:
                resp = await client.get(_vm_url(lume_url, name))
                data = resp.json()
                vnc_url = data.get("vncUrl") or data.get("vnc_url")
                if not vnc_url:
                    return  # no VNC info — nothing to deliver
                # Parse vnc://:PASSWORD@HOST:PORT
                import re

                m = re.match(r"vnc://:[^@]*@[^:]+:(\d+)", vnc_url)
                if not m:
                    return
                port = m.group(1)
            # Write vnc.env and kill websockify so supervisord revives it with
            # the new config.  launchctl/supervisorctl restarts are unreliable
            # from a non-GUI SSH session, so pkill is more reliable.
            await _lume_ssh(
                name,
                f"echo VNC_PORT={port} > ~/.vnc.env && "
                "pkill -f 'python.*websockify' 2>/dev/null || true",
            )
            logger.info(f"Delivered VNC config to '{name}' (port {port})")
        except Exception as exc:
            logger.debug(f"VNC config delivery skipped for '{name}': {exc}")

    async def _wait_for_ip(self, name: str, lume_url: str, timeout: float = 300) -> str:
        deadline = asyncio.get_event_loop().time() + timeout
        async with self._client(timeout=10) as client:
            while asyncio.get_event_loop().time() < deadline:
                resp = await client.get(_vm_url(lume_url, name))
                data = resp.json()
                status = data.get("status", "")
                if status == "stopped":
                    raise RuntimeError(f"Lume VM '{name}' is stopped — failed to start")
                ip = data.get("ip_address") or data.get("ipAddress")
                if ip and ip != "unknown" and not ip.startswith("0.0.0.0"):
                    return ip
                await asyncio.sleep(3)
        raise TimeoutError(f"Lume VM {name} did not get an IP within {timeout}s")

    async def list(self) -> list[dict]:
        """List all Lume VMs."""
        lume_url = f"http://{self.lume_host}:{self.lume_port}"
        try:
            async with self._client(timeout=10) as client:
                resp = await client.get(f"{lume_url}/lume/vms")
        except httpx.ConnectError:
            return []  # no server runs, so no VM does
        # An error of the server does not mean that there are no VMs.
        except httpx.HTTPError as error:
            raise RuntimeError(f"Lume could not list its VMs: {error!r}") from error
        if resp.status_code != 200:
            raise RuntimeError(f"Lume could not list its VMs: HTTP {resp.status_code}")
        try:
            vms = resp.json()
        except ValueError as error:
            raise RuntimeError("Lume did not answer with a list of VMs") from error
        if isinstance(vms, dict):
            vms = vms.get("vms")
        if not isinstance(vms, list):
            raise RuntimeError("Lume did not answer with a list of VMs")
        result = []
        for vm in vms:
            raw = vm.get("status", "").lower()
            if raw == "running":
                status = "running"
            elif raw in ("stopped", "stop"):
                status = "suspended"
            else:
                status = raw
            result.append(
                {
                    "name": vm.get("name", ""),
                    "status": status,
                    "runtime_type": "lume",
                    "os_type": "macos",
                    "ip_address": vm.get("ip_address") or vm.get("ipAddress"),
                    "created_at": _parse_created_at(vm),
                }
            )
        return result

"""Local runtimes on the ``cua`` SDK (cua-vmm): containers (gVisor), QEMU, Lume.

``DockerRuntime``, the QEMU runtimes and ``LumeRuntime`` are thin adapters
over :class:`NativeRuntime`: the SDK provisions the backend (``runsc`` for
containers, QEMU firmware/accel, ``lume serve``), starts the instance, publishes
its ports and persists ``~/.cua/sandboxes/<name>.json`` in the format
``sandbox_state`` reads. Readiness is daemon-agnostic: the backend reports
the instance running, plus the image's own ``server_port`` probe when one is
declared.

Image layers (``pip_install``, ``run``, ``copy``, ``env``, ...) on a container
image are built into the local container engine before boot (cached by
content hash, ``cua-b-<hash>``), so they work on any image. A VM image takes them after
boot through cua-spacesd, and only when it runs one (otherwise
:class:`~cua_sandbox.Unsupported`). Either way they run once, when the sandbox
is made: a create that returns an existing sandbox leaves its guest as it is.
"""

from __future__ import annotations

import logging
import os
import secrets
from typing import Any, Optional

from cua_sandbox._sdk import (
    ENV_SERVICE,
    SPACESD_PORT,
    daemon_runtime,
    local_runtime,
    millis,
    native,
)
from cua_sandbox.image import Image
from cua_sandbox.runtime.base import Runtime, RuntimeInfo

logger = logging.getLogger(__name__)

#: runtime_type values the SDK writes to state files.
NATIVE_RUNTIME_TYPES = frozenset({"container", "qemu", "lume", "qemu-docker", "managed"})


#: In the record of a sandbox: whether image steps are still to run in its guest.
_STEPS_PENDING = "image_steps_pending"


def _require_spacesd_for_layers(ref: str) -> None:
    """VM images take layers after boot through cua-spacesd: refuse one
    that does not run it (or whose registry cannot say) before booting."""
    from cua_sandbox._sdk import Unsupported

    kind, _, reference = ref.partition(":")
    backend = {"vm": "vm", "lume": "lume", "container": "container", "docker": "container"}
    has = None
    if kind in backend and reference:
        n = native()
        try:
            has = n.resolve_image(reference, backend[kind], None).spacesd
        except n.CuaError as error:
            logger.debug("could not read %s for cua-spacesd: %s", reference, error)
    if has is not True:
        what = "a VM image" if kind in ("vm", "lume", "disk") else "these layers"
        raise Unsupported(
            f"image layers on {what} ({ref}) are applied after boot through "
            "cua-spacesd, which this image does not run. Use a container image "
            "with pip_install/uv_install/apt_install/run/copy/env (they build locally), "
            "or bake them into the image"
        )


def is_native_state(state: Optional[dict]) -> bool:
    """Whether a state file was written by the SDK (it records ``services``)."""
    return bool(state) and "services" in state


def _reusable(state: dict) -> bool:
    """Whether a persistent create may return the sandbox of this record, as the
    SDK does for a local sandbox of its own.

    Not one that an ``ephemeral()`` block is about to delete, and not one the SDK
    does not run: it would start another machine and replace the record, the only
    trace of the first one's disk or cloud instance.
    """
    if state.get("ephemeral") is True:
        return False
    runtime_type = state.get("runtime_type")
    if runtime_type in ("docker", "qemu-docker", "lume"):
        return True
    return is_native_state(state) and runtime_type != "direct" and "contrib_provider" not in state


def _status_word(status: Any) -> str:
    n = native()
    return {
        n.SandboxStatus.RUNNING: "running",
        n.SandboxStatus.SUSPENDED: "suspended",
        n.SandboxStatus.STOPPED: "stopped",
        n.SandboxStatus.PROVISIONING: "provisioning",
    }.get(status, "unknown")


def runtime_info_from_state(
    name: str, state: dict, *, handle: Any = None, environment: Optional[str] = None
) -> RuntimeInfo:
    """``RuntimeInfo`` from an SDK-written state file."""
    exposed = {int(g): int(h) for g, h in (state.get("exposed_ports") or {}).items()}
    token = state.get("env_token")
    # The SDK records `env` only when the image carries cua-spacesd (its
    # port is published); older state files have no services at all.
    services = state["services"] if "services" in state else {ENV_SERVICE: SPACESD_PORT}
    has_env = ENV_SERVICE in services
    env_guest = int(services.get(ENV_SERVICE) or SPACESD_PORT)
    api_port = (exposed.get(env_guest) or state.get("api_port") or 0) if has_env else 0
    info = RuntimeInfo(
        host=state.get("host") or "127.0.0.1",
        api_port=int(api_port),
        vnc_port=state.get("vnc_port"),
        qmp_port=state.get("qmp_port"),
        name=name,
        environment=environment or state.get("os_type"),
        guest_server_port=env_guest if has_env else None,
        exposed_ports={g: h for g, h in exposed.items() if g != env_guest or not has_env} or None,
        native=handle,
        env_token=token,
    )
    return info


class NativeRuntime(Runtime):
    """A local runtime backed by the SDK's ``Sandboxes`` (provider = local).

    Subclasses choose the backend with :meth:`_image_ref` (``container:<ref>``,
    ``vm:<ref>``, ``disk:<path>`` or ``lume:<ref>``).
    """

    #: runtime_type label kept in Python-facing listings.
    runtime_type = "local"
    #: The SDK provider (``ProviderKind`` member name) and ``on`` word.
    provider_kind = "LOCAL"
    on: Optional[str] = None
    #: How long the first interface call waits for cua-spacesd after boot.
    env_ready_timeout = 120.0

    def __init__(
        self,
        *,
        ephemeral: bool = True,
        cpus: Optional[int] = None,
        memory_mb: Optional[int] = None,
        ready_timeout: float = 900.0,
        server_port: Optional[int] = None,
        environment: Optional[dict[str, str]] = None,
    ) -> None:
        self.ephemeral = ephemeral
        self.cpus = cpus
        self.memory_mb = memory_mb
        self.ready_timeout = ready_timeout
        self.server_port = server_port
        self.environment = dict(environment or {})
        self._ephemeral_by_name: dict[str, bool] = {}

    # ── subclass hooks ───────────────────────────────────────────────────

    async def _image_ref(self, image: Image, name: str, **opts: Any) -> str:
        raise NotImplementedError

    def _os(self, image: Image) -> str:
        return image.os_type or "linux"

    #: Whether this runtime mints the spacesd token itself (containers).
    #: Otherwise the SDK mints one for Linux VMs (cloud-init, the
    #: /run/cua/env-token contract) and macOS VMs (the Lume setup share) and
    #: keeps it in the sandbox record, which ``_info`` reads back.
    delivers_guest_env = False

    def _env_token(self) -> Optional[str]:
        """The spacesd token for a new sandbox.

        ``CUA_SANDBOX_ENV_TOKEN`` (a token baked into the image as
        /etc/cua/env-token) wins; otherwise a fresh per-sandbox token when the
        backend delivers it to the guest (libs/images ensure-env-token.sh reads
        CUA_ENV_TOKEN), else none.
        """
        configured = os.environ.get("CUA_SANDBOX_ENV_TOKEN")
        if configured:
            return configured
        return secrets.token_urlsafe(24) if self.delivers_guest_env else None

    # ── Runtime API ──────────────────────────────────────────────────────

    async def start(self, image: Image, name: str, **opts: Any) -> RuntimeInfo:
        from cua_sandbox import sandbox_state

        ephemeral_opt = opts.pop("ephemeral", None)
        ephemeral = self.ephemeral if ephemeral_opt is None else bool(ephemeral_opt)
        # The SDK answers a create under a recorded name with that sandbox. An
        # ephemeral one would then delete a sandbox it did not make.
        existing = sandbox_state.load(name)
        if existing is not None and (ephemeral or not _reusable(existing)):
            raise sandbox_state.name_taken(name)
        # The portable sandbox options (Sandbox.create(command=, env=,
        # services=, wait_for=)).
        command = opts.pop("command", None)
        extra_env = dict(opts.pop("env", None) or {})
        services = dict(opts.pop("services", None) or {})
        wait_for = list(opts.pop("wait_for", None) or [])
        from cua_sandbox.containers import sidecars_of

        sidecars = sidecars_of(opts.pop("sidecars", None))
        # What kind and which engine (Sandbox.create(kind=, runtime=)); the
        # SDK checks them against the image prefix this adapter picks.
        kind = opts.pop("kind", None)
        legacy_engine = opts.pop("container_runtime", None)
        engine = opts.pop("runtime", None) or legacy_engine
        # "none" cuts guest egress (QEMU); the backend refuses it where it
        # cannot (containers, Lume). Unset: outbound network.
        network = opts.pop("network", None)
        # A pool to take a ready sandbox from (`create_pool`; `cua daemon`
        # keeps it).
        pool = opts.pop("pool", None)
        # The caller's readiness budget (``time_to_start``), else this
        # runtime's own.
        ready_timeout = opts.pop("ready_timeout", None) or self.ready_timeout
        n = native()
        ref = await self._image_ref(image, name, **opts)
        # Layers on a container image: a local build before boot (any
        # image). On a VM: applied after boot, which needs cua-spacesd.
        build = None
        if image._layers or image._files or image._env:
            from cua_sandbox.containers import buildable

            if ref.startswith(("container:", "docker:")) and buildable(image):
                from cua_sandbox.containers import image_build

                build = image_build(image)
            else:
                # A VM, or layers a container build cannot run (app_install,
                # brew_install, ...): after boot, through cua-spacesd.
                _require_spacesd_for_layers(ref)
        # Post-boot layers may supply what a probe waits for (a declared server,
        # say), so those probes run after the layers, not during create.
        post_boot = build is None and bool(image._layers or image._files or image._env)
        # 3211 is published (and `env` reported) only when the image carries
        # cua-spacesd: the SDK decides from the image, so `env` is implicit.
        ports = sorted({SPACESD_PORT, *image._ports, *services.values()})
        probes = [p.native() for p in wait_for]
        if self.server_port is not None:
            ports = sorted({*ports, self.server_port})
            probes.append(n.ReadinessProbe(port=self.server_port))
            services["server"] = self.server_port
        # The cua-spacesd of a sandbox that is there keeps the token it was started
        # with, and the SDK records whichever one it is given.
        token = self._env_token() if existing is None else existing.get("env_token")
        options = n.SandboxCreateOptions(
            on=self.on or "local",
            image=ref,
            name=name,
            token=token,
            os=self._os(image),
            cpus=opts.get("cpu_count") or self.cpus,
            memory_mb=opts.get("memory_mb") or self.memory_mb,
            ports=ports,
            services=services,
            wait_for=[] if post_boot else probes,
            ready_timeout_ms=millis(ready_timeout),
            env={
                **self.environment,
                **dict(image._env),
                **extra_env,
                **({"CUA_ENV_TOKEN": token} if token else {}),
            },
            command=list(command) if command else None,
            sidecars=[c.native() for c in sidecars],
            registry_secret=image._secret.native() if image._secret is not None else None,
            kind=kind,
            runtime=engine,
            network=network,
            build=build,
            pool=pool,
        )
        logger.info("Starting %s sandbox %r from %s", type(self).__name__, name, ref)
        try:
            # Pools live in `cua daemon`: a create from one goes there (same
            # state directory, so it connects as a local one).
            cua = daemon_runtime() if pool is not None else local_runtime()
            handle = await cua.sandboxes().create(options)
        except (n.CuaError.InvalidPlacement, n.CuaError.InvalidArgument) as error:
            from cua_sandbox._placement import translate

            raise translate(error) from None
        try:
            if existing is None:
                _remember(name, ephemeral=ephemeral, token=token, steps_pending=post_boot)
            else:
                _restore_fields(name, _kept_fields(existing))
            info = self._info(name, handle, image)
            info.preexisting = existing is not None
            # Again on a guest that has them, they would overwrite its files. One
            # whose first create was cut short does not have them all yet.
            if post_boot and (existing is None or existing.get(_STEPS_PENDING) is True):
                await self._apply_layers(info, image)
                sandbox_state.update(name, **{_STEPS_PENDING: False})
            if post_boot and probes:
                await handle.wait_ready(probes, millis(ready_timeout))
        except BaseException:
            if existing is None:
                await self._delete_quietly(name)
            raise
        self._ephemeral_by_name[name] = ephemeral
        if ephemeral:
            logger.debug("sandbox %r is ephemeral; stop() and destroy() delete it", name)
        return info

    def _info(self, name: str, handle: Any, image: Optional[Image]) -> RuntimeInfo:
        from cua_sandbox import sandbox_state

        state = sandbox_state.load(name) or {}
        if not state:
            record = handle.info()
            state = {
                "host": "127.0.0.1",
                "services": dict(record.services),
                "os_type": image.os_type if image else None,
            }
        info = runtime_info_from_state(
            name, state, handle=handle, environment=image.os_type if image else None
        )
        info.env_ready_timeout = self.env_ready_timeout
        return info

    async def _apply_layers(self, info: RuntimeInfo, image: Image) -> None:
        if not (image._layers or image._files or image._env):
            return
        from cua_sandbox.builder.build import _apply_env
        from cua_sandbox.builder.executor import LayerExecutor

        executor = await LayerExecutor.for_sandbox(
            info.native,
            os_type=image.os_type,
            ready_timeout=self.env_ready_timeout,
        )
        await _apply_env(executor, image)
        for src, dst in image._files:
            await executor.execute_layers([{"type": "copy", "src": src, "dst": dst}])
        if image._layers:
            await executor.execute_layers(list(image._layers))

    async def _handle(self, name: str) -> Any:
        return await local_runtime().sandboxes().connect(name)

    async def _delete_quietly(self, name: str) -> None:
        try:
            await local_runtime().sandboxes().delete(name)
        except Exception as error:  # noqa: BLE001 - cleanup after a failed start
            logger.warning("Failed to remove sandbox %r after a failed start: %s", name, error)

    def _is_ephemeral(self, name: str) -> bool:
        """Whether ``name`` is known to have been created ephemeral.

        The sandbox record answers for any process; this runtime's own memory
        answers when there is no record. The constructor's ``ephemeral`` is only
        the default for new sandboxes: it says nothing about an existing one, so
        an unknown sandbox is never ephemeral.
        """
        from cua_sandbox import sandbox_state

        recorded = (sandbox_state.load(name) or {}).get("ephemeral")
        if recorded is None:
            recorded = self._ephemeral_by_name.get(name)
        return recorded is True

    async def stop(self, name: str) -> None:
        """Release the sandbox: delete it when it was created ephemeral, else suspend it.

        A sandbox not known to be ephemeral is kept. Code that needs the sandbox
        afterwards must use :meth:`suspend`, which never deletes.
        """
        if self._is_ephemeral(name):
            await self.delete(name)
        else:
            await self.suspend(name)

    async def delete(self, name: str) -> None:
        """Permanently delete the sandbox, ephemeral or not."""
        await local_runtime().sandboxes().delete(name)
        self._ephemeral_by_name.pop(name, None)

    async def suspend(self, name: str) -> None:
        """Stop the sandbox and keep it, ephemeral or not."""
        saved = _snapshot_fields(name)
        try:
            await (await self._handle(name)).suspend()
        finally:
            _restore_fields(name, saved)

    async def resume(self, image: Optional[Image], name: str, **opts: Any) -> RuntimeInfo:
        saved = _snapshot_fields(name)
        try:
            handle = await self._handle(name)
            await handle.resume()
        finally:
            _restore_fields(name, saved)
        return self._info(name, await self._handle(name), image)

    async def is_ready(self, info: RuntimeInfo, timeout: float = 120) -> bool:
        # Daemon-agnostic: the SDK returned the instance running (and passed
        # any declared server_port probe) before start() returned.
        handle = getattr(info, "native", None)
        if handle is not None and self.server_port is not None:
            n = native()
            await handle.wait_ready([n.ReadinessProbe(port=self.server_port)], millis(timeout))
        return True

    async def list(self) -> list[dict]:
        rows = []
        for record in await local_runtime().sandboxes().list("local"):
            if record.runtime_type not in NATIVE_RUNTIME_TYPES:
                continue
            rows.append(
                {
                    "name": record.name,
                    "status": _status_word(record.status),
                    "runtime_type": record.runtime_type,
                    "image": record.image,
                }
            )
        return rows


def _chmod_owner_only(path: Any) -> None:
    try:
        os.chmod(path, 0o600)
    except OSError:
        pass


def _snapshot_fields(name: str) -> dict[str, Any]:
    """Read Python-side state fields that the SDK may omit when rewriting state."""
    from cua_sandbox import sandbox_state

    return _kept_fields(sandbox_state.load(name) or {})


def _kept_fields(state: dict) -> dict[str, Any]:
    saved: dict[str, Any] = {}
    if isinstance(state.get("ephemeral"), bool):
        saved["ephemeral"] = state["ephemeral"]
    token = state.get("env_token")
    if isinstance(token, str) and token:
        saved["env_token"] = token
    if isinstance(state.get(_STEPS_PENDING), bool):
        saved[_STEPS_PENDING] = state[_STEPS_PENDING]
    return saved


def _restore_fields(name: str, saved: dict[str, Any]) -> None:
    """Restore Python-side fields if the SDK rewrote the state file without them."""
    if not saved:
        return
    from cua_sandbox import sandbox_state

    current = sandbox_state.load(name)
    if current is None:
        return
    missing: dict[str, Any] = {}
    if "ephemeral" in saved and current.get("ephemeral") is None:
        missing["ephemeral"] = saved["ephemeral"]
    if "env_token" in saved and not current.get("env_token"):
        missing["env_token"] = saved["env_token"]
    if _STEPS_PENDING in saved and current.get(_STEPS_PENDING) is None:
        missing[_STEPS_PENDING] = saved[_STEPS_PENDING]
    path = sandbox_state._state_path(name)
    if missing:
        _chmod_owner_only(path)
        sandbox_state.update(name, **missing)
    _chmod_owner_only(path)


def _remember(name: str, *, ephemeral: bool, token: Optional[str], steps_pending: bool) -> None:
    """Keep what the SDK does not record with the sandbox record (owner-only file).

    ``ephemeral`` tells a later runtime instance or process whether ``stop()``
    may delete the sandbox. The SDK holds spacesd tokens in memory only, so a
    later ``Sandbox.connect(name, local=True)`` reads the token from here.
    ``steps_pending`` tells a later create whether the image steps still have to run.
    """
    from cua_sandbox import sandbox_state

    if sandbox_state.load(name) is None:
        return
    fields: dict[str, Any] = {"ephemeral": ephemeral}
    if token:
        fields["env_token"] = token
    if steps_pending:
        fields[_STEPS_PENDING] = True
    path = sandbox_state._state_path(name)
    _chmod_owner_only(path)
    sandbox_state.update(name, **fields)
    _chmod_owner_only(path)

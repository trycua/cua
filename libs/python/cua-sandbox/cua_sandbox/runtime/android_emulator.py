"""Android Emulator runtime — uses the official Android SDK emulator.

Follows the docker-android pattern:
  1. Auto-installs Android command-line tools + SDK if needed
  2. Creates an AVD (Android Virtual Device)
  3. Launches the emulator with `-no-boot-anim -no-window -no-snapshot`
  4. Waits for `sys.boot_completed == 1` via ADB
  5. Supports APK installation via ADB

An AVD belongs to Cua only when its directory holds the ownership record that
:meth:`AndroidEmulatorRuntime.start` writes. No other AVD is ever wiped or
overwritten, nor is one that a saved or running sandbox still uses.

On Apple Silicon Macs, uses ARM64 system images with HVF acceleration.
On x86_64 hosts, uses x86_64 system images with KVM/HAXM.
"""

from __future__ import annotations

import asyncio
import hashlib
import json
import logging
import os
import platform as _plat
import re
import shutil
import socket
import stat
import subprocess
import tempfile
import time
import urllib.request
import zipfile
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import IO, Optional
from urllib.parse import urlsplit

from cua_sandbox import sandbox_state
from cua_sandbox._atomic import atomic_file, publish, publish_dir, staging_dir
from cua_sandbox._build_lock import try_lock
from cua_sandbox._download import STALL_TIMEOUT, loggable_url, save_response
from cua_sandbox._emulator_discovery import (
    EmulatorEndpoint,
    find_endpoint,
    running_avds,
)
from cua_sandbox._names import validate_sandbox_name
from cua_sandbox._paths import cua_home, guard_write, home_tag
from cua_sandbox.builder.windows_unattend import download_file
from cua_sandbox.image import Image
from cua_sandbox.runtime._twa_manifest import (
    BUBBLEWRAP_VERSION,
    validate_manifest_url,
    validate_package_id,
    validate_signing_key,
    validate_twa_manifest,
)
from cua_sandbox.runtime.base import Runtime, RuntimeInfo
from cua_sandbox.transport._adb import GUEST_ENV, with_image_env

logger = logging.getLogger(__name__)

#: Holds the keystore password for keytool's ``-storepass:env``.
_KEYSTORE_PASSWORD_ENV = "CUA_PWA_KEYSTORE_PASSWORD"

# ── SDK paths ────────────────────────────────────────────────────────────────

_SDK_ROOT = cua_home() / "android-sdk"
_AVD_HOME = cua_home() / "android-avd"

#: Android command-line tools 12.0, and the file name part and SHA-256 of
#: ``commandlinetools-<part>-<version>_latest.zip`` for each host system. The
#: digests are of the files whose SHA-1 and size Google lists in
#: https://dl.google.com/android/repository/repository2-3.xml. Update them with
#: the version.
_CMDLINE_TOOLS_VERSION = "11076708"
_CMDLINE_TOOLS = {
    "darwin": ("mac", "7bc5c72ba0275c80a8f19684fb92793b83a6b5c94d4d179fc5988930282d7e64"),
    "linux": ("linux", "2d2d50857e4eb553af5a6dc3ad507a17adf43d115264b1afc116f95c92e5e258"),
    "windows": ("win", "4d6931209eebb1bfb7c7e8b240a6a3cb3ab24479ea294f3539429574b1eec862"),
}

#: ``package.json`` and ``package-lock.json`` of the pinned Bubblewrap. The lock
#: has the SHA-512 of every package. Update it with ``BUBBLEWRAP_VERSION``.
_BUBBLEWRAP_LOCK_DIR = Path(__file__).parent / "bubblewrap"
#: Bubblewrap depends on releases of extract-zip and file-type with known
#: vulnerabilities, so ``package.json`` overrides them. Their fixed replacements
#: have another API; each (file, old code, new code) here moves a caller to it.
_BUBBLEWRAP_EDITS = (
    # extract-zip has no fixed release. Its replacement returns a promise and is
    # native code. Only Bubblewrap's own JDK and SDK installers unzip, and we
    # never run those, so load it on use.
    (
        "@bubblewrap/core/dist/lib/util.js",
        'const extractZip = require("extract-zip");\n',
        "",
    ),
    (
        "@bubblewrap/core/dist/lib/util.js",
        "const extractZipPromise = (0, util_1.promisify)(extractZip);",
        'const extractZipPromise = (...args) => require("extract-zip").extract(...args);',
    ),
    # Detects the format of every icon.
    (
        "@jimp/core/dist/utils/image-bitmap.js",
        "_fileType.default.fromBuffer(buffer)",
        "_fileType.default.fileTypeFromBuffer(buffer)",
    ),
)
#: The Gradle that Bubblewrap's project template downloads to build the APK, as published at
#: https://services.gradle.org/distributions/gradle-8.11.1-bin.zip.sha256
_BUBBLEWRAP_GRADLE = "gradle-8.11.1-bin.zip"
_BUBBLEWRAP_GRADLE_SHA256 = "f397b287023acdba1e9f6fc5ea72d22dd63669d59ed4a289a29b1a76eee151c6"

#: Seconds one adb command may take while the device boots.
_ADB_TIMEOUT = 10
#: Seconds starting the adb server may take.
_ADB_START_TIMEOUT = 30


def _java_env() -> dict:
    """Return env dict with JAVA_HOME set if needed."""
    env = os.environ.copy()
    if env.get("JAVA_HOME"):
        return env
    # Try Homebrew OpenJDK (macOS)
    brew_jdk = Path("/opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home")
    if not brew_jdk.exists():
        # Intel Mac
        brew_jdk = Path("/usr/local/opt/openjdk/libexec/openjdk.jdk/Contents/Home")
    if brew_jdk.exists():
        env["JAVA_HOME"] = str(brew_jdk)
        env["PATH"] = f"{brew_jdk / 'bin'}:{env.get('PATH', '')}"
        return env
    # Check if java works without JAVA_HOME
    try:
        result = subprocess.run(["java", "-version"], capture_output=True, timeout=5)
        if result.returncode == 0:
            return env
    except (subprocess.SubprocessError, FileNotFoundError):
        pass
    raise RuntimeError("Java not found. Install via: brew install openjdk")


def _sdk_path() -> Path:
    """Return the Android SDK root, preferring existing installations."""
    for env in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
        val = os.environ.get(env)
        if val and Path(val).exists():
            return Path(val)
    # Check common install locations
    common = [
        Path.home() / "Library" / "Android" / "sdk",  # Android Studio (macOS)
        Path("/opt/android"),  # docker-android
        Path.home() / "Android" / "Sdk",  # Linux
        Path(os.environ.get("LOCALAPPDATA", "")) / "Android" / "Sdk",  # Android Studio (Windows)
        Path.home() / "AppData" / "Local" / "Android" / "Sdk",  # Windows fallback
    ]
    for p in common:
        if (p / "emulator").exists():
            return p
    return _SDK_ROOT


def _extract_zip(archive: Path, dest: Path) -> None:
    """Unpack ``archive`` into ``dest``. Refuses the whole archive when one of
    its members is a link or could land outside ``dest``."""
    with zipfile.ZipFile(archive) as zf:
        for member in zf.infolist():
            # Checked as it is in the archive: zipfile cleans up `filename`.
            name = member.orig_filename
            windows = PureWindowsPath(name)
            if (
                not name
                or "\0" in name
                or "\\" in name
                or PurePosixPath(name).is_absolute()
                or windows.drive
                or ".." in windows.parts
                or stat.S_ISLNK(member.external_attr >> 16)
            ):
                raise RuntimeError(f"Refusing to unpack {archive.name}: unsafe member {name!r}")
        zf.extractall(dest)


def _install_cmdline_tools(sdk: Path, sdkmanager: str) -> None:
    """Install the pinned command-line tools as ``cmdline-tools/latest``.

    They run on this machine, so nothing is unpacked before its SHA-256 matched,
    and the final name only appears once everything is in place.
    """
    system = _plat.system().lower()
    if system not in _CMDLINE_TOOLS:
        raise RuntimeError(f"Android SDK auto-install not supported on {system}.")
    part, sha256 = _CMDLINE_TOOLS[system]
    name = f"commandlinetools-{part}-{_CMDLINE_TOOLS_VERSION}_latest.zip"
    marker = Path("bin") / sdkmanager
    with staging_dir(sdk, ".cmdline-tools-") as staging:
        archive = download_file(
            f"https://dl.google.com/android/repository/{name}",
            staging / name,
            "Android command-line tools",
            sha256=sha256,
        )
        _extract_zip(archive, staging / "unpacked")
        tools = staging / "unpacked" / "cmdline-tools"
        if not (tools / marker).is_file():
            raise RuntimeError(f"{sdkmanager} not found in {name}")
        for script in (tools / "bin").iterdir():  # zipfile drops the file modes
            script.chmod(0o755)
        publish_dir(tools, sdk / "cmdline-tools" / "latest", marker)


def _ensure_sdk() -> Path:
    """Ensure Android SDK command-line tools, emulator, and platform-tools are installed."""
    sdk = _sdk_path()

    _win = _plat.system().lower() == "windows"
    _ext = ".exe" if _win else ""
    _bat = ".bat" if _win else ""
    emulator_bin = sdk / "emulator" / f"emulator{_ext}"
    sdkmanager_bin = sdk / "cmdline-tools" / "latest" / "bin" / f"sdkmanager{_bat}"
    adb_bin = sdk / "platform-tools" / f"adb{_ext}"

    if emulator_bin.exists() and adb_bin.exists():
        return sdk

    logger.info(f"Android SDK not found. Installing to {sdk} ...")
    if not sdkmanager_bin.exists():
        _install_cmdline_tools(sdk, sdkmanager_bin.name)

    env = _java_env()

    # Accept licenses
    logger.info("Accepting Android SDK licenses ...")
    subprocess.run(
        [str(sdkmanager_bin), f"--sdk_root={sdk}", "--licenses"],
        input=b"y\ny\ny\ny\ny\ny\ny\ny\n",
        capture_output=True,
        timeout=120,
        env=env,
    )

    # Install emulator, platform-tools, and system image
    arch = "arm64-v8a" if _plat.machine() in ("arm64", "aarch64") else "x86_64"
    api_level = "34"
    img_type = "google_apis"
    package = f"system-images;android-{api_level};{img_type};{arch}"
    platform = f"platforms;android-{api_level}"

    logger.info(f"Installing Android SDK packages: {package} ...")
    result = subprocess.run(
        [
            str(sdkmanager_bin),
            f"--sdk_root={sdk}",
            "--install",
            package,
            platform,
            "platform-tools",
            "emulator",
        ],
        capture_output=True,
        text=True,
        timeout=600,
        env=env,
    )
    if result.returncode != 0:
        raise RuntimeError(f"sdkmanager install failed: {result.stderr}")

    logger.info("Android SDK installation complete.")
    return sdk


def _emulator_ports_free(console_port: int) -> bool:
    """Whether nothing uses ``console_port`` or the adb port after it (TCP bind check)."""
    for port in (console_port, console_port + 1):
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
                s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                s.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True


@contextmanager
def _reserved_emulator_port(adb_port: Optional[int]) -> Iterator[int]:
    """Hold an emulator's port pair for one start: ``adb_port``, or the first free
    one. Yields the (odd) adb port; the (even) console port is the one before it.

    The emulator listens only some time after its ports were chosen. Until then a
    lock, which other processes see too, keeps every other start off them: it
    would find the ports free, and then take this emulator for its own.
    """
    wanted = range(5554, 5684, 2) if adb_port is None else (adb_port - 1,)
    for console_port in wanted:
        path = cua_home() / "cua-sandbox" / "locks" / f"android-emulator-{console_port}.lock"
        guard_write(path)
        path.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
        try:
            if try_lock(fd) and (adb_port is not None or _emulator_ports_free(console_port)):
                yield console_port + 1
                return
        finally:
            os.close(fd)
    if adb_port is not None:
        raise RuntimeError(
            f"Another Android sandbox is starting on emulator-{adb_port - 1}; "
            "give each sandbox its own AndroidEmulatorRuntime, with another adb_port or none"
        )
    raise RuntimeError("No free Android emulator port pair found in range 5554–5682")


def _find_bin(sdk: Path, name: str) -> str:
    """Find a binary in the SDK, handling .exe/.bat on Windows."""
    exts = ["", ".exe", ".bat"] if _plat.system().lower() == "windows" else [""]
    dirs = [
        sdk / "emulator",
        sdk / "platform-tools",
        sdk / "cmdline-tools" / "latest" / "bin",
    ]
    for d in dirs:
        for ext in exts:
            c = d / f"{name}{ext}"
            if c.exists():
                return str(c)
    # Fall back to PATH
    found = shutil.which(name)
    if found:
        return found
    raise FileNotFoundError(f"{name} not found in SDK at {sdk}")


def _port_open(host: str, port: int) -> bool:
    try:
        with socket.create_connection((host, port), timeout=1):
            return True
    except OSError:
        return False


def _reachable_from_network(port: int) -> bool:
    """Whether ``port`` answers on an outward-facing IPv4 or IPv6 address."""
    for family, remote in (
        (socket.AF_INET, "192.0.2.1"),
        (socket.AF_INET6, "2001:db8::1"),
    ):
        try:
            with socket.socket(family, socket.SOCK_DGRAM) as s:
                s.connect((remote, 9))  # picks the route's address, sends nothing
                address = s.getsockname()[0]
        except OSError:
            continue  # no route for this address family
        if address != "::1" and not address.startswith("127.") and _port_open(address, port):
            return True
    return False


def _avd_on_console(adb: str, console_port: int) -> Optional[str]:
    """Name of the AVD running on ``console_port``, or None when nothing listens."""
    if not _port_open("127.0.0.1", console_port):
        return None
    serial = f"emulator-{console_port}"
    result = subprocess.run(
        [adb, "-s", serial, "emu", "avd", "name"], capture_output=True, text=True, timeout=10
    )
    lines = result.stdout.split()
    if result.returncode != 0 or not lines or lines[0].startswith("KO"):
        if not _port_open("127.0.0.1", console_port):
            return None  # it exited while we asked
        raise RuntimeError(
            f"Could not identify the emulator on {serial}: {result.stderr or result.stdout}"
        )
    return lines[0]


def _avd_path_on_console(adb: str, console_port: int) -> Optional[Path]:
    """Directory of the AVD running on ``console_port``, or None when unavailable."""
    serial = f"emulator-{console_port}"
    result = subprocess.run(
        [adb, "-s", serial, "emu", "avd", "path"], capture_output=True, text=True, timeout=10
    )
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    if (
        result.returncode != 0
        or not lines
        or lines[0].startswith("KO")
        or lines[0] == "OK"
        or lines[-1].startswith("KO")
    ):
        return None
    path = Path(lines[0])
    return path if path.is_absolute() else None


#: The ownership record in the directory of each AVD this runtime creates.
OWNER_FILE = ".cua-sandbox.json"


def _avd_dir(name: str) -> Path:
    return _AVD_HOME / f"{validate_sandbox_name(name)}.avd"


def _same_path(a: str | Path, b: str | Path) -> bool:
    return os.path.normcase(os.path.realpath(a)) == os.path.normcase(os.path.realpath(b))


def _owns_avd(name: str) -> bool:
    """Whether this cua home created the AVD ``name``.

    The emulator opens the directory that ``<name>.ini`` names, so that has to
    be the one with the record.
    """
    directory = _avd_dir(name)
    if directory.is_symlink():
        return False
    try:
        record = json.loads((directory / OWNER_FILE).read_text())
        ini = directory.with_suffix(".ini").read_text(encoding="utf-8")
    except (OSError, ValueError):
        return False
    paths = [line[5:].strip() for line in ini.splitlines() if line.startswith("path=")]
    return (
        isinstance(record, dict)
        and (record.get("name"), record.get("home")) == (name, home_tag())
        and len(paths) == 1
        and _same_path(paths[0], directory)
    )


def _claim_avd(name: str) -> None:
    """Record that this cua home has just created the AVD ``name``."""
    with atomic_file(_avd_dir(name) / OWNER_FILE) as record:
        record.write_text(json.dumps({"name": name, "home": home_tag()}))
    if not _owns_avd(name):
        raise RuntimeError(f"avdmanager did not create the AVD {name!r} in {_AVD_HOME}")


def _reusable_avd(name: str, env: dict) -> bool:
    """Whether there is an AVD ``name`` to wipe and use again; False when the
    name is free.

    Raises ``RuntimeError`` when the name is taken: by an AVD that cua did not
    create, or by a sandbox that still exists.
    """
    directory = _avd_dir(name)
    if sandbox_state._state_path(name).exists():
        raise sandbox_state.name_taken(name)
    if not any(os.path.lexists(p) for p in (directory, directory.with_suffix(".ini"))):
        return False
    if not _owns_avd(name):
        raise RuntimeError(
            f"An Android virtual device named {name!r} already exists in {_AVD_HOME} and has no "
            "record that cua created it (an older cua kept none), so it is not wiped; use another "
            "name, or delete it yourself if you do not need it"
        )
    for console_port, running in running_avds(env).items():
        if _same_path(running, directory) and _port_open("127.0.0.1", console_port):
            raise RuntimeError(
                f"The Android sandbox {name!r} is running (emulator-{console_port}); "
                "stop it first, or use another name"
            )
    return True


def _adapt_bubblewrap(modules: Path) -> None:
    """Make the packages in ``modules`` call the APIs of the versions the lock overrides."""
    for name, old, new in _BUBBLEWRAP_EDITS:
        path = modules / name
        text = path.read_text(encoding="utf-8")
        if text.count(old) != 1:
            raise RuntimeError(f"bubblewrap's {name} does not have the expected code: {old}")
        path.write_text(text.replace(old, new), encoding="utf-8")


def _pin_gradle(core: Path) -> None:
    """Make every project of the Bubblewrap at ``core`` check the Gradle it downloads."""
    properties = core / "template_project" / "gradle" / "wrapper" / "gradle-wrapper.properties"
    text = properties.read_text(encoding="utf-8")
    url = f"distributionUrl=https\\://services.gradle.org/distributions/{_BUBBLEWRAP_GRADLE}"
    if url not in text.splitlines() or "distributionSha256Sum" in text:
        raise RuntimeError(f"bubblewrap does not use the pinned {_BUBBLEWRAP_GRADLE}")
    properties.write_text(
        f"{text.rstrip()}\ndistributionSha256Sum={_BUBBLEWRAP_GRADLE_SHA256}\n", encoding="utf-8"
    )


def _bubblewrap_bin(npm: str, env: dict) -> Path:
    """The pinned Bubblewrap CLI, installed under the cua home on first use.

    A ``bubblewrap`` found on PATH is not used: the manifest checks are written
    for the templates of one exact release. ``npm ci`` installs exactly the
    packages of the lockfile next to this module and checks each one against its
    digest there. The directory is named after those pins and gets that name only once
    complete, so an install made from other pins is never used.
    """
    lock = [(_BUBBLEWRAP_LOCK_DIR / n).read_bytes() for n in ("package.json", "package-lock.json")]
    edits = json.dumps(_BUBBLEWRAP_EDITS).encode()
    pins = hashlib.sha256(
        b"\0".join([*lock, _BUBBLEWRAP_GRADLE_SHA256.encode(), edits])
    ).hexdigest()
    root = cua_home() / "bubblewrap" / f"{BUBBLEWRAP_VERSION}-{pins[:16]}"
    ext = ".cmd" if _plat.system().lower() == "windows" else ""
    binary = Path("node_modules") / ".bin" / f"bubblewrap{ext}"
    if (root / binary).exists():
        return root / binary

    logger.info(f"Installing @bubblewrap/cli@{BUBBLEWRAP_VERSION} ...")
    with staging_dir(root.parent, "install-") as staging:
        install = staging / "bubblewrap"
        install.mkdir()
        (install / "package.json").write_bytes(lock[0])
        (install / "package-lock.json").write_bytes(lock[1])
        _run_step(
            "Installing bubblewrap (npm ci)",
            [
                npm,
                "ci",
                "--prefix",
                str(install),
                "--ignore-scripts",
                # Refuse a Node.js the packages do not run on, instead of warning.
                "--engine-strict",
                "--no-audit",
                "--no-fund",
            ],
            env=env,
            timeout=300,
        )
        packages = install / "node_modules" / "@bubblewrap"
        for package in ("cli", "core"):
            meta = json.loads((packages / package / "package.json").read_text(encoding="utf-8"))
            if meta.get("version") != BUBBLEWRAP_VERSION:
                raise RuntimeError(
                    f"npm installed @bubblewrap/{package} {meta.get('version')}, "
                    f"expected {BUBBLEWRAP_VERSION}"
                )
        if not (install / binary).exists():
            raise RuntimeError(f"bubblewrap {BUBBLEWRAP_VERSION} has no {binary}")
        _adapt_bubblewrap(install / "node_modules")
        _pin_gradle(packages / "core")
        publish_dir(install, root, binary)
    return root / binary


def _run_step(what: str, cmd: list[str], *, env: dict, timeout: float) -> str:
    """Run a build step and return its stdout. Raises ``RuntimeError`` when it
    fails or does not finish."""
    try:
        result = subprocess.run(
            cmd, capture_output=True, text=True, errors="replace", env=env, timeout=timeout
        )
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"{what} did not finish within {timeout:.0f}s") from error
    if result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip() or "no output"
        raise RuntimeError(f"{what} failed with exit code {result.returncode}: {detail}")
    return result.stdout or ""


def _check_apk_url(url: str) -> None:
    """Require https. http is for a loopback server, and only when opted in."""
    parts = urlsplit(url)
    if parts.scheme.lower() == "https":
        return
    if (
        parts.scheme.lower() == "http"
        and parts.hostname in ("localhost", "127.0.0.1", "::1")
        and os.environ.get("CUA_ALLOW_LOCALHOST_HTTP_APK") == "1"
    ):
        return
    raise ValueError(
        f"Refusing to download an APK over an insecure connection: {loggable_url(url)}. "
        "Use https:// (for a server on this machine, set CUA_ALLOW_LOCALHOST_HTTP_APK=1)."
    )


class _SecureRedirects(urllib.request.HTTPRedirectHandler):
    """Checks every redirect target, and never leaves https once on it."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        _check_apk_url(newurl)
        # The localhost opt-in is for URLs the caller chose, not for a remote server.
        if req.type == "https" and urlsplit(newurl).scheme.lower() != "https":
            raise ValueError(
                f"Refusing an insecure redirect from {loggable_url(req.full_url)} "
                f"to {loggable_url(newurl)}"
            )
        return super().redirect_request(req, fp, code, msg, headers, newurl)


class AndroidEmulatorRuntime(Runtime):
    """Android emulator runtime using the official Android SDK.

    Creates an AVD and launches the Android emulator, following the
    docker-android pattern. Uses ADB for boot detection, APK install,
    and shell commands.

    ``start()`` gives every sandbox an empty device. It wipes and reuses an AVD
    that an earlier, deleted or ephemeral sandbox of the same name left behind,
    and raises ``RuntimeError`` when the name is taken by anything else.

    The emulator's gRPC service listens on loopback only and requires the token
    it generates at launch. ``grpc_port`` asks for a fixed port; by default the
    emulator picks a free one from console port + 3000 up.
    """

    def __init__(
        self,
        *,
        api_level: int = 34,
        img_type: str = "google_apis",
        device_id: str = "pixel",
        memory_mb: int = 4096,
        cpu_count: int = 4,
        adb_port: Optional[int] = None,
        no_boot_anim: bool = True,
        gpu_mode: str = "swiftshader_indirect",
        headless: bool = True,
        grpc_port: Optional[int] = None,
    ):
        self.api_level = api_level
        self.img_type = img_type
        self.device_id = device_id
        self.memory_mb = memory_mb
        self.cpu_count = cpu_count
        self.adb_port = adb_port
        self.no_boot_anim = no_boot_anim
        self.gpu_mode = gpu_mode
        self.headless = headless
        self.grpc_port = grpc_port
        self._proc: Optional[subprocess.Popen] = None
        self._errors: Optional[IO[bytes]] = None
        self._avd_name: Optional[str] = None
        self._sdk: Optional[Path] = None

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        validate_sandbox_name(name)
        self._sdk = _ensure_sdk()
        with _reserved_emulator_port(self.adb_port) as adb_port:
            self.adb_port = adb_port
            logger.info(f"Emulator ports: console={adb_port - 1}, adb={adb_port}")
            return await self._launch(image, name, **opts)

    async def _launch(self, image: Image, name: str, **opts) -> RuntimeInfo:
        """Start the emulator on the reserved ports, and boot and set up the device."""
        arch = "arm64-v8a" if _plat.machine() in ("arm64", "aarch64") else "x86_64"
        package = f"system-images;android-{self.api_level};{self.img_type};{arch}"
        abi = f"{self.img_type}/{arch}"

        avdmanager = _find_bin(self._sdk, "avdmanager")
        emulator = _find_bin(self._sdk, "emulator")
        adb = _find_bin(self._sdk, "adb")

        # Set AVD home
        _AVD_HOME.mkdir(parents=True, exist_ok=True)
        env = _java_env()
        env["ANDROID_SDK_ROOT"] = str(self._sdk)
        env["ANDROID_AVD_HOME"] = str(_AVD_HOME)
        env["ANDROID_EMULATOR_WAIT_TIME_BEFORE_KILL"] = "10"

        # Create AVD if it doesn't exist
        reused_avd = _reusable_avd(name, env)
        self._avd_name = name
        if not reused_avd:
            logger.info(f"Creating AVD '{name}' with {package} ...")
            result = subprocess.run(
                [
                    avdmanager,
                    "create",
                    "avd",
                    # No --force: that would overwrite an AVD created meanwhile.
                    "--name",
                    name,
                    "--abi",
                    abi,
                    "--package",
                    package,
                    "--device",
                    self.device_id,
                ],
                input="no\n",
                capture_output=True,
                text=True,
                env=env,
                timeout=60,
            )
            if result.returncode != 0:
                raise RuntimeError(f"AVD creation failed: {result.stderr}\n{result.stdout}")
            _claim_avd(name)
            logger.info(f"AVD '{name}' created.")

        # Start ADB server
        await asyncio.to_thread(
            subprocess.run,
            [adb, "start-server"],
            capture_output=True,
            env=env,
            timeout=_ADB_START_TIMEOUT,
        )

        # Launch emulator
        cmd = [
            emulator,
            "-avd",
            name,
            "-gpu",
            self.gpu_mode,
            "-memory",
            str(opts.get("memory_mb") or self.memory_mb),
            "-cores",
            str(opts.get("cpu_count") or self.cpu_count),
            *(["-no-window"] if self.headless else []),
            "-no-snapshot",
            "-skip-adb-auth",
            "-port",
            str(self.adb_port - 1),  # console port = adb_port - 1
        ]
        if self.no_boot_anim:
            cmd.append("-no-boot-anim")

        if reused_avd:
            # A new sandbox must not see the apps and data of an earlier one
            # that had the same name.
            cmd.append("-wipe-data")

        # -grpc <port> on its own listens on every interface without
        # authentication. With a token the emulator stays on loopback.
        cmd.append("-grpc-use-token")
        if self.grpc_port is not None:
            cmd += ["-grpc", str(self.grpc_port)]

        launched_at = time.time() - 2  # tolerate coarse file timestamps
        logger.info(f"Starting Android emulator: {' '.join(cmd)}")
        # A file: the emulator would block on a full pipe that nobody reads.
        self._errors = tempfile.TemporaryFile()
        try:
            self._proc = subprocess.Popen(
                cmd,
                stdout=subprocess.DEVNULL,
                stderr=self._errors,
                env=env,
            )
        except BaseException:
            self._close_errors()
            raise

        try:
            endpoint = await self._wait_for_endpoint(env, launched_at)
            info = RuntimeInfo(
                host="localhost",
                api_port=self.adb_port,
                name=name,
                environment="android",
                grpc_port=endpoint.grpc_port,
            )

            # Install APKs from image layers
            await self.is_ready(info)
            await self._apply_layers(image, adb, env)
        except BaseException:
            try:
                self._stop(name)
            except Exception:
                logger.exception(f"Failed to stop Android emulator '{name}' after a failed start")
            raise
        return info

    def _read_errors(self) -> str:
        """What the emulator wrote to stderr."""
        if self._errors is None:
            return ""
        self._errors.seek(0)
        return self._errors.read().decode(errors="replace")

    def _close_errors(self) -> None:
        errors, self._errors = self._errors, None
        if errors is not None:
            errors.close()

    async def _wait_for_endpoint(
        self, env: dict, launched_at: float, timeout: float = 120
    ) -> EmulatorEndpoint:
        """Wait until the emulator advertises its token-protected gRPC service."""
        console_port = self.adb_port - 1
        deadline = time.monotonic() + timeout
        while True:
            if self._proc.poll() is not None:
                raise RuntimeError(f"Emulator crashed on launch: {self._read_errors()}")
            endpoint = find_endpoint(console_port, env=env, not_before=launched_at)
            if endpoint:
                break
            if time.monotonic() >= deadline:
                raise RuntimeError(
                    f"emulator-{console_port} did not advertise a gRPC access token within "
                    f"{timeout:.0f}s; refusing to use it unauthenticated. Update the Android "
                    "emulator with: sdkmanager emulator"
                )
            await asyncio.sleep(0.5)

        if self.grpc_port is not None and endpoint.grpc_port != self.grpc_port:
            raise RuntimeError(
                f"Emulator serves gRPC on port {endpoint.grpc_port}, not {self.grpc_port}"
            )
        if await asyncio.to_thread(_reachable_from_network, endpoint.grpc_port):
            raise RuntimeError(
                f"Emulator gRPC port {endpoint.grpc_port} is reachable from the network; "
                "it must listen on loopback only"
            )
        logger.info(
            f"Android emulator pid={endpoint.pid} serial=emulator-{console_port} "
            f"grpc_port={endpoint.grpc_port}"
        )
        return endpoint

    async def _apply_layers(self, image: Image, adb: str, env: dict) -> None:
        """Apply the env, files and layers of ``image`` after boot. Raises on the
        first step that fails, so that :meth:`start` never returns a device that
        is missing one."""
        serial = f"emulator-{self.adb_port - 1}"

        def run_adb(what: str, *args: str, timeout: float) -> str:
            return _run_step(what, [adb, "-s", serial, *args], env=env, timeout=timeout)

        # Write image env vars to a persistent file so every subsequent
        # adb shell command (including those from the transport) can source it.
        if image._env:
            import shlex

            lines = []
            for k, v in image._env:
                if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", k):
                    raise ValueError(f"Invalid environment variable name: {k!r}")
                lines.append(f"export {k}={shlex.quote(v)}")
            with tempfile.TemporaryDirectory() as tmp:
                exports = Path(tmp) / "cua_env"
                exports.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
                run_adb(
                    "Setting the environment variables",
                    "push",
                    str(exports),
                    GUEST_ENV,
                    timeout=10,
                )

        for src, dst in image._files:
            run_adb(f"Copying {src} to {dst}", "push", src, dst, timeout=120)

        for layer in image._layers:
            lt = layer["type"]
            if lt == "apk_install":
                for apk in layer["packages"]:
                    # Download URL-based APKs
                    local_apk = await self._resolve_apk(apk)
                    self._install_apk(run_adb, local_apk)
            elif lt == "pwa_install":
                manifest_url = layer["manifest_url"]
                pkg = layer.get("package_name")
                ks = Path(layer["keystore"]) if layer.get("keystore") else None
                ks_alias = layer.get("keystore_alias", "android")
                ks_pass = layer.get("keystore_password", "android")
                builder = layer.get("builder", "pwa2apk")

                if builder == "pwa2apk":
                    from cua_sandbox.builder.pwa2apk import build_pwa2apk

                    apk_path, fingerprint = await build_pwa2apk(
                        manifest_url, pkg, ks, ks_alias, ks_pass
                    )
                else:
                    apk_path, fingerprint = await self._build_pwa_apk(
                        manifest_url, pkg, ks, ks_alias, ks_pass
                    )

                logger.info(
                    f"PWA APK built ({builder}): {apk_path}\n  SHA-256 fingerprint: {fingerprint}"
                )
                self._install_apk(run_adb, apk_path)

                # For bubblewrap TWA, set Chrome flags.  pwa2apk doesn't need this.
                if builder == "bubblewrap":
                    from urllib.parse import urlparse

                    origin = f"{urlparse(manifest_url).scheme}://{urlparse(manifest_url).netloc}"
                    for cmd in [
                        "am set-debug-app --persistent com.android.chrome",
                        "mkdir -p /data/local/tmp && "
                        "echo 'chrome --no-first-run --disable-fre "
                        "--no-default-browser-check "
                        f'--disable-digital-asset-link-verification-for-url="{origin}"\' '
                        "> /data/local/tmp/chrome-command-line",
                    ]:
                        run_adb("Setting the Chrome flags of the PWA", "shell", cmd, timeout=10)
            elif lt == "run":
                cmd = layer["command"]
                logger.info(f"Running: {cmd}")
                # With the image's env, as later commands of the sandbox have it.
                run_adb(f"The run step {cmd!r}", "shell", with_image_env(cmd), timeout=60)
            else:
                raise ValueError(f"{lt} is not supported on the Android emulator")

    @staticmethod
    def _install_apk(run_adb: Callable[..., str], apk: Path) -> None:
        logger.info(f"Installing APK: {apk}")
        what = f"Installing {Path(apk).name}"
        output = run_adb(what, "install", "-r", str(apk), timeout=120)
        # Some adb versions report a refused install on stdout and still exit with 0.
        if "Failure [" in output:
            raise RuntimeError(f"{what} failed: {output.strip()}")

    @staticmethod
    async def _build_pwa_apk(
        manifest_url: str,
        package_name: Optional[str] = None,
        keystore_path: Optional[Path] = None,
        keystore_alias: str = "android",
        keystore_password: str = "android",
    ) -> tuple[Path, str]:
        """Build a signed APK from a PWA manifest URL using Bubblewrap.

        Installs a pinned bubblewrap on first use and auto-configures
        ``~/.bubblewrap/config.json`` from the already-known JDK and SDK paths,
        so no manual interactive setup is required.

        Returns ``(apk_path, sha256_fingerprint)`` where ``sha256_fingerprint``
        is the colon-separated hex digest of the signing certificate — ready to
        embed in the server's ``/.well-known/assetlinks.json``.
        """
        import json as _json
        from urllib.parse import urlparse

        validate_manifest_url(manifest_url)
        if package_name:
            validate_package_id(package_name)

        env = _java_env()
        java_home = env.get("JAVA_HOME", "")
        # Prefer Java 21 for Gradle compatibility (bubblewrap uses Gradle 8.x)
        for _j21 in (
            Path("/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home"),
            Path("/usr/local/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home"),
        ):
            if _j21.exists():
                java_home = str(_j21)
                env["JAVA_HOME"] = java_home
                env["PATH"] = f"{_j21 / 'bin'}:{env.get('PATH', '')}"
                break
        jdk_bin = Path(java_home) / "bin" if java_home else Path(".")
        keytool = str(jdk_bin / "keytool") if (jdk_bin / "keytool").exists() else "keytool"

        # -- 1. Ensure the pinned bubblewrap CLI is installed
        # Augment PATH with common Homebrew node locations so shutil.which finds them
        # even when the process was launched without a login shell.
        extra_node_paths = ["/opt/homebrew/bin", "/usr/local/bin"]
        augmented_path = os.pathsep.join(extra_node_paths) + os.pathsep + env.get("PATH", "")
        env["PATH"] = augmented_path

        node = shutil.which("node", path=augmented_path)
        npm = shutil.which("npm", path=augmented_path)
        if not node or not npm:
            raise RuntimeError(
                "node/npm not found on PATH; required for pwa_install.\n"
                "Install Node.js 22.12 or newer: https://nodejs.org/"
            )
        bw = _bubblewrap_bin(npm, env)

        # ── 2. Auto-configure ~/.bubblewrap/config.json ──────────────────────
        # bubblewrap expects jdkPath to be the .jdk bundle root on macOS
        # (it appends Contents/Home internally).  Gradle also requires Java ≤ 21.
        def _bubblewrap_jdk_path() -> str:
            """Return the .jdk bundle path suitable for bubblewrap's jdkPath.

            Prefers openjdk@21 (Gradle-compatible) over newer versions.
            On macOS returns the .jdk bundle root; elsewhere the JDK home.
            """
            candidates = [
                # Prefer Java 21 — Gradle 8.x supports up to Java 21
                Path("/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk"),
                Path("/usr/local/opt/openjdk@21/libexec/openjdk.jdk"),
                Path("/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk"),
                # Fall back to whatever _java_env() found
                Path(java_home).parent.parent if java_home.endswith("Contents/Home") else None,
                Path(java_home) if java_home else None,
            ]
            for c in candidates:
                if c and c.exists():
                    return str(c)
            return java_home  # last resort

        bw_config = Path.home() / ".bubblewrap" / "config.json"
        bw_config.parent.mkdir(parents=True, exist_ok=True)
        if not bw_config.exists() or not _json.loads(bw_config.read_text()).get("jdkPath"):
            sdk = _sdk_path()
            cfg = {
                "jdkPath": _bubblewrap_jdk_path(),
                "androidSdkPath": str(sdk),
            }
            bw_config.write_text(_json.dumps(cfg, indent=2))
            logger.info(f"Wrote ~/.bubblewrap/config.json: jdkPath={cfg['jdkPath']}")
        else:
            cfg = _json.loads(bw_config.read_text())
            # Patch androidSdkPath if it no longer exists
            if not Path(cfg.get("androidSdkPath", "")).exists():
                cfg["androidSdkPath"] = str(_sdk_path())
                bw_config.write_text(_json.dumps(cfg, indent=2))

        # ── 2b. Ensure build-tools + tools stub (both required by bubblewrap) ─
        sdk = Path(cfg["androidSdkPath"])
        sdkmanager = sdk / "cmdline-tools" / "latest" / "bin" / "sdkmanager"
        if sdkmanager.exists() and not any(
            (sdk / "build-tools").iterdir() if (sdk / "build-tools").exists() else []
        ):
            logger.info("Installing Android build-tools (required by bubblewrap) …")
            subprocess.run(
                [str(sdkmanager), f"--sdk_root={sdk}", "build-tools;34.0.0"],
                input=b"y\n",
                capture_output=True,
                timeout=300,
                env=env,
            )
        # bubblewrap validates SDK by checking for tools/ or bin/ at sdk root
        (sdk / "tools").mkdir(exist_ok=True)

        # ── 3. Determine package ID and cache directory ──────────────────────
        if not package_name:

            host = urlparse(manifest_url).hostname or ""
            parts = [p for p in reversed(host.split(".")) if p]
            # Sanitize each part: replace non-alphanumeric/underscore chars with _,
            # prefix with p if it does not start with a letter (Android requires one).
            sanitized = []
            for part in parts:
                part = re.sub(r"[^a-zA-Z0-9_]", "_", part)
                if not part[0].isalpha():
                    part = "p" + part
                sanitized.append(part)
            if len(sanitized) < 2:
                sanitized = ["com", "cua", *(sanitized or ["pwa"])]
            package_name = ".".join(sanitized)
            validate_package_id(package_name)

        pwa_cache = cua_home() / "cua-sandbox" / "pwa-cache"
        app_key = hashlib.sha256(f"{manifest_url}|{package_name}".encode()).hexdigest()[:12]

        # ── 4. Resolve keystore ──────────────────────────────────────────────
        if keystore_path:
            keystore = Path(keystore_path)
            if not keystore.exists():
                raise RuntimeError(f"Keystore not found: {keystore}")
        else:
            # One per app, kept apart from the builds so that updates install.
            keystore = pwa_cache / app_key / "android.keystore"
        # Bubblewrap hands both to a shell. Forward slashes also work on Windows.
        validate_signing_key({"path": keystore.as_posix(), "alias": keystore_alias})
        # Any local user can read a command line, so keytool gets the password
        # from its environment.
        keytool_env = {**env, _KEYSTORE_PASSWORD_ENV: keystore_password}
        if not keystore_path and not keystore.exists():
            logger.info("Generating signing keystore ...")
            with staging_dir(keystore.parent, "keystore-") as staging:
                partial = staging / keystore.name
                result = subprocess.run(
                    [
                        keytool,
                        "-genkeypair",
                        "-v",
                        "-keystore",
                        str(partial),
                        "-alias",
                        keystore_alias,
                        "-keyalg",
                        "RSA",
                        "-keysize",
                        "2048",
                        "-validity",
                        "10000",
                        "-storepass:env",
                        _KEYSTORE_PASSWORD_ENV,
                        "-keypass:env",
                        _KEYSTORE_PASSWORD_ENV,
                        "-dname",
                        "CN=CUA PWA, OU=Dev, O=CUA, L=SF, S=CA, C=US",
                    ],
                    capture_output=True,
                    text=True,
                    env=keytool_env,
                    timeout=30,
                )
                if result.returncode != 0:
                    raise RuntimeError(f"keytool failed: {result.stdout}{result.stderr}")
                publish(partial, keystore)

        # ── 5. Extract SHA-256 fingerprint from the keystore ─────────────────
        fp_result = subprocess.run(
            [
                keytool,
                "-list",
                "-v",
                "-keystore",
                str(keystore),
                "-alias",
                keystore_alias,
                "-storepass:env",
                _KEYSTORE_PASSWORD_ENV,
            ],
            capture_output=True,
            text=True,
            env=keytool_env,
            timeout=15,
        )
        fingerprint = ""
        for line in fp_result.stdout.splitlines():
            if "SHA256:" in line:
                fingerprint = line.split("SHA256:", 1)[1].strip()
                break
        if fp_result.returncode != 0 or not fingerprint:
            raise RuntimeError(
                "Could not extract SHA-256 fingerprint from keystore.\n"
                f"keytool output:\n{fp_result.stdout}{fp_result.stderr}"
            )
        logger.info(f"Keystore SHA-256 fingerprint: {fingerprint}")

        # The signing key is part of the build: an APK that another key signed
        # is never a cache hit.
        cache_key = hashlib.sha256(
            f"{manifest_url}|{package_name}|{fingerprint}".encode()
        ).hexdigest()[:12]
        cache_dir = pwa_cache / cache_key
        signed_apk = cache_dir / "app-release-signed.apk"
        if signed_apk.exists():
            logger.info(f"Using cached PWA APK: {signed_apk}  fingerprint: {fingerprint}")
            return signed_apk, fingerprint
        cache_dir.mkdir(parents=True, exist_ok=True)

        # ── 6. Generate twa-manifest.json via _bw_init.js ────────────────────
        bw_init_js = Path(__file__).parent / "_bw_init.js"
        twa_manifest = cache_dir / "twa-manifest.json"
        twa_manifest.unlink(missing_ok=True)

        logger.info(f"Generating twa-manifest.json for {loggable_url(manifest_url)} …")
        init_result = subprocess.run(
            [
                node,
                str(bw_init_js),
                manifest_url,
                str(cache_dir),
                package_name,
                keystore.as_posix(),
                keystore_alias,
            ],
            capture_output=True,
            text=True,
            env={**env, "BUBBLEWRAP_NODE_MODULES": str(bw.parent.parent)},
            timeout=60,
        )
        if init_result.returncode != 0:
            raise RuntimeError(
                f"_bw_init.js failed for {loggable_url(manifest_url)}:\n{init_result.stderr}"
            )
        # The website controls these values and Gradle runs what they render to.
        # Check them again here, on the file bubblewrap is about to read.
        fetch_url = manifest_url.replace("10.0.2.2", "127.0.0.1").replace("10.0.3.2", "127.0.0.1")
        validate_twa_manifest(
            _json.loads(twa_manifest.read_text(encoding="utf-8")), [manifest_url, fetch_url]
        )

        # ── 7. bubblewrap update → Android project ───────────────────────────
        logger.info("Running bubblewrap update (generates Android project) …")
        update_result = subprocess.run(
            [str(bw), "update", "--skipPwaValidation"],
            capture_output=True,
            text=True,
            cwd=str(cache_dir),
            env=env,
            timeout=300,
        )
        if update_result.returncode != 0:
            raise RuntimeError(f"bubblewrap update failed:\n{update_result.stderr}")

        # ── 8. bubblewrap build → signed APK ─────────────────────────────────
        # JAVA_HOME for gradle must point to Contents/Home, not the .jdk bundle.
        jdk_bundle = Path(cfg.get("jdkPath", java_home))
        contents_home = jdk_bundle / "Contents" / "Home"
        gradle_java_home = str(contents_home) if contents_home.exists() else str(jdk_bundle)
        bw_env = {
            **env,
            "JAVA_HOME": gradle_java_home,
            "BUBBLEWRAP_KEYSTORE_PASSWORD": keystore_password,
            "BUBBLEWRAP_KEY_PASSWORD": keystore_password,
        }
        logger.info("Running bubblewrap build …")
        build_result = subprocess.run(
            [str(bw), "build"],
            capture_output=True,
            text=True,
            cwd=str(cache_dir),
            env=bw_env,
            timeout=600,
        )
        if build_result.returncode != 0:
            raise RuntimeError(f"bubblewrap build failed:\n{build_result.stderr}")

        # The project also holds unsigned and unaligned APKs, which do not install.
        if not signed_apk.is_file():
            raise RuntimeError(
                f"bubblewrap build succeeded but left no signed APK at {signed_apk}\n"
                f"stdout: {build_result.stdout}"
            )
        logger.info(f"PWA APK built: {signed_apk}")
        return signed_apk, fingerprint

    @staticmethod
    async def _resolve_apk(apk_path: str) -> Path:
        """If apk_path is a URL, download it over https. Otherwise return as-is."""
        if not apk_path.lower().startswith(("http://", "https://")):
            return Path(apk_path)

        _check_apk_url(apk_path)

        cache = cua_home() / "cua-sandbox" / "apk-cache"
        cache.mkdir(parents=True, exist_ok=True)
        # Of the path only: the query can hold slashes, and credentials that the
        # name would show in logs and errors.
        filename = urlsplit(apk_path).path.rsplit("/", 1)[-1]
        filename = re.sub(r"[^A-Za-z0-9._-]", "_", filename)[-100:]
        if not filename.lower().endswith((".apk", ".apex")):
            filename = f"{filename or 'download'}.apk"  # adb installs no other name
        url_hash = hashlib.sha256(apk_path.encode()).hexdigest()[:8]
        local = cache / f"{url_hash}_{filename}"
        if not local.exists():
            logger.info(f"Downloading APK: {loggable_url(apk_path)}")
            opener = urllib.request.build_opener(_SecureRedirects)
            with tempfile.TemporaryDirectory(dir=cache) as tmp:
                partial = Path(tmp) / "download"
                with opener.open(apk_path, timeout=STALL_TIMEOUT) as response:
                    save_response(response, partial)
                partial.replace(local)
        return local

    async def is_ready(self, info: RuntimeInfo, timeout: float = 300) -> bool:
        """Wait for `sys.boot_completed == 1` via ADB, like docker-android."""
        sdk = self._sdk or _sdk_path()
        adb = _find_bin(sdk, "adb")
        serial = f"emulator-{self.adb_port - 1}"
        env = os.environ.copy()
        env["ANDROID_SDK_ROOT"] = str(sdk)

        async def _adb_shell(command: str) -> Optional[str]:
            """The output of ``command``, or None when the device does not answer
            yet: adb hangs on a device that is only half booted."""
            try:
                result = await asyncio.to_thread(
                    subprocess.run,
                    [adb, "-s", serial, "shell", command],
                    capture_output=True,
                    text=True,
                    env=env,
                    timeout=_ADB_TIMEOUT,
                )
            except subprocess.TimeoutExpired:
                return None
            return result.stdout.strip()

        logger.info(f"Waiting for Android boot (timeout={timeout}s) ...")

        # First wait for ADB device
        deadline = asyncio.get_event_loop().time() + timeout
        while asyncio.get_event_loop().time() < deadline:
            if await _adb_shell("getprop sys.boot_completed") == "1":
                logger.info(f"Android emulator {info.name} boot completed.")

                # Disable animations for faster interaction (docker-android pattern)
                for prop in [
                    "settings put global window_animation_scale 0.0",
                    "settings put global transition_animation_scale 0.0",
                    "settings put global animator_duration_scale 0.0",
                ]:
                    await _adb_shell(prop)

                return True
            await asyncio.sleep(5)

        raise TimeoutError(f"Android emulator {info.name} did not boot within {timeout}s")

    async def list(self) -> list[dict]:
        """List known Android emulator sandboxes from state files, checking if alive."""
        import subprocess

        states = [s for s in sandbox_state.list_all() if s.get("runtime_type") == "androidemulator"]
        result = []
        for s in states:
            name = s["name"]
            status = s.get("status", "unknown")
            if status == "running":
                try:
                    alive = (
                        subprocess.run(
                            # The whole name: "box" is not running because "box-2" is.
                            ["pgrep", "-f", f"qemu.*-avd {re.escape(name)}( |$)"],
                            capture_output=True,
                        ).returncode
                        == 0
                    )
                    if not alive:
                        status = sandbox_state.mark_stopped(s)
                        if status is None:
                            continue  # deleted meanwhile
                except FileNotFoundError:
                    pass
            result.append(
                {
                    "name": name,
                    "status": status,
                    "runtime_type": "androidemulator",
                    "host": s.get("host"),
                    "api_port": s.get("api_port"),
                    "os_type": s.get("os_type"),
                }
            )
        return result

    async def stop(self, name: str) -> None:
        """Stop the emulator of sandbox ``name``; raise if it keeps running."""
        await asyncio.to_thread(self._stop, name)

    def _stop(self, name: str) -> None:
        validate_sandbox_name(name)
        sdk = self._sdk
        if self._avd_name == name and self.adb_port is not None:
            console_port = self.adb_port - 1
        else:
            # Started by another runtime object or process.
            state = sandbox_state.load(name) or {}
            serial = state.get("adb_serial") or ""
            if serial.startswith("emulator-"):
                console_port = int(serial.removeprefix("emulator-"))
            elif state.get("api_port"):
                console_port = int(state["api_port"]) - 1
            else:
                raise RuntimeError(f"No record of which Android emulator runs sandbox '{name}'")
            if state.get("sdk_root"):
                sdk = Path(state["sdk_root"])

        if self._avd_name == name and self._proc is not None:
            if self._proc.poll() is None:
                self._proc.terminate()
                try:
                    self._proc.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    self._proc.kill()
                    self._proc.wait(timeout=15)
            self._proc = None
            self._close_errors()

        if not _port_open("127.0.0.1", console_port):
            return

        # Still listening: another process started it, or the launcher left the
        # emulator behind. The port may also belong to a different emulator by
        # now, so ask for its AVD before stopping it.
        serial = f"emulator-{console_port}"
        adb = _find_bin(sdk or _sdk_path(), "adb")
        running = _avd_on_console(adb, console_port)
        if running is None:
            return
        if running != name:
            logger.info(f"{serial} now runs AVD '{running}'; '{name}' has already stopped")
            return
        expected_dir = _avd_dir(name)
        directory = running_avds().get(console_port)
        if directory is None:
            directory = _avd_path_on_console(adb, console_port)
        if directory is None:
            if not _port_open("127.0.0.1", console_port):
                return
            raise RuntimeError(
                f"Refusing to stop {serial}: could not verify the AVD directory of '{name}'"
            )
        if not _same_path(directory, expected_dir):
            logger.info(f"{serial} runs {directory}, not the AVD of sandbox '{name}'")
            return
        if not _owns_avd(name):
            raise RuntimeError(
                f"Refusing to stop {serial}: AVD '{name}' in {_AVD_HOME} has no record "
                "that cua created it"
            )
        result = subprocess.run(
            [adb, "-s", serial, "emu", "kill"], capture_output=True, text=True, timeout=10
        )
        deadline = time.monotonic() + 30
        while _port_open("127.0.0.1", console_port):
            if time.monotonic() >= deadline:
                raise RuntimeError(
                    f"Android emulator '{name}' ({serial}) did not stop: "
                    f"{(result.stderr or result.stdout).strip() or 'still running after 30s'}"
                )
            time.sleep(0.5)

    async def take_screenshot(self) -> bytes:
        """Take a screenshot via ADB screencap."""
        sdk = self._sdk or _sdk_path()
        adb = _find_bin(sdk, "adb")
        serial = f"emulator-{self.adb_port - 1}"

        # screencap to file, then pull
        subprocess.run(
            [adb, "-s", serial, "shell", "screencap", "-p", "/sdcard/screenshot.png"],
            capture_output=True,
            timeout=15,
        )
        result = subprocess.run(
            [adb, "-s", serial, "exec-out", "cat", "/sdcard/screenshot.png"],
            capture_output=True,
            timeout=15,
        )
        if result.returncode == 0 and result.stdout[:4] == b"\x89PNG":
            return result.stdout
        raise RuntimeError("Failed to take screenshot via ADB")

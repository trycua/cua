"""Build a WebView APK from a PWA manifest with pwa2apk (host-side, no sandbox).

pwa2apk is code that runs on this machine, so it is fetched at one reviewed
commit, never at a branch. The keystore password never appears in a command
line, where any local user could read it: ``keytool`` reads it from its
environment and ``_pwa2apk_build.js`` from stdin.
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
import re
import shutil
import subprocess
from pathlib import Path
from urllib.parse import urlsplit

from cua_sandbox._atomic import publish, staging_dir
from cua_sandbox._download import loggable_url
from cua_sandbox._paths import cua_home

logger = logging.getLogger(__name__)

PWA2APK_REPO = "https://github.com/trycua/pwa2apk.git"
#: The last commit of the archived repository (it has no releases). Changing it
#: means reading the new code: ``_pwa2apk_build.js`` relies on how it calls
#: keytool and Gradle.
PWA2APK_COMMIT = "5bdbc3581ae8a51e399447fa7ffe50c11fd853a9"
#: gradle-8.2-bin.zip, which pwa2apk's Gradle wrapper downloads, as published at
#: https://services.gradle.org/distributions/gradle-8.2-bin.zip.sha256
GRADLE_SHA256 = "38f66cd6eef217b4c35855bb11ea4e9fbc53594ccccb5fb82dfd317ef8c2c5a3"

_BUILD_SCRIPT = Path(__file__).parent / "_pwa2apk_build.js"
_PASSWORD_ENV = "CUA_PWA2APK_KEYSTORE_PASSWORD"

#: Git hooks set these, and they would point git at another repository.
_GIT_REPO_ENV = frozenset(
    {
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_SHALLOW_FILE",
    }
)

_JAVA_HOMES = (
    # Linux
    "/usr/lib/jvm/java-17-openjdk-amd64",
    "/usr/lib/jvm/java-21-openjdk-amd64",
    # macOS (Homebrew ARM): prefer @17/@21 over unversioned (may be JDK 25+)
    "/opt/homebrew/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home",
    "/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home",
    "/opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home",
    # macOS (Homebrew Intel)
    "/usr/local/opt/openjdk@17/libexec/openjdk.jdk/Contents/Home",
    "/usr/local/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home",
    "/usr/local/opt/openjdk/libexec/openjdk.jdk/Contents/Home",
)


def _git(directory: Path, *args: str) -> str:
    env = {k: v for k, v in os.environ.items() if k not in _GIT_REPO_ENV}
    env["GIT_TERMINAL_PROMPT"] = "0"
    settings = ["-c", f"core.hooksPath={os.devnull}", "-c", "core.autocrlf=false"]
    result = subprocess.run(
        ["git", *settings, "-C", str(directory), *args],
        capture_output=True,
        text=True,
        env=env,
        timeout=60,
    )
    if result.returncode != 0:
        raise RuntimeError(f"Failed to fetch pwa2apk (git {args[0]}): {result.stderr}")
    return result.stdout.strip()


def _source() -> Path:
    """pwa2apk at the pinned commit, fetched on first use.

    Only the user's own cua home is trusted. A shared, world-writable location
    such as /tmp is never probed: any local user could plant code there that we
    would then run with node. The directory is named after the commit and gets
    that name only once complete, so an old checkout of a branch is never used.
    """
    source = cua_home() / f"pwa2apk-{PWA2APK_COMMIT}"
    if source.exists():
        return source
    logger.info("Fetching pwa2apk %s...", PWA2APK_COMMIT)
    with staging_dir(source.parent, "pwa2apk-") as staging:
        checkout = staging / "pwa2apk"
        checkout.mkdir()
        _git(checkout, "init", "--quiet", "--template=")
        # Git names a commit by the hash of its content, so this can only fetch that code.
        _git(checkout, "fetch", "--quiet", "--depth=1", PWA2APK_REPO, PWA2APK_COMMIT)
        _git(checkout, "checkout", "--quiet", "--detach", PWA2APK_COMMIT)
        commit = _git(checkout, "rev-parse", "HEAD")
        if commit != PWA2APK_COMMIT:
            raise RuntimeError(f"Fetched pwa2apk {commit}, expected {PWA2APK_COMMIT}")
        try:
            checkout.rename(source)
        except OSError:
            if not source.exists():  # else another build fetched it meanwhile
                raise
    return source


def _package_from_url(manifest_url: str) -> str:
    """The package name pwa2apk derives: foo.example.com becomes com.example.foo."""
    parts = [part for part in reversed((urlsplit(manifest_url).hostname or "").split(".")) if part]
    parts = [re.sub(r"[^a-zA-Z0-9]", "_", part) for part in parts]
    return ".".join(f"_{part}" if part[0].isdigit() else part for part in parts)


def _build_env() -> dict[str, str]:
    env = dict(os.environ)
    if "JAVA_HOME" not in env:
        java_home = next((home for home in _JAVA_HOMES if Path(home).exists()), None)
        if java_home is None:
            raise RuntimeError("No JDK found for pwa2apk; install JDK 17 or 21 or set JAVA_HOME")
        env["JAVA_HOME"] = java_home
    if not any(Path(env[k]).exists() for k in ("ANDROID_HOME", "ANDROID_SDK_ROOT") if env.get(k)):
        sdk = cua_home() / "android-sdk"
        if sdk.exists():
            env["ANDROID_HOME"] = str(sdk)
    return env


def _debug_keystore(keystore: Path, alias: str, password: str, env: dict[str, str]) -> Path:
    """The generated keystore for one app, kept so that its updates install."""
    if keystore.exists():
        return keystore
    logger.info("Generating a debug keystore...")
    with staging_dir(keystore.parent, "keystore-") as staging:
        partial = staging / keystore.name
        result = subprocess.run(
            [
                str(Path(env["JAVA_HOME"]) / "bin" / "keytool"),
                "-genkeypair",
                *("-keystore", str(partial)),
                *("-alias", alias),
                *("-keyalg", "RSA", "-keysize", "2048", "-validity", "10000"),
                *("-storepass:env", _PASSWORD_ENV),
                *("-keypass:env", _PASSWORD_ENV),
                *("-dname", "CN=pwa2apk, OU=Dev, O=CUA, L=SF, S=CA, C=US"),
            ],
            capture_output=True,
            text=True,
            env={**env, _PASSWORD_ENV: password},
            timeout=30,
        )
        if result.returncode != 0:
            raise RuntimeError(f"keytool failed: {result.stdout}{result.stderr}")
        publish(partial, keystore)
    return keystore


async def build_pwa2apk(
    manifest_url: str,
    package_name: str | None = None,
    keystore_path: str | None = None,
    keystore_alias: str = "android",
    keystore_password: str = "android",
) -> tuple:
    """Build a WebView-based APK using pwa2apk (no Chrome dependency).

    Returns ``(apk_path, sha256_fingerprint)``.
    """
    from cua_sandbox.runtime._twa_manifest import (
        validate_manifest_url,
        validate_package_id,
    )

    validate_manifest_url(manifest_url)
    if package_name:
        # It becomes part of file names and of build.gradle, which runs on this machine.
        validate_package_id(package_name)
    else:
        package_name = _package_from_url(manifest_url)

    node = shutil.which("node")
    if not node:
        raise RuntimeError("node not found on PATH; required for pwa2apk")
    env = _build_env()
    source = _source()

    cache = cua_home() / "pwa2apk-cache"
    cache_key = hashlib.sha256(f"{manifest_url}|{package_name}".encode()).hexdigest()[:12]
    output_apk = cache / f"{cache_key}.apk"
    # Earlier releases built here and left the password behind, readable by others.
    (cache / cache_key / "keystore.properties").unlink(missing_ok=True)
    if keystore_path:
        keystore = Path(keystore_path).absolute()
    else:
        keystore = _debug_keystore(
            cache / cache_key / "debug.keystore", keystore_alias, keystore_password, env
        )

    logger.info(f"Building APK with pwa2apk: {loggable_url(manifest_url)}")
    with staging_dir(cache, "build-") as staging:
        built_apk = staging / "app.apk"
        options = {
            "source": str(source),
            "workDir": str(staging),
            "manifestUrl": manifest_url,
            "packageName": package_name,
            "keystore": str(keystore),
            "keystoreAlias": keystore_alias,
            "keystorePassword": keystore_password,
            "outputPath": str(built_apk),
            "gradleSha256": GRADLE_SHA256,
        }
        result = subprocess.run(
            [node, str(_BUILD_SCRIPT)],
            input=json.dumps(options),
            capture_output=True,
            text=True,
            env=env,
            timeout=300,
        )
        if result.returncode != 0:
            raise RuntimeError(
                f"pwa2apk build failed:\nstdout: {result.stdout}\nstderr: {result.stderr}"
            )
        if not built_apk.exists():
            raise RuntimeError("pwa2apk did not produce an APK")
        publish(built_apk, output_apk)

    fingerprint = ""
    for line in result.stdout.splitlines():
        if "SHA-256:" in line:
            fingerprint = line.split("SHA-256:", 1)[1].strip()
            break
    return output_apk, fingerprint

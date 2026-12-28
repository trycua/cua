"""pwa2apk runs at a reviewed commit and never puts the keystore password in argv."""

from __future__ import annotations

import asyncio
import json
import os
import re
import shutil
import stat
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_sandbox._paths import cua_home
from cua_sandbox.builder import cache, pwa2apk
from cua_sandbox.image import Image
from cua_sandbox.runtime._twa_manifest import UnsafeManifestError

URL = "https://todo.example.com/manifest.json"
PASSWORD = "s3cr#t \\pa:ss=!\nstoreFile=/evil"
FINGERPRINT = "AB:CD:EF"
WRAPPER = "template/gradle/wrapper/gradle-wrapper.properties"

NODE = shutil.which("node")
needs_node = pytest.mark.skipif(
    not NODE or os.name != "posix", reason="node not installed, or no POSIX shell"
)


def _java_home() -> str | None:
    try:
        return pwa2apk._build_env()["JAVA_HOME"]
    except RuntimeError:
        return None


JAVA_HOME = _java_home()
needs_jdk = pytest.mark.skipif(
    not JAVA_HOME or not (Path(JAVA_HOME) / "bin" / "java").exists(), reason="no JDK installed"
)


def build(*args, **kwargs):
    return asyncio.run(pwa2apk.build_pwa2apk(*args, **kwargs))


# -- the pinned source ---------------------------------------------------------


def git(directory: Path, *args: str) -> str:
    identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"]
    command = ["git", *identity, "-c", f"core.hooksPath={os.devnull}", *args]
    return subprocess.run(
        command, cwd=directory, check=True, capture_output=True, text=True
    ).stdout.strip()


@pytest.fixture
def upstream(tmp_path, monkeypatch):
    """A pwa2apk repository whose branch moved on after the pinned commit."""
    for name in pwa2apk._GIT_REPO_ENV:  # set when the tests run from a git hook
        monkeypatch.delenv(name, raising=False)
    repo = tmp_path / "upstream"
    (repo / "src").mkdir(parents=True)
    git(repo, "init", "--quiet", "--template=")
    git(repo, "config", "uploadpack.allowAnySHA1InWant", "true")
    index = repo / "src" / "index.js"
    index.write_text("reviewed\n")
    (repo / WRAPPER).parent.mkdir(parents=True)
    (repo / WRAPPER).write_text("distributionUrl=x\n")
    git(repo, "add", ".")
    git(repo, "commit", "--quiet", "-m", "one")
    commit = git(repo, "rev-parse", "HEAD")
    index.write_text("not reviewed\n")
    git(repo, "commit", "--quiet", "-a", "-m", "two")
    monkeypatch.setattr(pwa2apk, "PWA2APK_REPO", repo.as_uri())
    monkeypatch.setattr(pwa2apk, "PWA2APK_COMMIT", commit)
    return repo


def test_pins_are_full_hashes():
    assert re.fullmatch(r"[0-9a-f]{40}", pwa2apk.PWA2APK_COMMIT)
    assert re.fullmatch(r"[0-9a-f]{64}", pwa2apk.GRADLE_SHA256)
    assert pwa2apk.PWA2APK_REPO == "https://github.com/trycua/pwa2apk.git"


def test_the_pinned_commit_is_used_not_the_branch_or_an_old_clone(upstream):
    old = cua_home() / "pwa2apk" / "src"
    old.mkdir(parents=True)
    (old / "index.js").write_text("cloned from a branch\n")
    source = pwa2apk._source()
    assert (source / "src" / "index.js").read_text() == "reviewed\n"
    assert source.name == f"pwa2apk-{pwa2apk.PWA2APK_COMMIT}"
    assert git(source, "rev-parse", "HEAD") == pwa2apk.PWA2APK_COMMIT
    assert {p.name for p in cua_home().iterdir()} == {"pwa2apk", source.name}
    shutil.rmtree(upstream)
    assert pwa2apk._source() == source  # nothing is fetched again


def test_a_commit_that_cannot_be_fetched_installs_nothing(upstream, monkeypatch):
    monkeypatch.setattr(pwa2apk, "PWA2APK_COMMIT", "0" * 40)
    with pytest.raises(RuntimeError, match="Failed to fetch pwa2apk"):
        pwa2apk._source()
    assert list(cua_home().iterdir()) == []


def test_a_different_commit_is_refused(upstream, monkeypatch):
    real = pwa2apk._git
    monkeypatch.setattr(
        pwa2apk, "_git", lambda d, *a: "f" * 40 if a[0] == "rev-parse" else real(d, *a)
    )
    with pytest.raises(RuntimeError, match="expected"):
        pwa2apk._source()
    assert list(cua_home().iterdir()) == []


def test_the_repository_of_a_git_hook_is_left_alone(upstream, monkeypatch, tmp_path):
    before = git(upstream, "rev-parse", "HEAD")
    monkeypatch.setenv("GIT_DIR", str(upstream / ".git"))
    monkeypatch.setenv("GIT_WORK_TREE", str(upstream))
    source = pwa2apk._source()
    assert (source / "src" / "index.js").read_text() == "reviewed\n"
    monkeypatch.delenv("GIT_DIR")
    monkeypatch.delenv("GIT_WORK_TREE")
    assert git(upstream, "rev-parse", "HEAD") == before
    assert (upstream / "src" / "index.js").read_text() == "not reviewed\n"


# -- the pinned source in Image.to_cloud_init ----------------------------------

needs_bash = pytest.mark.skipif(
    os.name != "posix" or not shutil.which("bash"), reason="no POSIX shell"
)


def run_cloud_init(tmp_path: Path, before: str = "true") -> tuple[int, str, list[str]]:
    """Run the script with a node and an adb that only record their arguments."""
    bin_dir, tmp, log = tmp_path / "bin", tmp_path / "tmp", tmp_path / "log"
    bin_dir.mkdir()
    tmp.mkdir()
    log.write_text("")
    for name in ("node", "adb"):
        tool = bin_dir / name
        tool.write_text(f'#!/bin/sh\necho {name} "$@" >> "$TEST_LOG"\n')
        tool.chmod(0o755)
    env = {**os.environ, "TMPDIR": str(tmp), "TEST_LOG": str(log)}
    env["PATH"] = f"{bin_dir}{os.pathsep}{env['PATH']}"
    script = Image.android().run(before).pwa_install(URL).to_cloud_init()
    result = subprocess.run(["bash", "-c", script], env=env, capture_output=True, text=True)
    return result.returncode, result.stderr, log.read_text().splitlines()


def test_cloud_init_names_the_pinned_commit():
    script = Image.android().pwa_install(URL).to_cloud_init()
    commit = pwa2apk.PWA2APK_COMMIT
    lines = script.splitlines()
    fetch = next(line for line in lines if " fetch " in line)
    assert fetch.endswith(f" {pwa2apk.PWA2APK_REPO} {commit}")
    order = [
        lines.index(fetch),
        lines.index(f'git -C "$pwa2apk" checkout --quiet --detach {commit}'),
        lines.index(f'if [ "$(git -C "$pwa2apk" rev-parse HEAD)" != {commit} ]; then'),
        next(i for i, line in enumerate(lines) if line.startswith("node ")),
    ]
    assert order == sorted(order)
    assert "git clone" not in script
    # A fixed path in /tmp could hold a checkout that another user put there.
    assert "mktemp -d" in script and "/tmp/pwa2apk/" not in script


@needs_bash
def test_cloud_init_runs_the_pinned_commit_not_the_branch(upstream, tmp_path):
    code, stderr, calls = run_cloud_init(tmp_path)
    assert code == 0, stderr
    (checkout,) = (tmp_path / "tmp").iterdir()
    assert git(checkout, "rev-parse", "HEAD") == pwa2apk.PWA2APK_COMMIT
    assert (checkout / "src" / "index.js").read_text() == "reviewed\n"
    assert stat.S_IMODE(checkout.stat().st_mode) == 0o700
    wrapper = (checkout / WRAPPER).read_text().splitlines()
    assert "distributionUrl=x" in wrapper
    assert f"distributionSha256Sum={pwa2apk.GRADLE_SHA256}" in wrapper
    apk = calls[1].removeprefix("adb install ")
    assert calls[0].startswith("node ") and calls[0].endswith(f"/src/cli.js {URL} --output {apk}")


@needs_bash
@pytest.mark.parametrize("before", ["true", "set +e"])
def test_cloud_init_runs_nothing_when_the_commit_cannot_be_fetched(
    upstream, tmp_path, monkeypatch, before
):
    monkeypatch.setattr(pwa2apk, "PWA2APK_COMMIT", "0" * 40)
    code, _, calls = run_cloud_init(tmp_path, before)
    assert code != 0
    assert calls == []


@needs_bash
def test_cloud_init_refuses_a_different_commit(upstream, tmp_path):
    # A git that checks out the right commit but reports another HEAD.
    lie = f'git() {{ case "$*" in *rev-parse*) echo {"f" * 40};; *) command git "$@";; esac; }}'
    code, stderr, calls = run_cloud_init(tmp_path, lie)
    assert code == 1
    assert "not at the pinned commit" in stderr
    assert calls == []


def test_a_new_pin_changes_the_layer_and_the_cache_key(tmp_path, monkeypatch):
    base = tmp_path / "base.qcow2"
    base.write_text("base")

    def key(image):
        return cache.cache_key(cache.cache_inputs(image, base, disk_format="qcow2", arch="x86_64"))

    def layer(image):
        return image.to_dict()["layers"][0]

    old = Image.android().pwa_install(URL)
    twa = Image.android().pwa_install(URL, builder="bubblewrap")
    assert layer(old)["pwa2apk_commit"] == pwa2apk.PWA2APK_COMMIT
    assert "pwa2apk_commit" not in layer(twa)
    assert key(Image.from_dict(old.to_dict())) == key(old)

    monkeypatch.setattr(pwa2apk, "PWA2APK_COMMIT", "a" * 40)
    new = Image.android().pwa_install(URL)
    assert key(new) != key(old)
    assert key(Image.android().pwa_install(URL, builder="bubblewrap")) == key(twa)
    # A saved image is built with the pinned commit, whatever commit it names.
    saved = old.to_dict()
    assert key(Image.from_dict(saved)) == key(new)
    assert layer(Image.from_dict(saved))["pwa2apk_commit"] == "a" * 40
    assert Image.from_dict(saved).to_cloud_init() == new.to_cloud_init()
    del saved["layers"][0]["pwa2apk_commit"], saved["layers"][0]["builder"]
    assert layer(Image.from_dict(saved))["pwa2apk_commit"] == "a" * 40
    assert "pwa2apk_commit" not in saved["layers"][0]


# -- the build -----------------------------------------------------------------

# Calls keytool and Gradle, and writes keystore.properties, the way the pinned
# pwa2apk does, and records what it was given.
FAKE_PWA2APK = r"""
const { execSync, execFileSync } = require('child_process');
const fs = require('fs');
const http = require('http');
const path = require('path');
async function buildApk(opts) {
  const log = process.env.TEST_LOG;
  const buildDir = path.join(process.env.HOME, '.cua', 'pwa2apk-cache', 'key');
  fs.mkdirSync(path.join(buildDir, 'gradle', 'wrapper'), { recursive: true });
  fs.writeFileSync(path.join(log, 'opts.json'), JSON.stringify({ ...opts, buildDir }));
  const wrapper = path.join(buildDir, 'gradle', 'wrapper', 'gradle-wrapper.properties');
  fs.writeFileSync(wrapper, 'distributionUrl=x');
  fs.writeFileSync(path.join(buildDir, 'gradlew'), process.env.TEST_GRADLEW, { mode: 0o755 });
  if (process.env.TEST_HTTP_URL) http.get(process.env.TEST_HTTP_URL, () => {});
  const keytool = path.join(process.env.JAVA_HOME, 'bin', 'keytool');
  const out = execFileSync(
    keytool,
    ['-list', '-v', '-keystore', opts.keystore, '-alias', opts.keystoreAlias,
     '-storepass', opts.keystorePassword],
    { timeout: 15000, encoding: 'utf-8' }
  );
  fs.writeFileSync(
    path.join(buildDir, 'keystore.properties'), `storePassword=${opts.keystorePassword}\n`
  );
  const env = { ...process.env, JAVA_HOME: process.env.JAVA_HOME };
  execSync('./gradlew assembleRelease --no-daemon -q 2>&1', { cwd: buildDir, env, stdio: 'inherit' });
  fs.copyFileSync(path.join(buildDir, 'app.apk'), opts.outputPath);
  return { apkPath: opts.outputPath, fingerprint: out.match(/SHA256:\s*([\dA-F:]+)/)[1] };
}
module.exports = { buildApk };
"""

# Each call appends its arguments to argv; the password goes to its own file.
FAKE_KEYTOOL = """#!/bin/sh
printf '%s\\n' keytool "$@" >> "$TEST_LOG/argv"
printf '%s' "$CUA_PWA2APK_KEYSTORE_PASSWORD" > "$TEST_LOG/keytool-password"
printf '%s' "$HOME" > "$TEST_LOG/keytool-home"
if [ "$1" = -genkeypair ]; then printf keystore > "$3"; fi
echo "SHA256: AB:CD:EF"
"""

FAKE_GRADLEW = """#!/bin/sh
printf '%s\\n' gradlew "$@" >> "$TEST_LOG/argv"
env > "$TEST_LOG/gradle-env"
ls -l keystore.properties > "$TEST_LOG/properties-mode"
cp keystore.properties gradle/wrapper/gradle-wrapper.properties "$TEST_LOG"
[ -z "$TEST_GRADLE_FAILS" ] || exit 1
printf apk > app.apk
"""


@pytest.fixture
def host(tmp_path, monkeypatch):
    """A host with fake keytool, Gradle and pwa2apk that record what they get."""
    log = tmp_path / "log"
    java = tmp_path / "java"
    home = tmp_path / "home"
    source = cua_home() / f"pwa2apk-{pwa2apk.PWA2APK_COMMIT}" / "src"
    for directory in (log, java / "bin", home, source):
        directory.mkdir(parents=True)
    (source / "index.js").write_text(FAKE_PWA2APK)
    keytool = java / "bin" / "keytool"
    keytool.write_text(FAKE_KEYTOOL)
    keytool.chmod(0o755)
    for name, value in {
        "HOME": home,
        "JAVA_HOME": java,
        "TEST_LOG": log,
        "TEST_GRADLEW": FAKE_GRADLEW,
    }.items():
        monkeypatch.setenv(name, str(value))

    commands = []
    run = subprocess.run

    def spy(command, **kwargs):
        commands.append(command)
        return run(command, **kwargs)

    monkeypatch.setattr(subprocess, "run", spy)
    return SimpleNamespace(log=log, home=home, commands=commands)


def read_properties(text: str) -> dict[str, str]:
    """What java.util.Properties reads from \\uXXXX-escaped lines."""
    pairs = (line.split("=", 1) for line in text.splitlines())
    return {
        key: re.sub(r"\\u([0-9a-f]{4})", lambda m: chr(int(m[1], 16)), value)
        for key, value in pairs
    }


def assert_no_password_left(password=PASSWORD):
    for path in cua_home().rglob("*"):
        assert path.name != "keystore.properties"
        assert not path.is_file() or password.encode() not in path.read_bytes()
    assert not list((cua_home() / "pwa2apk-cache").glob("*.partial"))


@needs_node
@pytest.mark.parametrize("own_keystore", [True, False])
def test_the_password_never_reaches_a_command_line(host, tmp_path, own_keystore):
    keystore = None
    if own_keystore:
        keystore = tmp_path / "release key.jks"
        keystore.write_text("keystore")
    apk, fingerprint = build(URL, "com.example.todo", keystore, "release", PASSWORD)
    assert apk.read_text() == "apk" and fingerprint == FINGERPRINT

    argv = (host.log / "argv").read_text() + "\n".join(str(a) for c in host.commands for a in c)
    assert "s3cr" not in argv
    assert "-storepass:env" in argv and "-storepass\n" not in argv and "-keypass\n" not in argv
    assert ("-genkeypair" in argv) != own_keystore

    # Every program that needs the password still got it, and only those.
    assert (host.log / "keytool-password").read_text() == PASSWORD
    assert "s3cr" not in (host.log / "gradle-env").read_text()
    assert "s3cr" not in (host.log / "opts.json").read_text()
    properties = read_properties((host.log / "keystore.properties").read_text())
    expected = keystore or next((cua_home() / "pwa2apk-cache").glob("*/debug.keystore"))
    assert properties == {
        "storeFile": str(expected),
        "storePassword": PASSWORD,
        "keyAlias": "release",
        "keyPassword": PASSWORD,
    }
    assert (host.log / "properties-mode").read_text().startswith("-rw-------")
    assert_no_password_left()


@needs_node
def test_the_build_directory_is_private_and_outside_the_home(host):
    build(URL, "com.example.todo")
    options = json.loads((host.log / "opts.json").read_text())
    assert Path(options["buildDir"]).is_relative_to(cua_home() / "pwa2apk-cache")
    assert not Path(options["buildDir"]).exists()
    assert list(host.home.iterdir()) == []
    assert (host.log / "keytool-home").read_text() == str(host.home)
    assert f"\nHOME={host.home}\n" in "\n" + (host.log / "gradle-env").read_text()


@needs_node
def test_gradle_is_checked_against_the_pinned_hash(host):
    build(URL)
    wrapper = (host.log / "gradle-wrapper.properties").read_text().splitlines()
    assert wrapper == ["distributionUrl=x", f"distributionSha256Sum={pwa2apk.GRADLE_SHA256}"]


@needs_node
def test_a_failed_build_leaves_no_password_and_keeps_the_old_apk(host, monkeypatch):
    apk, _ = build(URL, None, None, "android", PASSWORD)
    apk.write_text("good")
    monkeypatch.setenv("TEST_GRADLE_FAILS", "1")
    with pytest.raises(RuntimeError, match="pwa2apk build failed") as error:
        build(URL, None, None, "android", PASSWORD)
    assert "s3cr" not in str(error.value)
    assert apk.read_text() == "good"
    assert_no_password_left()


@needs_node
def test_a_timeout_leaves_no_password(host, monkeypatch):
    spy = subprocess.run

    def short(command, **kwargs):
        if command[0] == NODE:
            kwargs["timeout"] = 1.5
        return spy(command, **kwargs)

    monkeypatch.setattr(subprocess, "run", short)
    monkeypatch.setenv("TEST_GRADLEW", FAKE_GRADLEW + "exec sleep 3 >/dev/null 2>&1\n")
    with pytest.raises(subprocess.TimeoutExpired) as error:
        build(URL, None, None, "android", PASSWORD)
    assert (host.log / "keystore.properties").exists()  # it got as far as Gradle
    assert "s3cr" not in str(error.value)
    assert_no_password_left()


@needs_node
def test_the_debug_keystore_of_an_earlier_release_is_reused(host):
    # sha256("<url>|<package>")[:12], where pwa2apk itself used to build.
    cached = cua_home() / "pwa2apk-cache" / "96a86ed998e9"
    cached.mkdir(parents=True)
    (cached / "debug.keystore").write_text("old key")
    (cached / "keystore.properties").write_text(f"storePassword={PASSWORD}")
    for package in (None, "com.example.todo"):
        build(URL, package, None, "android", PASSWORD)
    assert "-genkeypair" not in (host.log / "argv").read_text()
    assert (cached / "debug.keystore").read_text() == "old key"
    assert_no_password_left()


@needs_node
@pytest.mark.parametrize("url", ["http://cdn.example.com/icon.png", "http://127.0.0.1:1/x"])
def test_plain_http_downloads_from_elsewhere_are_refused(host, monkeypatch, url):
    monkeypatch.setenv("TEST_HTTP_URL", url)
    with pytest.raises(RuntimeError, match="refusing to download"):
        build(URL)


@pytest.mark.parametrize(
    ("url", "package"),
    [
        ("http://example.com/manifest.json", None),
        ("file:///etc/passwd", None),
        ("--output", None),
        (URL, "com.x'+y+'"),
        (URL, "../../evil.app"),
    ],
)
def test_unsafe_arguments_are_refused_before_anything_runs(monkeypatch, url, package):
    monkeypatch.setattr(subprocess, "run", lambda *a, **k: pytest.fail("ran a command"))
    with pytest.raises(UnsafeManifestError):
        build(url, package)


@pytest.mark.parametrize(
    ("url", "package"),
    [
        (URL, "com.example.todo"),
        ("https://my-app.4chan.example/m.json", "example._4chan.my_app"),
        ("http://10.0.2.2:3000/m.json", "_2._2._0._10"),
    ],
)
def test_the_default_package_name_is_the_one_pwa2apk_derives(url, package):
    assert pwa2apk._package_from_url(url) == package


# -- the real tools ------------------------------------------------------------


@needs_jdk
def test_keytool_reads_the_password_from_the_environment(tmp_path):
    env = {**os.environ, "JAVA_HOME": JAVA_HOME}
    password = PASSWORD.split("\n")[0]
    keystore = pwa2apk._debug_keystore(tmp_path / "k" / "debug.keystore", "app", password, env)
    if os.name == "posix":
        assert stat.S_IMODE(keystore.stat().st_mode) == 0o600
    assert [p.name for p in keystore.parent.iterdir()] == ["debug.keystore"]

    def lists(value):
        return subprocess.run(
            [f"{JAVA_HOME}/bin/keytool", "-list", "-alias", "app"]
            + ["-keystore", str(keystore), "-storepass:env", "P"],
            env={**env, "P": value},
            capture_output=True,
        ).returncode

    assert lists(password) == 0 and lists("wrong-password") != 0


@needs_node
@needs_jdk
def test_java_reads_back_the_signing_config(host, tmp_path):
    build(URL, "com.example.todo", None, "a b", PASSWORD)
    program = tmp_path / "Show.java"
    program.write_text(
        "public class Show { public static void main(String[] a) throws Exception {"
        " var p = new java.util.Properties(); p.load(new java.io.FileInputStream(a[0]));"
        ' System.out.print(p.size() + "|" + p.get("keyAlias") + "|" + p.get("storePassword")); } }'
    )
    java = [f"{JAVA_HOME}/bin/java", str(program), str(host.log / "keystore.properties")]
    shown = subprocess.run(java, capture_output=True, text=True, check=True).stdout
    assert shown == f"4|a b|{PASSWORD}"

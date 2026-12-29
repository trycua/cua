"""Website-controlled manifest values never reach Bubblewrap's Groovy templates."""

from __future__ import annotations

import copy
import hashlib
import json
import shlex
import shutil
import stat
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_sandbox.image import Image
from cua_sandbox.runtime import android_emulator as android
from cua_sandbox.runtime._twa_manifest import (
    BUBBLEWRAP_VERSION,
    UnsafeManifestError,
    validate_manifest_url,
    validate_package_id,
    validate_twa_manifest,
)

BW_INIT = Path(android.__file__).parent / "_bw_init.js"
URL = "https://app.example.com/manifest.json"
NODE = shutil.which("node")
needs_node = pytest.mark.skipif(not NODE, reason="node not installed")

# What bubblewrap 1.28.1 produces for a full-featured PWA.
VALID = {
    "packageId": "com.example.app",
    "host": "app.example.com",
    "name": "Caf\u00e9 To-do & Notes \u2705",
    "launcherName": "To-do",
    "display": "standalone",
    "displayOverride": ["window-controls-overlay", "minimal-ui"],
    "themeColor": "#FFFFFF",
    "backgroundColor": "#0a0B0c",
    "enableNotifications": True,
    "startUrl": "/app/?source=pwa&lang=en-US",
    "iconUrl": "https://cdn.example.net/icon%20(1).png",
    "splashScreenFadeOutDuration": 300,
    "signingKey": {"path": "/k", "alias": "android"},
    "appVersionName": "1",
    "appVersion": "1",
    "appVersionCode": 1,
    "shortcuts": [
        {
            "name": "New item",
            "shortName": "New",
            "url": "https://app.example.com/new",
            "chosenIconUrl": "https://app.example.com/new.png",
        }
    ],
    "generatorApp": "unknown",
    "webManifestUrl": URL,
    "manifestUrl": URL,
    "fallbackType": "customtabs",
    "features": {},
    "alphaDependencies": {"enabled": False},
    "enableSiteSettingsShortcut": True,
    "isChromeOSOnly": False,
    "isMetaQuest": False,
    "fullScopeUrl": "https://app.example.com/app/",
    "minSdkVersion": 24,
    "shareTarget": {
        "action": "https://app.example.com/share",
        "method": "POST",
        "enctype": "multipart/form-data",
        "params": {"title": "t", "files": [{"name": "f", "accept": ["image/*", ".csv"]}]},
    },
    "orientation": "portrait",
    "fingerprints": [],
    "additionalTrustedOrigins": [],
    "retainedBundles": [],
    "protocolHandlers": [{"protocol": "web+todo", "url": "https://app.example.com/?u=%s"}],
    "fileHandlers": [{"actionUrl": "https://app.example.com/open", "mimeTypes": ["text/csv"]}],
    "launchHandlerClientMode": "navigate-existing",
}

GROOVY = "/x'+['touch','/tmp/pwn'].execute()+'"
INJECTIONS = [GROOVY, "${'id'.execute()}", "a`id`", 'a"b', "a'b", "a\\b", "a\nb", "a\rb", "a\x00b"]
STRING_FIELDS = [
    ("packageId",),
    ("host",),
    ("name",),
    ("launcherName",),
    ("startUrl",),
    ("fullScopeUrl",),
    ("webManifestUrl",),
    ("manifestUrl",),
    ("iconUrl",),
    ("themeColor",),
    ("backgroundColor",),
    ("display",),
    ("displayOverride", 0),
    ("orientation",),
    ("appVersionName",),
    ("generatorApp",),
    ("fallbackType",),
    ("launchHandlerClientMode",),
    ("shortcuts", 0, "name"),
    ("shortcuts", 0, "shortName"),
    ("shortcuts", 0, "url"),
    ("shortcuts", 0, "chosenIconUrl"),
    ("shareTarget", "action"),
    ("shareTarget", "method"),
    ("shareTarget", "enctype"),
    ("shareTarget", "params", "title"),
    ("shareTarget", "params", "files", 0, "name"),
    ("shareTarget", "params", "files", 0, "accept", 0),
    ("protocolHandlers", 0, "protocol"),
    ("protocolHandlers", 0, "url"),
    ("fileHandlers", 0, "actionUrl"),
    ("fileHandlers", 0, "mimeTypes", 0),
    ("signingKey", "path"),
    ("signingKey", "alias"),
]
ICON_FIELDS = [
    ("iconUrl",),
    ("maskableIconUrl",),
    ("monochromeIconUrl",),
    ("shortcuts", 0, "chosenIconUrl"),
    ("shortcuts", 0, "chosenMaskableIconUrl"),
    ("shortcuts", 0, "chosenMonochromeIconUrl"),
]
LOCAL_ICONS = [
    "http://localhost/icon.png",
    "http://127.0.0.1/icon.png",
    "http://127.0.0.1:8080/icon.png",
    "http://10.0.2.2/icon.png",
    "http://10.0.3.2/icon.png",
    "https://localhost/icon.png",
    "https://localhost./icon.png",
    "https://app.localhost/icon.png",
    "https://127.0.0.1/icon.png",
    "https://127.1/icon.png",
    "https://2130706433/icon.png",
    "https://0x7f000001/icon.png",
    "https://0.0.0.0/icon.png",
    "https://10.1.2.3/icon.png",
    "https://169.254.169.254/icon.png",
    "https://172.16.0.1/icon.png",
    "https://192.168.1.1/icon.png",
]


def with_value(path: tuple, value) -> dict:
    manifest = copy.deepcopy(VALID)
    node = manifest
    for key in path[:-1]:
        node = node[key]
    node[path[-1]] = value
    return manifest


GOOD = [
    with_value(("shortcuts", 0, "url"), "/new"),
    with_value(("iconUrl",), "https://8.8.8.8/icon.png"),
    with_value(("iconUrl",), "https://127.0.0.1.example.com/icon.png"),
    with_value(
        ("signingKey",),
        {"path": "C:/My Keys/k.jks", "alias": "key-1", "password": "p$'", "keypassword": "p"},
    ),
]
BAD = [with_value(field, bad) for field in STRING_FIELDS for bad in INJECTIONS]
BAD += [with_value(field, icon) for field in ICON_FIELDS for icon in LOCAL_ICONS]
BAD += [
    with_value(path, value)
    for path, value in [
        (("startUrl",), "//evil.example/x"),
        (("startUrl",), "app"),
        (("startUrl",), URL),
        (("fullScopeUrl",), "https://evil.example/"),
        (("fullScopeUrl",), "http://app.example.com/"),
        (("shortcuts", 0, "url"), "https://app.example.com@evil.example/"),
        (("shortcuts", 0, "url"), "https://app.example.com:444/"),
        (("iconUrl",), "file:///etc/passwd"),
        (("iconUrl",), "http://cdn.example.net/i.png"),
        (("host",), "app.example.com/x"),
        (("host",), ""),
        (("themeColor",), "red"),
        (("themeColor",), "#fff"),
        (("themeColor",), "#ffffff\n"),
        (("packageId",), "nodots"),
        (("packageId",), "com.1abc"),
        (("packageId",), "com.example.app\n"),
        (("name",), ""),
        (("name",), ["x"]),
        (("name",), "a\u2028b"),
        (("appVersionCode",), "1"),
        (("minSdkVersion",), "24; x"),
        (("enableNotifications",), "true"),
        (("features",), {"playBilling": {"enabled": True}}),
        (("additionalTrustedOrigins",), ["evil.example"]),
        (("serviceAccountJsonFile",), "x"),
        (("signingKey",), None),
        (("signingKey",), []),
        (("signingKey",), "x"),
        (("signingKey",), {"path": "/k", "alias": "android", "extra": "x"}),
        (("signingKey", "path"), None),
        (("signingKey", "path"), "/k<x>"),
        (("signingKey", "alias"), "a;id"),
        (("signingKey", "alias"), "a b"),
        (("signingKey", "password"), 1),
        (("signingKey", "keypassword"), {}),
    ]
]
BAD.append({k: v for k, v in VALID.items() if k != "startUrl"})


def test_python_accepts_a_valid_manifest():
    validate_twa_manifest(VALID, [URL])
    for manifest in GOOD:
        validate_twa_manifest(manifest, [URL])


def test_python_rejects_every_bad_manifest():
    for manifest in BAD:
        with pytest.raises(UnsafeManifestError):
            validate_twa_manifest(manifest, [URL])
            pytest.fail(f"accepted {manifest}")


@needs_node
def test_js_applies_the_same_rules():
    script = f"""
      const {{ validateTwaManifest }} = require({json.dumps(str(BW_INIT))});
      const cases = JSON.parse(require('fs').readFileSync(0, 'utf8'));
      console.log(JSON.stringify(cases.map((c) => {{
        try {{ validateTwaManifest(c, [{json.dumps(URL)}]); return true; }} catch (e) {{
          if (!e.message.startsWith('Unsafe web manifest field')) throw e;
          return false;
        }}
      }})));"""
    out = subprocess.run(
        [NODE, "-e", script], input=json.dumps([VALID, *GOOD, *BAD]), capture_output=True, text=True
    )
    assert out.returncode == 0, out.stderr
    assert json.loads(out.stdout) == [True] * (1 + len(GOOD)) + [False] * len(BAD)


def test_local_development_server_is_allowed():
    url = "http://10.0.2.2:3000/manifest.json"
    validate_manifest_url(url)
    manifest = with_value(("host",), "10.0.2.2:3000")
    manifest.update(webManifestUrl="http://127.0.0.1:3000/manifest.json", manifestUrl=url)
    for key in ("fullScopeUrl", "shortcuts", "shareTarget", "protocolHandlers", "fileHandlers"):
        del manifest[key]
    trusted = [url, "http://127.0.0.1:3000/manifest.json"]
    for origin in ("http://10.0.2.2:3000", "http://127.0.0.1:3000", "https://cdn.example.net"):
        validate_twa_manifest({**manifest, "iconUrl": f"{origin}/icon.png"}, trusted)
    # Only the server the caller named, not another port or local name.
    for origin in ("http://127.0.0.1:3001", "http://127.0.0.1", "http://localhost:3000"):
        with pytest.raises(UnsafeManifestError, match="iconUrl"):
            validate_twa_manifest({**manifest, "iconUrl": f"{origin}/icon.png"}, trusted)


@pytest.mark.parametrize(
    "url",
    [
        "http://example.com/m.json",
        "https://x.example/m'.json",
        "https://x.example/$(id)",
        "file:///m",
    ],
)
def test_unsafe_manifest_url(url):
    with pytest.raises(UnsafeManifestError):
        validate_manifest_url(url)


# -- Image.pwa_install and Image.to_cloud_init --------------------------------

QUOTE_INJECTION = "https://x.example/m.json'; touch /tmp/pwn; '"


def pwa_image(**layer) -> Image:
    """An image whose layer skipped pwa_install(), as a deserialized one does."""
    return Image.android()._add_layer({"type": "pwa_install", "manifest_url": URL, **layer})


@pytest.mark.parametrize("url", [QUOTE_INJECTION, "https://x.example/$(id)", "http://example.com/"])
@pytest.mark.parametrize("builder", ["pwa2apk", "bubblewrap"])
def test_image_refuses_an_unsafe_manifest_url(url, builder):
    with pytest.raises(UnsafeManifestError, match="manifest_url"):
        Image.android().pwa_install(url, builder=builder)
    with pytest.raises(UnsafeManifestError, match="manifest_url"):
        pwa_image(manifest_url=url, builder=builder).to_cloud_init()


def test_cloud_init_quotes_the_manifest_url():
    url = "https://app.example.com/m.json?a=1&b=(2)"
    script = Image.android().pwa_install(url).to_cloud_init()
    line = next(line for line in script.splitlines() if line.startswith("node "))
    assert shlex.split(line)[2] == url
    assert shlex.quote(url) in line


def test_cloud_init_refuses_bubblewrap():
    image = Image.android().pwa_install(URL, builder="bubblewrap")
    with pytest.raises(ValueError, match="AndroidEmulatorRuntime"):
        image.to_cloud_init()
    with pytest.raises(ValueError, match="cannot build a PWA"):
        pwa_image(builder="other").to_cloud_init()


def test_package_id():
    validate_package_id("com.example_2.App")
    with pytest.raises(UnsafeManifestError):
        validate_package_id("com.example'+x+'")


# -- _bw_init.js end to end, with a stand-in for @bubblewrap/core -------------

FAKE_CORE = """
const fs = require('fs');
class TwaManifest {
  static fromWebManifestJson(url, m) {
    const twa = new TwaManifest();
    const start = new URL(m.start_url || '/', url);
    Object.assign(twa, {
      host: url.host, name: m.name, launcherName: m.short_name || m.name,
      themeColor: m.theme_color || '#FFFFFF',
      startUrl: start.pathname + start.search,
      fullScopeUrl: new URL(m.scope || '.', url).toString(),
      webManifestUrl: url.toString(),
      shortcuts: (m.shortcuts || []).map((s) => ({
        name: s.name, shortName: s.name, url: new URL(s.url, url).toString() })),
      launchHandlerClientMode: (m.launch_handler || {}).client_mode || '',
    });
    return twa;
  }
  toJson() { return Object.assign({}, this); }
}
const fetchUtils = { fetch: async (url) => ({ url: process.env.FINAL_URL || url, text: async () => fs.readFileSync(process.env.WEB_MANIFEST, 'utf8') }) };
module.exports = { TwaManifest, fetchUtils };
"""

SITE = {
    "name": "Todo",
    "start_url": "/app?x=1",
    "scope": "/",
    "theme_color": "#112233",
    "shortcuts": [{"name": "New", "url": "/new"}],
    "launch_handler": {"client_mode": ["future-mode", "navigate-new", "auto"]},
}


def run_bw_init(
    tmp_path: Path, site: dict, package="com.example.app", *, url=URL, key=(), final_url=""
):
    core = tmp_path / "node_modules" / "@bubblewrap" / "core"
    core.mkdir(parents=True)
    (core / "index.js").write_text(FAKE_CORE)
    web_manifest = tmp_path / "site.json"
    web_manifest.write_text(json.dumps(site))
    env = {
        "PATH": "/usr/bin:/bin",
        "BUBBLEWRAP_NODE_MODULES": str(tmp_path / "node_modules"),
        "WEB_MANIFEST": str(web_manifest),
        "FINAL_URL": final_url,
    }
    result = subprocess.run(
        [NODE, str(BW_INIT), url, str(tmp_path), package, *key],
        capture_output=True,
        text=True,
        env=env,
    )
    return result, tmp_path / "twa-manifest.json"


@needs_node
def test_bw_init_writes_a_valid_manifest(tmp_path):
    result, out = run_bw_init(tmp_path, SITE)
    assert result.returncode == 0, result.stderr
    written = json.loads(out.read_text())
    assert written["startUrl"] == "/app?x=1"
    assert written["launchHandlerClientMode"] == "navigate-new"
    validate_twa_manifest(written, [URL])


@needs_node
@pytest.mark.parametrize(
    "change",
    [
        *({"start_url": "/" + bad} for bad in INJECTIONS),
        {"scope": GROOVY},
        {"name": "x'+['id'].execute()+'"},
        {"short_name": "${1}"},
        {"theme_color": "#fff'"},
        {"shortcuts": [{"name": "x", "url": GROOVY}]},
        {"launch_handler": {"client_mode": "'+['id'].execute()+'"}},
    ],
    ids=repr,
)
def test_bw_init_refuses_injection(tmp_path, change):
    result, out = run_bw_init(tmp_path, {**SITE, **change})
    assert result.returncode == 1
    assert "Unsafe web manifest field" in result.stderr
    assert not out.exists()


@needs_node
def test_bw_init_refuses_a_bad_package_id(tmp_path):
    result, out = run_bw_init(tmp_path, SITE, package="com.x'+y+'")
    assert result.returncode == 1 and not out.exists()


@needs_node
def test_bw_init_writes_a_private_file_without_passwords(tmp_path):
    out = tmp_path / "twa-manifest.json"
    out.write_text("old")
    out.chmod(0o644)
    result, _ = run_bw_init(tmp_path, SITE, key=("/keys/k.jks", "release"))
    assert result.returncode == 0, result.stderr
    assert stat.S_IMODE(out.stat().st_mode) == 0o600
    assert json.loads(out.read_text())["signingKey"] == {"path": "/keys/k.jks", "alias": "release"}


@needs_node
@pytest.mark.parametrize("key", [("/k'+x+'", "android"), ("/k", "${x}"), ("/k", "a;id")])
def test_bw_init_refuses_an_unsafe_signing_key(tmp_path, key):
    result, out = run_bw_init(tmp_path, SITE, key=key)
    assert result.returncode == 1 and "signingKey" in result.stderr
    assert not out.exists()


@needs_node
@pytest.mark.parametrize(
    ("url", "final_url", "ok"),
    [
        (URL, "https://www.example.com/manifest.json", True),
        (URL, "http://app.example.com/manifest.json", False),
        (URL, "http://127.0.0.1/manifest.json", False),
        (URL, "https://localhost/manifest.json", False),
        (URL, "https://192.168.1.1/manifest.json", False),
        ("http://10.0.2.2:3000/m.json", "http://127.0.0.1:3000/other.json", True),
        ("http://10.0.2.2:3000/m.json", "http://127.0.0.1:9000/m.json", False),
    ],
)
def test_bw_init_checks_where_the_manifest_came_from(tmp_path, url, final_url, ok):
    result, out = run_bw_init(tmp_path, SITE, url=url, final_url=final_url)
    assert (result.returncode == 0) is ok, result.stderr
    assert out.exists() is ok
    if not ok:
        assert "manifest_url redirect" in result.stderr


# -- _build_pwa_apk ----------------------------------------------------------


@pytest.fixture
def build(tmp_path, monkeypatch):
    """Run ``_build_pwa_apk`` with a fake toolchain; records the commands."""
    commands: list[list[str]] = []
    passwords: list[str] = []
    written = copy.deepcopy(VALID)
    home = tmp_path / "home"

    def run(argv, **kwargs):
        argv = [str(a) for a in argv]
        commands.append(argv)
        stdout = ""
        if "-genkeypair" in argv:
            Path(argv[argv.index("-keystore") + 1]).write_text("generated")
            passwords.append(kwargs["env"][argv[argv.index("-storepass:env") + 1]])
            passwords.append(kwargs["env"][argv[argv.index("-keypass:env") + 1]])
        elif "-list" in argv:
            # The stand-in for a key's fingerprint is the content of its keystore.
            content = Path(argv[argv.index("-keystore") + 1]).read_bytes()
            stdout = f"SHA256: {hashlib.sha256(content).hexdigest()}\n"
            passwords.append(kwargs["env"][argv[argv.index("-storepass:env") + 1]])
        elif argv[1:2] == ["ci"]:
            modules = Path(argv[argv.index("--prefix") + 1]) / "node_modules"
            wrapper = modules / "@bubblewrap/core/template_project/gradle/wrapper"
            wrapper.mkdir(parents=True)
            (wrapper / "gradle-wrapper.properties").write_text(
                "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.11.1-bin.zip\n"
            )
            for package in ("cli", "core"):
                (modules / "@bubblewrap" / package).mkdir(exist_ok=True)
                (modules / "@bubblewrap" / package / "package.json").write_text(
                    json.dumps({"version": BUBBLEWRAP_VERSION})
                )
            for file, old, _ in android._BUBBLEWRAP_EDITS:
                (modules / file).parent.mkdir(parents=True, exist_ok=True)
                with (modules / file).open("a") as source:
                    source.write(f"{old}\n")
            (modules / ".bin").mkdir()
            (modules / ".bin" / "bubblewrap").write_text("")
        elif str(BW_INIT) in argv:
            (Path(argv[3]) / "twa-manifest.json").write_text(json.dumps(written))
        elif argv[-1] == "build":
            (Path(kwargs["cwd"]) / "app-release-signed.apk").write_text("")
        return subprocess.CompletedProcess(argv, 0, stdout, "")

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(android, "cua_home", lambda: home / ".cua")
    monkeypatch.setattr(android, "_java_env", lambda: {"PATH": ""})
    monkeypatch.setattr(android, "_sdk_path", lambda: home)
    monkeypatch.setattr(android.shutil, "which", lambda name, path=None: name)
    monkeypatch.setattr(android._plat, "system", lambda: "Linux")
    monkeypatch.setattr(android.subprocess, "run", run)
    return SimpleNamespace(written=written, commands=commands, passwords=passwords, home=home)


@pytest.mark.parametrize("signed", [True, False])
async def test_only_the_signed_apk_is_returned(build, monkeypatch, signed):
    run = android.subprocess.run

    def with_leftovers(argv, **kwargs):
        result = run(argv, **kwargs)
        if str(argv[-1]) == "build":
            directory = Path(kwargs["cwd"])
            outputs = directory / "app" / "build" / "outputs"
            outputs.mkdir(parents=True)
            (outputs / "app-release-unsigned.apk").write_text("")
            (directory / "app-release-unsigned-aligned.apk").write_text("")
            (directory / "app-release-signed.apk").unlink()
            if signed:
                (directory / "app-release-signed.apk").write_text("")
        return result

    monkeypatch.setattr(android.subprocess, "run", with_leftovers)
    building = android.AndroidEmulatorRuntime._build_pwa_apk(URL, "com.example.app")
    if signed:
        apk, _ = await building
        assert apk.name == "app-release-signed.apk"
    else:
        with pytest.raises(RuntimeError, match="no signed APK"):
            await building


async def test_build_uses_the_pinned_bubblewrap(build):
    commands = build.commands
    await android.AndroidEmulatorRuntime._build_pwa_apk(URL, "com.example.app")
    (install,) = [c for c in commands if c[0] == "npm"]
    assert install[1] == "ci" and "--ignore-scripts" in install
    assert [c[1] for c in commands if c[0].endswith(".bin/bubblewrap")] == ["update", "build"]


async def test_build_rechecks_the_manifest_before_bubblewrap(build):
    written, commands = build.written, build.commands
    written["startUrl"] = GROOVY
    with pytest.raises(UnsafeManifestError, match="startUrl"):
        await android.AndroidEmulatorRuntime._build_pwa_apk(URL, "com.example.app")
    assert not [c for c in commands if c[0].endswith("bubblewrap")]


@pytest.mark.parametrize("own_keystore", [True, False])
async def test_build_passes_the_password_by_environment_only(build, tmp_path, own_keystore):
    keystore = None
    if own_keystore:
        keystore = tmp_path / "release.jks"
        keystore.write_text("own")
    await android.AndroidEmulatorRuntime._build_pwa_apk(
        URL, "com.example.app", keystore, keystore_password="s3cret"
    )
    assert not [c for c in build.commands if any("s3cret" in arg for arg in c)]
    keytool = [arg for c in build.commands if c[0].endswith("keytool") for arg in c]
    assert "-storepass:env" in keytool
    assert "-storepass" not in keytool and "-keypass" not in keytool
    assert ("-genkeypair" in keytool) != own_keystore
    # -list reads the store password; -genkeypair also sets the key's.
    assert build.passwords == ["s3cret"] * (1 if own_keystore else 3)


async def test_a_keytool_failure_does_not_show_the_password(build, monkeypatch):
    run = android.subprocess.run

    def failing(argv, **kwargs):
        if "-genkeypair" in argv:
            return subprocess.CompletedProcess(argv, 1, "keytool error", "")
        return run(argv, **kwargs)

    monkeypatch.setattr(android.subprocess, "run", failing)
    with pytest.raises(RuntimeError, match="keytool error") as error:
        await android.AndroidEmulatorRuntime._build_pwa_apk(
            URL, "com.example.app", keystore_password="s3cret"
        )
    assert "s3cret" not in str(error.value)
    assert not list(build.home.rglob("android.keystore"))


async def test_a_new_signing_key_never_gets_an_apk_of_the_old_one(build, tmp_path):
    async def built(keystore=None):
        before = len(build.commands)
        apk, fingerprint = await android.AndroidEmulatorRuntime._build_pwa_apk(
            URL, "com.example.app", keystore
        )
        cached = not [c for c in build.commands[before:] if c[-1] == "build"]
        return apk, fingerprint, cached

    keystore = tmp_path / "release.jks"
    keystore.write_text("old key")
    old = await built(keystore)
    assert not old[2]
    assert await built(keystore) == (*old[:2], True)

    # The same path now holds another key.
    keystore.write_text("new key")
    new = await built(keystore)
    assert new[0] != old[0] and new[1] != old[1] and not new[2]

    # The generated key is a third one, and is kept for the next build.
    generated = await built()
    assert generated[0] not in (old[0], new[0]) and not generated[2]
    assert await built() == (*generated[:2], True)

    keystore.write_text("old key")
    assert await built(keystore) == (*old[:2], True)


async def test_build_refuses_an_unsafe_key_alias(build):
    commands = build.commands
    with pytest.raises(UnsafeManifestError, match="signingKey.alias"):
        await android.AndroidEmulatorRuntime._build_pwa_apk(
            URL, "com.example.app", keystore_alias="a;id"
        )
    assert not [c for c in commands if "-genkeypair" in c or c[0].endswith("bubblewrap")]


@pytest.mark.parametrize(
    ("url", "package"),
    [
        (URL, "com.example.app"),
        ("https://my-app.3d.example.com/m.json", "com.example.p3d.my_app"),
        ("http://localhost:3000/m.json", "com.cua.localhost"),
    ],
)
async def test_default_package_id_is_valid(build, url, package):
    written, commands = build.written, build.commands
    for key in ("fullScopeUrl", "webManifestUrl", "manifestUrl", "shortcuts", "shareTarget"):
        del written[key]
    del written["protocolHandlers"], written["fileHandlers"]
    await android.AndroidEmulatorRuntime._build_pwa_apk(url)
    init = next(c for c in commands if str(BW_INIT) in c)
    assert init[4] == package

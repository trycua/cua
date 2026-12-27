"""Website-controlled manifest values never reach Bubblewrap's Groovy templates."""

from __future__ import annotations

import copy
import json
import shutil
import subprocess
from pathlib import Path

import pytest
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
]


def with_value(path: tuple, value) -> dict:
    manifest = copy.deepcopy(VALID)
    node = manifest
    for key in path[:-1]:
        node = node[key]
    node[path[-1]] = value
    return manifest


BAD = [with_value(field, bad) for field in STRING_FIELDS for bad in INJECTIONS]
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
    ]
]
BAD.append({k: v for k, v in VALID.items() if k != "startUrl"})


def test_python_accepts_a_valid_manifest():
    validate_twa_manifest(VALID, [URL])
    validate_twa_manifest(with_value(("shortcuts", 0, "url"), "/new"), [URL])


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
        [NODE, "-e", script], input=json.dumps([VALID, *BAD]), capture_output=True, text=True
    )
    assert out.returncode == 0, out.stderr
    assert json.loads(out.stdout) == [True] + [False] * len(BAD)


def test_local_development_server_is_allowed():
    url = "http://10.0.2.2:3000/manifest.json"
    validate_manifest_url(url)
    manifest = with_value(("host",), "10.0.2.2:3000")
    manifest.update(webManifestUrl="http://127.0.0.1:3000/manifest.json", manifestUrl=url)
    for key in ("fullScopeUrl", "shortcuts", "shareTarget", "protocolHandlers", "fileHandlers"):
        del manifest[key]
    validate_twa_manifest(manifest, [url, "http://127.0.0.1:3000/manifest.json"])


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
const fetchUtils = { fetch: async () => ({ text: async () => fs.readFileSync(process.env.WEB_MANIFEST, 'utf8') }) };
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


def run_bw_init(tmp_path: Path, site: dict, package="com.example.app"):
    core = tmp_path / "node_modules" / "@bubblewrap" / "core"
    core.mkdir(parents=True)
    (core / "index.js").write_text(FAKE_CORE)
    web_manifest = tmp_path / "site.json"
    web_manifest.write_text(json.dumps(site))
    env = {
        "PATH": "/usr/bin:/bin",
        "BUBBLEWRAP_NODE_MODULES": str(tmp_path / "node_modules"),
        "WEB_MANIFEST": str(web_manifest),
    }
    result = subprocess.run(
        [NODE, str(BW_INIT), URL, str(tmp_path), package], capture_output=True, text=True, env=env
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


# -- _build_pwa_apk ----------------------------------------------------------


@pytest.fixture
def build(tmp_path, monkeypatch):
    """Run ``_build_pwa_apk`` with a fake toolchain; records the commands."""
    commands: list[list[str]] = []
    written = copy.deepcopy(VALID)
    home = tmp_path / "home"

    def run(argv, **kwargs):
        argv = [str(a) for a in argv]
        commands.append(argv)
        stdout = ""
        if "-list" in argv:
            stdout = "SHA256: AA:BB\n"
        elif argv[1:2] == ["install"]:
            modules = Path(argv[argv.index("--prefix") + 1]) / "node_modules"
            for package in ("cli", "core"):
                (modules / "@bubblewrap" / package).mkdir(parents=True)
                (modules / "@bubblewrap" / package / "package.json").write_text(
                    json.dumps({"version": BUBBLEWRAP_VERSION})
                )
            (modules / ".bin").mkdir()
            (modules / ".bin" / "bubblewrap").write_text("")
        elif str(BW_INIT) in argv:
            (Path(argv[3]) / "twa-manifest.json").write_text(json.dumps(written))
        elif argv[-1] == "build":
            (Path(kwargs["cwd"]) / "app.apk").write_text("")
        return subprocess.CompletedProcess(argv, 0, stdout, "")

    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(android, "cua_home", lambda: home / ".cua")
    monkeypatch.setattr(android, "_java_env", lambda: {"PATH": ""})
    monkeypatch.setattr(android, "_sdk_path", lambda: home)
    monkeypatch.setattr(android.shutil, "which", lambda name, path=None: name)
    monkeypatch.setattr(android._plat, "system", lambda: "Linux")
    monkeypatch.setattr(android.subprocess, "run", run)
    return written, commands


async def test_build_uses_the_pinned_bubblewrap(build):
    _, commands = build
    await android.AndroidEmulatorRuntime._build_pwa_apk(URL, "com.example.app")
    install = next(c for c in commands if "install" in c)
    assert install[-2:] == ["@bubblewrap/cli@1.28.1", "@bubblewrap/core@1.28.1"]
    assert "-g" not in install
    assert [c[1] for c in commands if c[0].endswith(".bin/bubblewrap")] == ["update", "build"]


async def test_build_rechecks_the_manifest_before_bubblewrap(build):
    written, commands = build
    written["startUrl"] = GROOVY
    with pytest.raises(UnsafeManifestError, match="startUrl"):
        await android.AndroidEmulatorRuntime._build_pwa_apk(URL, "com.example.app")
    assert not [c for c in commands if c[0].endswith("bubblewrap")]


@pytest.mark.parametrize(
    ("url", "package"),
    [
        (URL, "com.example.app"),
        ("https://my-app.3d.example.com/m.json", "com.example.p3d.my_app"),
        ("http://localhost:3000/m.json", "com.cua.localhost"),
    ],
)
async def test_default_package_id_is_valid(build, url, package):
    written, commands = build
    for key in ("fullScopeUrl", "webManifestUrl", "manifestUrl", "shortcuts", "shareTarget"):
        del written[key]
    del written["protocolHandlers"], written["fileHandlers"]
    await android.AndroidEmulatorRuntime._build_pwa_apk(url)
    init = next(c for c in commands if str(BW_INIT) in c)
    assert init[4] == package

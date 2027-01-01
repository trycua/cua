"""Environment variables and package specs reach a guest exactly as they are, and
nothing in them is run.

The POSIX commands run for real, on a copy of the paths they write, with only the
privileged commands and the package managers replaced by stubs.
"""

from __future__ import annotations

import asyncio
import base64
import os
import plistlib
import re
import shlex
import shutil
import stat
import subprocess
import sys
from pathlib import Path

import pytest
from cua_sandbox import _guest_commands as commands
from cua_sandbox.builder import build
from cua_sandbox.builder.executor import LayerExecutor
from cua_sandbox.image import Image
from cua_sandbox.runtime import lume
from cua_sandbox.runtime.base import RuntimeInfo

posix = pytest.mark.skipif(
    os.name != "posix" or not shutil.which("bash"), reason="runs the POSIX guest scripts"
)

VALUES = {
    "PLAIN": "hello",
    "EMPTY": "",
    "SPACES": "  two words  ",
    "SINGLE": "it's",
    "DOUBLE": 'say "hi"',
    "DOLLAR": "$(touch PWNED) $HOME ${HOME}",
    "TICKS": "`touch PWNED`",
    "SEMI": "a; touch PWNED & b | c > PWNED",
    "BREAKOUT": "'; touch PWNED; '",
    "LINES": "one\ntouch PWNED\nthree\n",
    "BACKSLASH": "C:\\new\\table\\",
    "HASH": "a#b",
    "PERCENT": "100%s%n",
    "EQUALS": "a=b",
    "UNICODE": "caf\u00e9",
}

BAD_NAMES = ["", "1A", "A-B", "A B", "A=B", "A\n", "A\nB", "A\0", "A;id", "$(id)", "\u00c9"]


class Recorder(LayerExecutor):
    """Records what would reach the guest."""

    def __init__(self, os_type: str = "linux"):
        super().__init__(object(), os_type=os_type)
        self.commands: list[str] = []
        self.files: dict[str, tuple[bytes, int | None]] = {}

    async def run_command(self, command, timeout=None):
        self.commands.append(command)
        return {"success": True, "return_code": 0}

    async def write_file(self, path, content_b64, timeout=None, *, permissions=None):
        self.files[path] = (base64.b64decode(content_b64), permissions)
        return {"success": True, "return_code": 0}


class Guest(Recorder):
    """Runs the commands on this machine, with ``/etc`` and ``/tmp`` moved into
    ``root``. Its macOS ``sudo -S`` reads the password from standard input."""

    def __init__(self, root: Path, os_type: str = "linux"):
        super().__init__(os_type)
        self.root = root
        self.bin, self.etc, self.tmp = root / "bin", root / "etc", root / "tmp"
        for directory in (self.bin, self.etc, self.tmp, root / "home"):
            directory.mkdir()
        self.env_file = self.etc / "profile.d/cua-env.sh"
        self.environment = self.etc / "environment"
        self.stub("sudo", '[ "$1" = -S ] && { shift; read -r password; }\nexec env "$@"')
        self.stub("chown", f'echo "$*" >>{shlex.quote(str(root / "chown"))}')
        for name in ("apt-get", "brew", "pip", "pip3", "uv", "adb", "pm", "winget", "choco"):
            self.stub(name, f'printf "%s\\0" {name} "$@" END >>{shlex.quote(str(root / "calls"))}')

    def stub(self, name: str, body: str) -> None:
        (self.bin / name).write_text(f"#!/bin/sh\n{body}\n")
        (self.bin / name).chmod(0o755)

    def _moved(self, text: str) -> str:
        return text.replace("/etc/", f"{self.etc}/").replace("/tmp/.cua", f"{self.tmp}/.cua")

    def sh(self, script: str, shell: str = "sh") -> subprocess.CompletedProcess:
        return subprocess.run(
            [shell, "-c", self._moved(script)],
            capture_output=True,
            text=True,
            cwd=self.root,
            stdin=subprocess.DEVNULL,
            env={"PATH": f"{self.bin}:/usr/bin:/bin", "HOME": str(self.root / "home")},
        )

    async def run_command(self, command, timeout=None):
        await super().run_command(command, timeout)
        done = self.sh(command)
        return {
            "success": done.returncode == 0,
            "return_code": done.returncode,
            "stdout": done.stdout,
            "stderr": done.stderr,
        }

    async def write_file(self, path, content_b64, timeout=None, *, permissions=None):
        await super().write_file(path, content_b64, timeout, permissions=permissions)
        moved = Path(self._moved(path))
        moved.write_bytes(base64.b64decode(content_b64))
        moved.chmod(permissions or 0o644)
        return {"success": True, "return_code": 0}

    def variables(self, names, shell: str = "sh") -> dict[str, str]:
        """What a script that sources cua-env.sh sees."""
        show = " ".join(f'"${{{name}-unset}}"' for name in names)
        done = self.sh(f". /etc/profile.d/cua-env.sh; printf '%s\\0' {show}", shell)
        assert done.returncode == 0, done.stderr
        return dict(zip(names, done.stdout.split("\0")[:-1], strict=True))

    def calls(self) -> list[list[str]]:
        log = self.root / "calls"
        found = log.read_text().split("\0END\0")[:-1] if log.exists() else []
        return [call.split("\0") for call in found]

    def assert_nothing_ran(self) -> None:
        names = {p.name for p in self.root.iterdir()}
        assert names <= {"bin", "etc", "tmp", "home", "chown", "calls"}
        assert list((self.root / "home").iterdir()) == []
        assert list(self.tmp.iterdir()) == []


def _powershell(command: str) -> str:
    prefix = "powershell -NoProfile -NonInteractive -EncodedCommand "
    assert command.startswith(prefix)
    encoded = command.removeprefix(prefix)
    # Neither cmd.exe nor a POSIX shell gives any of this a meaning.
    assert re.fullmatch(r"[A-Za-z0-9+/=]+", encoded)
    return base64.b64decode(encoded).decode("utf-16-le")


# -- names and values ----------------------------------------------------------


@pytest.mark.parametrize("name", BAD_NAMES)
@pytest.mark.parametrize("os_type", ["linux", "macos", "windows"])
async def test_an_unsafe_name_is_refused_before_anything_is_written(name, os_type):
    guest = Recorder(os_type)
    layer = {"type": "env", "variables": {"GOOD": "1", name: "hunter2"}}
    with pytest.raises(ValueError, match="Unsafe env var name") as error:
        await guest.execute_layer(layer)
    assert "hunter2" not in str(error.value)
    image = Image(os_type=os_type, distro="x", version="1").env(**{"GOOD": "1", name: "hunter2"})
    with pytest.raises(ValueError, match="Unsafe env var name"):
        await build._apply_env(guest, image)
    with pytest.raises(ValueError, match="Unsafe env var name"):
        image.to_cloud_init()
    assert guest.commands == [] and guest.files == {}


@pytest.mark.parametrize("value, error", [("secret\0x", ValueError), (8080, TypeError)])
def test_a_value_no_shell_can_hold_is_refused_without_showing_it(value, error):
    with pytest.raises(error, match="env var A") as raised:
        commands.check_env([("A", value)])
    assert "secret" not in str(raised.value) and "8080" not in str(raised.value)


# -- Linux and macOS -----------------------------------------------------------


@posix
@pytest.mark.parametrize("os_type", ["linux", "macos"])
async def test_image_variables_are_written_exactly(tmp_path, os_type):
    guest = Guest(tmp_path, os_type)
    image = Image(os_type=os_type, distro="x", version="1")
    await build._apply_env(guest, image.env(STALE="1"))
    await build._apply_env(guest, image.env(**VALUES))
    for shell in ("sh", "bash"):
        assert guest.variables([*VALUES, "STALE"], shell) == {**VALUES, "STALE": "unset"}
    assert guest.env_file.read_text().startswith("#!/bin/sh\n")
    assert list(guest.env_file.parent.iterdir()) == [guest.env_file]
    assert not guest.environment.exists()
    guest.assert_nothing_ran()


@posix
@pytest.mark.parametrize("os_type", ["linux", "macos"])
async def test_env_layers_add_to_the_image_variables(tmp_path, os_type):
    guest = Guest(tmp_path, os_type)
    await build._apply_env(guest, Image(os_type=os_type, distro="x", version="1").env(A="1", B="1"))
    await guest.execute_layers(
        [
            {"type": "env", "variables": {"B": "2", **VALUES}},
            {"type": "env", "variables": {"C": "3"}},
            {"type": "env", "variables": {}},
        ]
    )
    expected = {"A": "1", "B": "2", "C": "3", **VALUES}
    assert guest.variables(expected) == expected
    guest.assert_nothing_ran()


@posix
@pytest.mark.parametrize("os_type", ["linux", "macos"])
async def test_a_run_layer_sees_the_variables_of_an_env_layer(tmp_path, os_type):
    guest = Guest(tmp_path, os_type)
    await guest.execute_layers(
        [
            {"type": "env", "variables": {"A": "it's $HOME"}},
            {"type": "run", "command": 'printf %s "$A" > calls'},
        ]
    )
    assert (tmp_path / "calls").read_text() == "it's $HOME"


@posix
async def test_env_layers_add_what_fits_to_etc_environment(tmp_path, caplog):
    guest = Guest(tmp_path)
    guest.environment.write_text("PATH=/bin")  # no final newline
    await guest.execute_layer({"type": "env", "variables": VALUES})
    lines = guest.environment.read_text().split("\n")
    assert lines[0] == "PATH=/bin" and lines[-1] == ""
    skipped = {"SPACES", "LINES", "BACKSLASH", "HASH"}
    assert lines[1:-1] == [f"{k}={v}" for k, v in VALUES.items() if k not in skipped | {"BREAKOUT"}]
    for name in skipped:
        assert f"value of {name};" in caplog.text
        assert VALUES[name] not in caplog.text


@posix
async def test_the_macos_env_file_does_not_need_etc_environment(tmp_path):
    """macOS does not read /etc/environment."""
    guest = Guest(tmp_path, "macos")
    await guest.execute_layer({"type": "env", "variables": {"A": "1"}})
    assert not guest.environment.exists()
    assert "lume" not in guest.env_file.read_text()


@posix
@pytest.mark.parametrize("os_type", ["linux", "macos"])
async def test_the_env_file_is_private(tmp_path, os_type):
    guest = Guest(tmp_path, os_type)
    await guest.execute_layer({"type": "env", "variables": {"TOKEN": "hunter2"}})
    ((path, (_, uploaded_mode)),) = guest.files.items()
    assert re.fullmatch(r"/tmp/\.cua-env-[0-9a-f]{32}", path) and uploaded_mode == 0o600
    assert not any("hunter2" in command for command in guest.commands)
    assert stat.S_IMODE(guest.env_file.stat().st_mode) == 0o640
    assert (tmp_path / "chown").read_text().startswith(f"0:{os.getgid()} ")
    # Every login shell has to be able to list the directory.
    assert stat.S_IMODE(guest.env_file.parent.stat().st_mode) == 0o755


@posix
async def test_a_failed_write_is_an_error_and_leaves_no_values(tmp_path):
    guest = Guest(tmp_path)
    (guest.etc / "profile.d").mkdir()
    guest.env_file.write_text("export A=old\n")
    guest.stub("chown", "echo denied >&2; exit 1")
    with pytest.raises(RuntimeError, match="Setting the environment variables.*denied") as error:
        await build._apply_env(guest, Image.linux().env(A="hunter2"))
    assert "hunter2" not in str(error.value)
    assert guest.env_file.read_text() == "export A=old\n"
    assert list(guest.env_file.parent.iterdir()) == [guest.env_file]
    assert list(guest.tmp.iterdir()) == []


async def test_a_failed_upload_is_an_error():
    class Refused(Recorder):
        async def write_file(self, *args, **kwargs):
            return {"success": False, "return_code": 1, "error": "disk full"}

    guest = Refused()
    with pytest.raises(RuntimeError, match="disk full"):
        await build._apply_env(guest, Image.linux().env(A="1"))
    assert guest.commands == []


async def test_permissions_reach_the_upload():
    seen = []

    class Client:
        async def upload(self, path, data, options):
            seen.append((path, data, options and options.permissions))

    guest = LayerExecutor(Client())
    content = base64.b64encode(b"x").decode()
    assert (await guest.write_file("/a", content))["success"]
    assert (await guest.write_file("/b", content, permissions=0o600))["success"]
    assert seen == [("/a", b"x", None), ("/b", b"x", 0o600)]


# -- the launch agent of a Lume VM ---------------------------------------------


@pytest.mark.skipif(sys.platform != "darwin", reason="needs PlistBuddy")
@pytest.mark.parametrize("existing", [{"EnvironmentVariables": {"PLAIN": "old", "KEEP": "1"}}, {}])
async def test_the_launch_agent_gets_the_exact_values(tmp_path, existing):
    guest = Guest(tmp_path, "macos")
    agents = tmp_path / "home/Library/LaunchAgents"
    agents.mkdir(parents=True)
    plist = agents / f"{lume.SPACESD_LAUNCH_AGENT}.plist"
    plist.write_bytes(plistlib.dumps({"Label": "x", **existing}))
    await lume._set_agent_env(guest, VALUES.items())
    kept = {"KEEP": "1"} if existing else {}
    assert plistlib.loads(plist.read_bytes()) == {
        "Label": "x",
        "EnvironmentVariables": {**kept, **VALUES},
    }
    assert stat.S_IMODE(plist.stat().st_mode) == 0o600
    assert [mode for _, mode in guest.files.values()] == [0o600]
    assert not any("PWNED" in command for command in guest.commands)
    assert list(guest.tmp.iterdir()) == []


@posix
async def test_a_missing_launch_agent_is_an_error(tmp_path):
    guest = Guest(tmp_path, "macos")
    with pytest.raises(RuntimeError, match="no launch agent"):
        await lume._set_agent_env(guest, [("A", "1")])
    guest.assert_nothing_ran()


@pytest.mark.parametrize("os_type", ["linux", "macos"])
async def test_lume_uses_the_shared_writer(monkeypatch, os_type):
    guest, reloads = Recorder(os_type), []

    async def for_sandbox(handle, **_):
        return guest

    async def subprocess_exec(*args, **_):
        reloads.append(args)

        class Process:
            async def wait(self):
                return 0

        return Process()

    monkeypatch.setattr(LayerExecutor, "for_sandbox", for_sandbox)
    monkeypatch.setattr(lume.asyncio, "create_subprocess_exec", subprocess_exec)
    image = Image(os_type=os_type, distro="x", version="1").env(A="it's")
    info = RuntimeInfo(host="localhost", api_port=1, name="vm")
    info.native = object()
    await lume.LumeRuntime()._apply_layers(info, image)
    uploads = [content for content, _ in guest.files.values()]
    assert uploads[0] == b"export A='it'\"'\"'s'\n"
    if os_type == "macos":
        assert plistlib.loads(uploads[1]) == {"A": "it's"}
    assert len(uploads) == len(guest.commands) == (2 if os_type == "macos" else 1)
    assert len(reloads) == (1 if os_type == "macos" else 0)


# -- Windows -------------------------------------------------------------------


@pytest.mark.parametrize("layer, scope", [(True, "User"), (False, "Machine")])
async def test_windows_variables_are_literal(layer, scope):
    values = {**VALUES, "CMD": '%PATH% ^& "x" | y', "QUOTES": "a'b\u2018c\u2019d\u201ae\u201bf"}
    guest = Recorder("windows")
    if layer:
        await guest.execute_layer({"type": "env", "variables": values})
    else:
        await build._apply_env(guest, Image.windows().env(**values))
    assert len(guest.commands) == len(values)
    for command, (name, value) in zip(guest.commands, values.items(), strict=True):
        found = re.search(
            rf"SetEnvironmentVariable\('{name}', '(.*)', '{scope}'\) \}} catch",
            _powershell(command),
            re.DOTALL,
        )
        literal = found[1]
        # Only doubled quotes, so the string ends where it should.
        assert not re.sub("(['\u2018-\u201b])\\1", "", literal).count("'")
        assert re.sub("(['\u2018-\u201b])\\1", r"\1", literal) == value


async def test_a_windows_value_that_is_too_long_changes_nothing():
    guest = Recorder("windows")
    with pytest.raises(ValueError, match="too long") as error:
        await guest.execute_layer({"type": "env", "variables": {"A": "1", "B": "x" * 4000}})
    assert "xxx" not in str(error.value) and guest.commands == []


# -- packages ------------------------------------------------------------------

MANAGERS = ["apt", "brew", "uv", "pip", "choco", "winget"]
PYTHON_SPECS = [
    "numpy>=2,<3",
    "numpy<=2",
    "numpy!=1.0",
    "pkg==1.2.3",
    "pkg[extra]>=1.0",
    'tomli>=2; python_version < "3.11"',
    "pkg @ https://example.test/pkg.whl?a=1&b=2#sha256=00",
    "it's",
]
SPECS = {
    "apt": ["curl", "g++", "pkg=1.2-3", "libc6:arm64", "pkg/noble", "pkg=1:2.0~rc1+b1"],
    "brew": ["wget", "org/tap/pkg", "python@3.12"],
    "choco": ["nodejs", "notepadplusplus.install"],
    "winget": ["Microsoft.VisualStudioCode", "Notepad++.Notepad++"],
    "uv": PYTHON_SPECS,
    "pip": PYTHON_SPECS,
}
#: No spaces, so every manager gets them as a (wrong) package name.
HOSTILE = ["x;id>PWNED", "$(id>PWNED)", "`id>PWNED`", "x&&id>PWNED", "x|id", "x'y", 'x"y', "%PATH%"]


def _layer(manager: str, packages: list[str]) -> dict:
    return {"type": f"{manager}_install", "packages": packages}


@posix
@pytest.mark.parametrize("os_type", ["linux", "macos"])
@pytest.mark.parametrize("manager", ["apt", "brew", "uv", "pip"])
async def test_posix_package_specs_are_single_arguments(tmp_path, manager, os_type):
    guest = Guest(tmp_path, os_type)
    specs = SPECS[manager] + HOSTILE
    await guest.execute_layers([_layer(manager, specs)])
    before = {
        "apt": ["apt-get", "install", "-y"],
        "brew": ["brew", "install"],
        "uv": ["uv", "pip", "install", "--system", "--break-system-packages"],
        "pip": ["pip3", "install", "--break-system-packages"],
    }
    assert guest.calls()[-1] == before[manager] + specs
    guest.assert_nothing_ran()


@pytest.mark.parametrize("manager", ["choco", "winget", "uv", "pip"])
async def test_windows_package_specs_are_single_arguments(manager):
    guest = Recorder("windows")
    specs = SPECS[manager] + HOSTILE
    await guest.execute_layers([_layer(manager, specs)])
    (command,) = guest.commands
    script = _powershell(command)
    for spec in specs:
        # Windows PowerShell needs the double quotes escaped for the program.
        assert "'" + spec.replace('"', '\\"').replace("'", "''") + "'" in script
    # Outside the literals there is nothing of a spec.
    rest = re.sub(r"'(?:[^']|'')*'", "''", script)
    assert not re.search(r"PWNED|PATH|python_version|[`|&]{2}", rest)
    assert script.count("exit $LASTEXITCODE") == (len(specs) if manager == "winget" else 1)
    if manager == "uv":
        assert "'--directory' (Join-Path $env:USERPROFILE 'cua-server') 'numpy" in script


@pytest.mark.parametrize(
    "argument, passed",
    [("plain", "'plain'"), ('a"b', "'a\\\"b'"), ('a\\"b', "'a\\\\\\\"b'"), ("a\\b", "'a\\b'")],
)
def test_double_quotes_are_escaped_for_the_program(argument, passed):
    assert f"& 'x' {passed};" in _powershell(commands.powershell_run(["x", argument]))


BAD_SPECS = ["", " ", "a\nb", "a\rb", "a\0b", "a\x1bb", "-y", "--pre", " --pre", "-o=X=y"]


@pytest.mark.parametrize("manager", MANAGERS)
@pytest.mark.parametrize("spec", BAD_SPECS)
async def test_bad_package_specs_are_refused(manager, spec):
    guest = Recorder("windows" if manager in ("choco", "winget") else "linux")
    layer = _layer(manager, ["good", spec])
    with pytest.raises(ValueError, match=f"Invalid {manager} package"):
        await guest.execute_layer(layer)
    assert guest.commands == []
    with pytest.raises(ValueError, match=f"Invalid {manager} package"):
        Image.linux()._add_layer(layer).to_cloud_init()


@pytest.mark.parametrize("manager", ["apt", "brew", "choco", "winget"])
def test_two_packages_in_one_spec_are_refused(manager):
    with pytest.raises(ValueError, match="its own argument"):
        commands.check_packages(manager, ["curl git"])


def test_an_apt_spec_cannot_remove_a_package():
    with pytest.raises(ValueError, match="remove"):
        commands.check_packages("apt", ["sudo-"])


# -- cloud-init ----------------------------------------------------------------


@posix
def test_cloud_init_exports_the_exact_values(tmp_path):
    show = " ".join(f'"${name}"' for name in VALUES)
    script = Image.linux().env(**VALUES).run(f"printf '%s\\0' {show}").to_cloud_init()
    guest = Guest(tmp_path)
    done = guest.sh(script, "bash")
    assert done.returncode == 0, done.stderr
    assert done.stdout.split("\0")[:-1] == list(VALUES.values())
    guest.assert_nothing_ran()


@posix
@pytest.mark.parametrize("manager", [*MANAGERS, "apk"])
def test_cloud_init_package_specs_are_single_arguments(tmp_path, manager):
    specs = SPECS.get(manager, ["my app.apk"]) + HOSTILE
    guest = Guest(tmp_path)
    image = Image.linux()._add_layer(_layer(manager, specs))
    done = guest.sh(image.to_cloud_init(), "bash")
    assert done.returncode == 0, done.stderr
    calls = [call for call in guest.calls() if call != ["apt-get", "update"]]
    if manager in ("winget", "apk"):
        assert [call[-1] for call in calls] == specs
    else:
        (call,) = calls
        assert call[-len(specs) :] == specs
    guest.assert_nothing_ran()


@posix
async def test_the_name_of_an_apk_is_quoted(tmp_path):
    apk = tmp_path / "x;id>PWNED;.apk"
    apk.write_bytes(b"apk")
    guest = Recorder("android")
    await guest.execute_layer(_layer("apk", [str(apk)]))
    (command,) = guest.commands
    assert shlex.split(command) == ["pm", "install", "-r", f"/data/local/tmp/{apk.name}"]


# -- copied files --------------------------------------------------------------


@pytest.fixture
def source(tmp_path_factory):
    path = tmp_path_factory.mktemp("source") / "it's a file.json"
    path.write_text("content")
    return path


def _copy(guest, source, dst):
    return asyncio.run(guest.execute_layer({"type": "copy", "src": str(source), "dst": dst}))


@posix
@pytest.mark.parametrize("os_type", ["linux", "macos"])
@pytest.mark.parametrize("dst", ["/etc/app/", "/etc/there", "/etc/there/"])
def test_a_file_copied_to_a_directory_keeps_its_name(tmp_path, source, os_type, dst):
    guest = Guest(tmp_path, os_type)
    (guest.etc / "there").mkdir()
    assert _copy(guest, source, dst)["success"]
    copied = guest.etc / dst.split("/")[2] / source.name
    assert copied.read_text() == "content"
    assert list(copied.parent.iterdir()) == [copied]
    assert list(guest.tmp.iterdir()) == []


@posix
def test_a_copy_replaces_the_file_it_names(tmp_path, source):
    guest = Guest(tmp_path)
    for dst in ("/etc/new/deep/config", "/etc/new/deep/config"):
        assert _copy(guest, source, dst)["success"]
    assert (guest.etc / "new/deep/config").read_text() == "content"
    uploads = list(guest.files)
    assert len(uploads) == 2  # nobody in the guest can guess, and claim, the next one


@posix
def test_a_copy_that_cannot_make_its_directory_says_so(tmp_path, source):
    guest = Guest(tmp_path)
    (guest.etc / "file").write_text("")
    result = _copy(guest, source, "/etc/file/config")
    assert not result["success"]
    assert "mkdir" in result["stderr"]
    assert list(guest.tmp.iterdir()) == []


def test_a_file_copied_to_a_windows_directory_keeps_its_name(source):
    guest = Recorder("windows")
    assert _copy(guest, source, "C:\\app\\")["success"]
    assert list(guest.files) == ["C:\\app\\" + source.name]


def _powershell(command: str) -> str:
    return base64.b64decode(command.split()[-1]).decode("utf-16-le")


@pytest.mark.parametrize(
    "dst, directory",
    [
        ("C:\\app\\config.json", "C:\\app"),
        ("C:\\app/sub/config.json", "C:\\app/sub"),
        ('C:\\a" & calc & "%TEMP%\\x', 'C:\\a" & calc & "%TEMP%'),
        ("config.json", None),
    ],
)
def test_a_windows_copy_makes_only_the_directory_of_its_file(source, dst, directory):
    guest = Recorder("windows")
    assert _copy(guest, source, dst)["success"]
    assert list(guest.files) == [dst]
    if directory is None:
        assert guest.commands == []
    else:
        [command] = guest.commands
        assert f"CreateDirectory('{directory}')" in _powershell(command)


def test_a_windows_copy_that_cannot_make_its_directory_says_so(source):
    class Full(Recorder):
        async def run_command(self, command, timeout=None):
            return {"success": False, "return_code": 1, "stderr": "disk full"}

    guest = Full("windows")
    result = _copy(guest, source, "C:\\app\\config.json")
    assert not result["success"] and result["stderr"] == "disk full"
    assert guest.files == {}

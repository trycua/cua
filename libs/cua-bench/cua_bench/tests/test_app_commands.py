"""App helpers pass their arguments as data, never as shell or AppleScript code."""

import base64
import json
import os
import re
import shlex
import subprocess
import sys
from pathlib import Path

import pytest
from cua_bench.apps import _applescript, _shell, adobe_photoshop, get_app
from cua_bench.apps.registry import BoundApp

pytestmark = pytest.mark.asyncio

HOSTILE = 'it\'s; touch pwned; $(touch pwned) `touch pwned` "x" \\ end'


class Session:
    def __init__(self, os_type="linux", stdout="", exit_code=0):
        self.os_type, self.commands = os_type, []
        self.result = {
            "stdout": stdout,
            "stderr": "",
            "return_code": 0,  # what non-strict sessions report for a failure too
            "exit_code": exit_code,
        }

    async def run_command(self, command, *, check=True, timeout=None):
        self.commands.append(command)
        return self.result


@pytest.fixture(autouse=True)
def no_sleep(monkeypatch):
    async def sleep(seconds):
        return None

    monkeypatch.setattr("asyncio.sleep", sleep)


@pytest.fixture
def argv_of(tmp_path):
    """Run a command with stub programs, and return what each was started with."""
    if os.name == "nt":
        pytest.skip("needs sh")
    home, tools, log = tmp_path / "home", tmp_path / "bin", tmp_path / "log"
    (home / "Desktop").mkdir(parents=True)
    tools.mkdir()
    stub = (
        f"#!{sys.executable}\nimport json, os, sys\n"
        f"with open({str(log)!r}, 'a') as f:\n"
        "    f.write(json.dumps([os.environ.get('WINEPREFIX'), *sys.argv[1:]]) + '\\n')\n"
    )
    names = ["openshot-qt", "unity-editor", "wine64", "open", "kicad-cli"]
    for path in [*(tools / name for name in names), home / "Desktop" / "Godot"]:
        path.write_text(stub)
        path.chmod(0o755)
    env = {"HOME": str(home), "PATH": f"{tools}:{os.environ['PATH']}"}

    def run(command):
        log.write_text("")
        # wait: launchers put the app in the background
        subprocess.run(["sh", "-c", f"{command}\nwait"], env=env, cwd=tmp_path, check=True)
        assert not list(tmp_path.rglob("pwned")), command
        return [json.loads(line) for line in log.read_text().splitlines()]

    run.home = home
    return run


async def launched(name, os_type="linux", **kwargs):
    session = Session(os_type)
    method = getattr(BoundApp(get_app(name), session), f"launch_{os_type}")
    await method(**kwargs)
    return session.commands[-1]


async def test_posix_path_keeps_only_a_leading_tilde():
    assert _shell.posix_path("~/my project") == "~/'my project'"
    assert _shell.posix_path("~") == "~"
    assert _shell.posix_path("~/") == "~/"
    assert _shell.posix_path("") == "''"
    assert _shell.posix_path("a ~/b") == "'a ~/b'"


async def test_launchers_pass_one_literal_argument(argv_of):
    home = argv_of.home
    assert argv_of(await launched("openshot", project_path=HOSTILE)) == [[None, HOSTILE]]
    assert argv_of(await launched("godot", project_path="~/my game", scene=HOSTILE)) == [
        [None, "--editor", "--path", f"{home}/my game", HOSTILE]
    ]
    assert argv_of(await launched("unity", project_path=HOSTILE, execute_method=HOSTILE)) == [
        [None, "-projectPath", HOSTILE, "-executeMethod", HOSTILE]
    ]
    for app in ("kicad", "unity"):
        ((_, *args),) = argv_of(await launched(app, "macos", project_path=HOSTILE))
        assert args[-1] == HOSTILE


async def test_kicad_launch_script_survives_the_shell(argv_of):
    command = await launched("kicad", project_path=HOSTILE)
    interpreter, flag, script = shlex.split(command)
    assert (interpreter, flag) == ("python3", "-c")
    compile(script, "launch", "exec")
    assert repr(HOSTILE) in script
    # The shell hands over exactly that script.
    echoed = subprocess.run(
        ["sh", "-c", command.replace("python3 -c", "printf %s", 1)], capture_output=True, text=True
    )
    assert echoed.stdout == script


async def test_kicad_netlist_paths_are_literal(argv_of):
    session = Session(stdout="EXPORTED\n")
    kicad = BoundApp(get_app("kicad"), session)
    await kicad.export_netlist(schematic_path=HOSTILE, output_path="~/out put.cir")
    (argv_of.home / "out put.cir").touch()
    output = f"{argv_of.home}/out put.cir"
    assert argv_of(session.commands[0]) == [
        [None, "sch", "export", "netlist", "--format", "spice", "-o", output, HOSTILE]
    ]
    await kicad.read_netlist(netlist_path=HOSTILE)
    assert shlex.split(session.commands[-1]) == ["cat", HOSTILE]


async def test_kicad_export_ignores_a_file_that_was_already_there(tmp_path):
    if os.name == "nt":
        pytest.skip("needs sh")
    tool, output = tmp_path / "kicad-cli", tmp_path / "out.cir"
    env = {"PATH": f"{tmp_path}:{os.environ['PATH']}"}

    class Local(Session):
        async def run_command(self, command, *, check=True, timeout=None):
            done = subprocess.run(["sh", "-c", command], env=env, capture_output=True, text=True)
            return {"stdout": done.stdout, "stderr": done.stderr, "exit_code": done.returncode}

    def export():
        kicad = BoundApp(get_app("kicad"), Local())
        return kicad.export_netlist(schematic_path="a.kicad_sch", output_path=str(output))

    output.write_text("planted")
    tool.write_text("#!/bin/sh\necho 'Failed to load schematic' >&2\nexit 3\n")
    tool.chmod(0o755)
    with pytest.raises(RuntimeError, match="Failed to load schematic"):
        await export()
    tool.write_text("#!/bin/sh\nexit 0\n")
    assert await export() == str(output)
    output.unlink()
    with pytest.raises(RuntimeError, match="Netlist export failed"):
        await export()


async def test_kicad_opens_a_project_in_the_home_directory(tmp_path):
    script = shlex.split(await launched("kicad", project_path="~/my project"))[-1]
    # The script itself, with a Popen that prints what it would start.
    fake = "import subprocess; subprocess.Popen = lambda argv, **_: print(argv[1]); "
    done = subprocess.run(
        [sys.executable, "-c", fake + script],
        env={**os.environ, "HOME": str(tmp_path), "USERPROFILE": str(tmp_path)},
        capture_output=True,
        text=True,
    )
    assert Path(done.stdout.strip()) == tmp_path / "my project"


@pytest.mark.parametrize("os_type", ["windows", "macos"])
async def test_a_failed_kicad_install_is_raised(os_type):
    install = f"install_{os_type}"
    await getattr(BoundApp(get_app("kicad"), Session(os_type)), install)()
    with pytest.raises(RuntimeError, match="KiCad install failed"):
        await getattr(BoundApp(get_app("kicad"), Session(os_type, exit_code=1)), install)()


async def test_spice_continuation_lines_belong_to_their_component():
    netlist = "* title\nR1 in out 1k\nM1 d g s b\n+ nmos\n.end\n"
    kicad = BoundApp(get_app("kicad"), Session(stdout=netlist))
    assert await kicad.get_components(netlist_path="a.cir") == [
        {"ref": "R1", "type": "resistor", "value": "1k", "nodes": ["in", "out"]},
        {"ref": "M1", "type": "mosfet", "value": "nmos", "nodes": ["d", "g", "s", "b"]},
    ]


@pytest.mark.parametrize("os_type", ["linux", "windows", "macos"])
async def test_unity_creates_the_project_at_its_path(os_type):
    command = await launched("unity", os_type, project_path="/game", create_project=True)
    assert re.search(r"""-createProject "?/game\b""", command)
    assert "-projectPath" not in command


async def test_unity_uninstall_removes_the_shortcut_it_made(argv_of):
    session = Session()
    shortcut = argv_of.home / "Desktop" / "UnityHub.desktop"
    shortcut.touch()
    await BoundApp(get_app("unity"), session).uninstall_linux()
    argv_of(session.commands[-1].replace("sudo apt-get", "true"))
    assert not shortcut.exists()


def _powershell(command):
    program, *_, encoded = command.split(" ")
    assert program == "powershell"
    return base64.b64decode(encoded).decode("utf-16-le")


@pytest.mark.parametrize(
    ("app", "argument", "program"),
    [
        ("kicad", "project_path", "KiCad\\*\\bin\\kicad.exe"),
        ("adobe_photoshop", "file_path", "Adobe\\Adobe Photoshop*\\Photoshop.exe"),
    ],
)
async def test_windows_programs_are_found_whatever_their_version(app, argument, program):
    script = _powershell(await launched(app, "windows", **{argument: "C:\\Bob's \u2019 & x"}))
    assert f'Get-Item "$env:ProgramFiles\\{program}"' in script
    assert "-ArgumentList '\"C:\\Bob''s \u2019\u2019 & x\"'" in script
    assert "-ArgumentList" not in _powershell(await launched(app, "windows"))
    with pytest.raises(ValueError):
        await launched(app, "windows", **{argument: 'x" & calc'})


async def test_photoshop_is_looked_for_with_a_wildcard_that_works():
    """cmd.exe expands no wildcard inside a path."""
    session = Session("windows", "FOUND")
    await BoundApp(get_app("adobe_photoshop"), session).install_windows()
    (command,) = session.commands
    assert 'Test-Path "$env:ProgramFiles\\Adobe\\Adobe Photoshop*' in _powershell(command)


async def test_windows_arguments_cannot_leave_their_quotes():
    command = await launched("godot", "windows", project_path="C:\\my game & calc")
    assert '--path "C:\\my game & calc"' in command
    for bad in ('x" & calc & "', "%COMSPEC%", "C:\\dir\\", "\\", "a\x00b", "a\nb", "a\rb"):
        with pytest.raises(ValueError):
            _shell.windows_arg(bad)
        with pytest.raises(ValueError):
            await launched("godot", "windows", project_path=bad)


@pytest.mark.parametrize("app", ["godot", "unity"])
async def test_windows_start_is_given_a_title_before_the_program(app):
    """`start "C:\\a.exe"` opens a console window with that title and runs nothing."""
    command = await launched(app, "windows", project_path="C:\\game")
    starts = re.findall(r"\bstart .*?\.exe", command)
    assert starts and all(re.match(r'start "" /B "%', start) for start in starts)


async def test_photoshop_default_prefix_is_in_the_home_directory(argv_of):
    prefix = f"{argv_of.home}/.wine-photoshop"
    program = f"{prefix}/drive_c/Program Files/Adobe/Photoshop/Photoshop.exe"
    command = await launched("adobe_photoshop", file_path="/tmp/it's.psd")
    assert argv_of(command) == [[prefix, program, "Z:/tmp/it's.psd"]]

    command = await launched("adobe_photoshop", file_path="~/my x.psd")
    assert argv_of(command) == [[prefix, program, f"Z:{argv_of.home}/my x.psd"]]

    session = Session()
    photoshop = BoundApp(adobe_photoshop.AdobePhotoshop(), session)
    await photoshop.install_linux()
    for command in session.commands:
        if command.startswith(("mkdir", "echo", "printf")):
            argv_of(command)
    assert (argv_of.home / ".local/share/applications/photoshop.desktop").is_file()
    assert (argv_of.home / ".wine-photoshop/drive_c/Program Files/Adobe/Photoshop").is_dir()
    launcher = argv_of.home / "Desktop" / "photoshop.sh"
    assert argv_of(f"{shlex.quote(str(launcher))} a.psd") == [[prefix, "Photoshop.exe", "a.psd"]]


async def test_photoshop_uninstall_removes_only_its_prefix(argv_of):
    home = argv_of.home
    for name in ("my", "my prefix"):
        (home / name).mkdir()
    session = Session()
    photoshop = BoundApp(adobe_photoshop.AdobePhotoshop(), session)
    await photoshop.uninstall_linux(wine_prefix="~/my prefix")
    argv_of(session.commands[-1])
    assert (home / "my").is_dir() and not (home / "my prefix").exists()


CALLS = [
    ("notes", "get_note_by_title", {"title": HOSTILE}),
    ("notes", "get_notes_in_folder", {"folder": HOSTILE}),
    ("notes", "create_note", {"title": HOSTILE, "body": HOSTILE, "folder": HOSTILE}),
    ("reminders", "get_reminders_in_list", {"list_name": HOSTILE}),
    ("reminders", "create_reminder", {"name": HOSTILE, "due_date": HOSTILE}),
    ("reminders", "create_reminder", {"name": HOSTILE}),
    ("reminders", "complete_reminder", {"name": HOSTILE}),
    ("calendar", "get_events_in_calendar", {"calendar_name": HOSTILE}),
    ("calendar", "get_event_by_title", {"title": HOSTILE}),
    ("calendar", "get_events_in_range", {"start_date": HOSTILE, "end_date": HOSTILE}),
    ("calendar", "create_event", {"summary": HOSTILE, "start_date": "a", "end_date": "b"}),
    ("calendar", "delete_event", {"title": HOSTILE}),
    ("calendar", "delete_event", {"title": HOSTILE, "calendar_name": HOSTILE}),
]


@pytest.mark.parametrize("app, method, kwargs", CALLS)
async def test_applescript_values_stay_string_literals(app, method, kwargs):
    session = Session("macos")
    await getattr(BoundApp(get_app(app), session), method)(**kwargs)
    (command,) = session.commands
    program, *flags, script = shlex.split(command)
    assert program == "osascript" and flags[-1] == "-e"
    literal = '"' + HOSTILE.replace("\\", "\\\\").replace('"', '\\"') + '"'
    assert script.count(literal) == sum(value == HOSTILE for value in kwargs.values())


async def test_applescript_results_become_records():
    out = '{{"Milk, eggs", true, "Home \\"A\\"", ""}, {"Two\nlines", false, "Work", "Monday"}}\n'
    reminders = BoundApp(get_app("reminders"), Session("macos", out))
    assert await reminders.get_all_reminders() == [
        {"name": "Milk, eggs", "completed": True, "list": 'Home "A"', "due_date": ""},
        {"name": "Two\nlines", "completed": False, "list": "Work", "due_date": "Monday"},
    ]
    notes = BoundApp(get_app("notes"), Session("macos", '{"Plan", "a}, {b", "Notes"}\n'))
    assert await notes.get_note_by_title(title="Plan") == {
        "title": "Plan",
        "body": "a}, {b",
        "folder": "Notes",
    }
    names = BoundApp(get_app("calendar"), Session("macos", '{"Home, sweet", "Work"}\n'))
    assert await names.get_calendars() == ["Home, sweet", "Work"]
    for empty in ("", "{}\n", "missing value\n"):
        calendar = BoundApp(get_app("calendar"), Session("macos", empty))
        assert await calendar.get_events_today() == []
        assert await calendar.get_event_by_title(title="x") is None


async def test_failed_scripts_are_not_reported_as_success():
    failed = Session("macos", exit_code=1)
    assert not await BoundApp(get_app("notes"), failed).create_note(title="t", body="b")
    assert not await BoundApp(get_app("reminders"), failed).complete_reminder(name="n")
    # The script itself succeeds when no calendar has such an event.
    missing = Session("macos", "false\n")
    assert not await BoundApp(get_app("calendar"), missing).delete_event(title="t")
    assert await BoundApp(get_app("notes"), Session("macos")).create_note(title="t", body="b")


async def test_applescript_text_escapes_controls_and_rejects_nul():
    sample = 'line1\nline2\rline3\t"quoted"\\slash\r\nend'
    literal = _applescript.text(sample)
    assert literal == '"line1\\nline2\\rline3\\t\\"quoted\\"\\\\slash\\r\\nend"'
    assert "\n" not in literal and "\r" not in literal and "\t" not in literal
    for value in ("", "\\n\\r\\t", "a\\\nb", HOSTILE, sample):
        assert _applescript.parse(_applescript.text(value)) == value
    with pytest.raises(ValueError):
        _applescript.text("before\x00after")


@pytest.mark.skipif(sys.platform != "darwin", reason="needs osascript")
async def test_real_osascript_round_trips_values():
    class Local(Session):
        async def run_command(self, command, *, check=True, timeout=None):
            done = subprocess.run(["sh", "-c", command], capture_output=True)
            return {
                "stdout": done.stdout.decode("utf-8"),
                "stderr": done.stderr.decode("utf-8"),
                "exit_code": done.returncode,
            }

    values = [
        HOSTILE,
        "tab\tand\nnewline",
        'line1\nline2\rline3\t"quoted"\\slash\r\nend',
        "\\n\\r\\t",
        "a\\\nb",
        "caf\u00e9",
        "",
    ]
    literals = ", ".join(_applescript.text(value) for value in values)
    script = f"return {{{{{literals}}}, true, missing value, {{}}}}"
    assert await _applescript.fetch(Local(), script) == [values, True, None, []]

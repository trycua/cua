"""ENV and WORKDIR of a template build, with the guest's commands run by a real
shell on a profile of the test's own. Also what a failed fork leaves behind."""

from __future__ import annotations

import io
import json
import subprocess
import sys
import tarfile
import types

import pytest
from e2b._backend import CuaMachine
from e2b.sandbox_async.main import AsyncSandbox
from e2b.template import _engine
from e2b.template.main import TemplateBase


def _archive(**files):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as tar:
        for name, content in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(content)
            tar.addfile(info, io.BytesIO(content))
    return data.getvalue()


async def _started_env(envs):
    """The environment in which the backend starts a command given `envs`."""
    started = []

    async def spawn(command):
        started.append(command.env)
        return types.SimpleNamespace(pid=lambda: 1)

    machine = CuaMachine(None, "b", types.SimpleNamespace(spawn=spawn))
    await machine.spawn(
        ["/bin/bash"], env=envs or {}, cwd=None, user=None, timeout_ms=None, stdin=False
    )
    return started[0]


@pytest.fixture
def sdk(monkeypatch):
    stub = types.SimpleNamespace(SpacesdCommand=lambda **kw: types.SimpleNamespace(**kw))
    monkeypatch.setitem(sys.modules, "cua", stub)


@pytest.fixture
def build(tmp_path, monkeypatch, sdk):
    """Builds steps and returns `probe(command)`: what a login shell started
    in its home then prints."""
    profile, home = tmp_path / "profile.sh", tmp_path / "home"
    home.mkdir()
    monkeypatch.setattr(_engine, "PROFILE", str(profile))
    # `sudo` runs the command as it is; `sed -i` is GNU's, which the Linux guest has.
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "sudo").write_text('#!/bin/sh\nexec "$@"\n')
    (bin_dir / "sed").write_text(
        '#!/bin/sh\n[ "$1" = -i ] || exit 9\n'
        '/usr/bin/sed "$2" "$3" > "$3.new" && mv "$3.new" "$3"\n'
    )
    for tool in bin_dir.iterdir():
        tool.chmod(0o755)
    base = {"PATH": f"{bin_dir}:/usr/bin:/bin", "HOME": str(home), "GUEST": "guest value"}

    def shell(command, envs=None, cwd=None):
        script = f'if [ -f "{profile}" ]; then . "{profile}"; fi\n{command}'
        return subprocess.run(
            ["bash", "-c", script],
            env={**base, **(envs or {})},
            cwd=cwd or home,
            capture_output=True,
            text=True,
        )

    async def run(command, *, envs=None, cwd=None, **_):
        r = shell(command, await _started_env(envs), cwd)
        assert r.returncode == 0, (command, r.stderr)
        return r

    async def write(path, content, **_):
        target = home / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(content)

    sandbox = types.SimpleNamespace(
        sandbox_id="b",
        commands=types.SimpleNamespace(run=run),
        files=types.SimpleNamespace(write=write),
    )

    async def nothing(*_):
        pass

    async def create(**_):
        return sandbox

    sandbox.create_snapshot = sandbox.kill = nothing
    monkeypatch.setattr(AsyncSandbox, "create", create)

    async def go(*steps, parent=None, files=None):
        spec = {"steps": [{"type": t, "args": list(a), "filesHash": a[0]} for t, *a in steps]}
        spec["fromTemplate" if parent else "fromImage"] = parent or "ubuntu"
        record = types.SimpleNamespace(
            template_id="t", build_id="b", resources={}, files=files or {}
        )
        await _engine._vm_build(record, spec, lambda *_: None)
        return lambda command, envs=None: shell(command, envs).stdout

    return go


async def test_env_values_expand_variables_like_e2b(build, tmp_path):
    out = tmp_path / "run"
    probe = await build(
        ("ENV", "PATH", "/opt/tool/bin:$PATH", "SAME", "[$PATH]"),
        ("ENV", "NEXT", "${GUEST}-${NONE:-default}", "SEEN", "$SAME"),
        ("RUN", f'printf %s "$PATH" > {out}'),
    )
    path = out.read_text()
    assert path.startswith("/opt/tool/bin:") and path.endswith("/usr/bin:/bin")
    assert probe('printf %s "$PATH"') == path  # and in every sandbox of the template
    assert "/opt/tool/bin" not in probe('printf %s "$SAME"')  # as in a Dockerfile
    assert probe('printf %s "$SEEN"') == probe('printf %s "$SAME"')
    assert probe('printf %s "$NEXT"') == "guest value-default"


async def test_env_values_never_run_a_command(build, tmp_path):
    marker = tmp_path / "ran"
    value = f"$HOME $(touch {marker}) `touch {marker}` \"q\" 'q' \\n 100%"
    probe = await build(("ENV", "V", value))
    assert probe('printf %s "$V"') == value.replace("$HOME", str(tmp_path / "home"))
    assert not marker.exists()


async def test_given_variables_win_over_the_env_of_the_template(build):
    """As in E2B (and `docker run -e`): ENV is the default, `envs=` the choice."""
    probe = await build(("ENV", "API_URL", "https://default", "MODE", "it's\ndev", "KEEP", "k"))
    given = await _started_env({"API_URL": "https://mine", "MODE": ""})
    show = 'printf "%s|%s|%s" "$API_URL" "$MODE" "$KEEP"'
    assert probe(show) == "https://default|it's\ndev|k"
    assert probe(show, given) == "https://mine||k"
    # a name is given as a whole: `MODE` is not `MODE_X`
    assert probe(show, await _started_env({"MODE_X": "1"})) == probe(show)


async def test_given_variables_win_over_the_env_of_every_parent(build):
    await build(("ENV", "A", "1", "B", "1"))
    probe = await build(("ENV", "A", "2"), parent="parent")
    assert probe('echo "$A $B"').strip() == "2 1"
    assert probe('echo "$A $B"', await _started_env({"A": "a", "B": "b"})).strip() == "a b"


async def test_the_path_of_a_template_stays(build):
    """A login shell sets PATH itself, so a given one never reaches the command."""
    probe = await build(("ENV", "PATH", "/opt/tool/bin:$PATH"))
    path = probe('printf %s "$PATH"')
    assert path.startswith("/opt/tool/bin:")
    assert probe('printf %s "$PATH"', await _started_env({"PATH": "/usr/bin:/bin"})) == path


async def test_a_child_of_a_template_built_before_keeps_its_own_env(build, tmp_path):
    """The profile of an older parent exports its values whatever was given."""
    (tmp_path / "profile.sh").write_text("export A='1'\n")
    out = tmp_path / "run"
    probe = await build(
        ("ENV", "A", "2"), ("RUN", f'printf %s "$A" > {out}'), parent="older parent"
    )
    assert out.read_text() == "2"
    assert probe('printf %s "$A"') == "2"


async def test_the_marker_of_given_variables_is_not_listed_as_one(sdk):
    env = {"A": "1", "not a name": "x", "PATH": "/bin"}

    async def list_processes(_):
        started = await _started_env(env)
        return json.dumps([{"pid": 7, "config": {"command": "x", "env": started}}, {"pid": 8}])

    machine = CuaMachine(None, "b", types.SimpleNamespace(list_processes=list_processes))
    first, second = await machine.list_processes()
    assert first["config"]["env"] == env
    assert second == {"pid": 8}


async def test_a_child_template_keeps_the_env_and_workdir_of_its_parent(build, tmp_path):
    one, two = tmp_path / "one dir", tmp_path / "two"
    await build(("ENV", "A", "1", "B", "1"), ("WORKDIR", str(one)))
    probe = await build(("ENV", "B", "2$A"), parent="parent")
    assert probe('echo "$A $B $PWD"').strip() == f"1 21 {one}"
    probe = await build(("WORKDIR", str(two)), parent="parent")
    assert probe('echo "$A $B $PWD"').strip() == f"1 21 {two}"
    # a build from an image starts clean
    probe = await build(("ENV", "B", "3"))
    assert probe('echo "$A $B"').strip() == "3"


async def test_relative_paths_are_below_the_workdir(build, tmp_path):
    app = tmp_path / "app"
    probe = await build(
        ("WORKDIR", str(app)),
        ("COPY", "a.txt", "."),
        ("COPY", "a.txt", "conf/b.txt"),
        ("WORKDIR", "sub"),
        ("COPY", "a.txt", "../c.txt"),
        ("RUN", "pwd > where"),
        files={"a.txt": _archive(**{"a.txt": b"A"})},
    )
    assert probe("pwd").strip() == str(app / "sub")
    assert (app / "sub" / "where").read_text().strip() == str(app / "sub")
    for name in ("a.txt", "conf/b.txt", "c.txt"):
        assert (app / name).read_bytes() == b"A"


async def test_without_a_workdir_relative_paths_are_where_commands_run(build, tmp_path):
    await build(("COPY", "a.txt", "."), files={"a.txt": _archive(**{"a.txt": b"A"})})
    assert (tmp_path / "home" / "a.txt").read_bytes() == b"A"


async def test_a_file_copied_to_a_directory_lands_inside_it(build, tmp_path):
    there = tmp_path / "there"
    there.mkdir()
    await build(("COPY", "a.txt", str(there)), files={"a.txt": _archive(**{"a.txt": b"A"})})
    assert (there / "a.txt").read_bytes() == b"A"


async def test_a_dockerfile_can_name_its_paths_and_users_with_variables(build, tmp_path):
    """As in Docker and E2B: WORKDIR, USER and the target and owner of a COPY."""
    sandbox = await AsyncSandbox.create()
    run, calls = sandbox.commands.run, []

    async def recorded(command, *, user=None, **kw):
        calls.append((command, user))
        if command.startswith("chown "):  # there is no such user here
            return None
        return await run(command, **kw)

    sandbox.commands.run = recorded
    app = tmp_path / "my app"
    template = TemplateBase(file_context_path=tmp_path).from_dockerfile(
        "FROM ubuntu:24.04\n"
        "ARG APP_USER=bob\n"
        f'ENV APP_HOME="{app}"\n'
        "WORKDIR $APP_HOME\n"
        "COPY --chown=$APP_USER:staff a.txt ${APP_HOME}/conf/\n"
        "USER ${APP_USER}\n"
        "WORKDIR ${SUB:-src}\n"
        "COPY a.txt .\n"
        "RUN pwd > where\n"
    )
    probe = await build(
        *((step["type"], *step["args"]) for step in template._template._instructions),
        files={"a.txt": _archive(**{"a.txt": b"A"})},
    )
    assert (app / "conf" / "a.txt").read_bytes() == b"A"
    assert (app / "src" / "a.txt").read_bytes() == b"A"
    assert (app / "src" / "where").read_text().strip() == str(app / "src")
    assert probe("pwd").strip() == str(app / "src")
    assert ("pwd > where", "bob") in calls
    assert [c for c, _ in calls if c.startswith("chown ")] == [
        f"chown bob:staff '{app}/conf/a.txt'",
        f"chown bob '{app}/src/a.txt'",
    ]


async def test_paths_never_run_a_command(build, tmp_path):
    marker = tmp_path / "ran"
    odd = f"$(touch {marker.name}) `touch {marker.name}` \"q\" 'q'"
    await build(
        ("WORKDIR", f"{tmp_path}/{odd}"),
        ("COPY", "a.txt", f"{tmp_path}/{odd}/b.txt"),
        ("RUN", "pwd > where"),
        files={"a.txt": _archive(**{"a.txt": b"A"})},
    )
    assert (tmp_path / odd / "where").read_text().strip() == f"{tmp_path}/{odd}"
    assert (tmp_path / odd / "b.txt").read_bytes() == b"A"
    assert not list(tmp_path.rglob("ran"))


class _Sandboxes:
    """The SDK's sandbox calls a fork makes without `Space.fork`."""

    def __init__(self, *, no_agent=False, keep_checkpoint=False):
        self.no_agent, self.keep_checkpoint, self.running = no_agent, keep_checkpoint, []

    def sandboxes(self):
        return self

    async def checkpoint(self, source, name):
        pass

    async def delete_checkpoint(self, name):
        if self.keep_checkpoint:
            raise RuntimeError("checkpoint in use")

    async def fork(self, checkpoint, name):
        self.running.append(name)

        async def spacesd(_):
            if self.no_agent:
                raise RuntimeError("cua-spacesd did not answer")
            return object()

        async def delete():
            self.running.remove(name)

        return types.SimpleNamespace(name=lambda: name, spacesd=spacesd, delete=delete)


async def test_a_fork_whose_agent_does_not_answer_is_deleted():
    sdk = _Sandboxes(no_agent=True)
    with pytest.raises(RuntimeError, match="did not answer"):
        await CuaMachine(sdk, "source", object()).fork("copy")
    assert sdk.running == []


async def test_a_fork_is_returned_when_its_checkpoint_cannot_be_deleted():
    sdk = _Sandboxes(keep_checkpoint=True)
    fork = await CuaMachine(sdk, "source", object()).fork("copy")
    assert fork.sandbox_id == "copy" and sdk.running == ["copy"]

"""The Windows Arena launchers keep the VM on loopback and API keys out of argv and logs.

``run.sh`` runs here for real against a stub ``docker`` that records its
arguments and environment. See ``test_winarena_platform_requirements.py`` for
why these tests load ``cli.py`` by path.
"""

import json
import os
import re
import shutil
import subprocess
import sys
from types import SimpleNamespace

import pytest

from .test_winarena_platform_requirements import CLI_PATH, _load_cli

SCRIPTS = CLI_PATH.parent / "infra" / "scripts"
IMAGE = _load_cli().get_docker_image_name()
SECRET = "sk-secret value;$(id)"
needs_bash = pytest.mark.skipif(
    os.name == "nt" or not shutil.which("bash"), reason="needs a POSIX bash"
)


def _values(argv, flag):
    return [argv[i + 1] for i, arg in enumerate(argv[:-1]) if arg == flag]


# --------------------------------------------------------------------- cli.py


@pytest.fixture
def run_cli(monkeypatch, tmp_path, capsys):
    """Run the CLI with docker stubbed; returns (docker run argv, printed text)."""
    cli = _load_cli()
    calls = []

    def fake_run(argv, **kwargs):
        calls.append(argv)
        return SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(cli, "subprocess", SimpleNamespace(**{**vars(subprocess), "run": fake_run}))
    monkeypatch.setattr(cli, "check_platform_requirements", lambda *a: None)
    monkeypatch.setattr(cli, "check_docker", lambda: True)
    monkeypatch.setattr(cli, "check_image_exists", lambda name: True)
    infra = tmp_path / "infra"
    (infra / "vm" / "setup").mkdir(parents=True)
    monkeypatch.setattr(cli, "INFRA_DIR", infra)
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
    for name in ("OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_ENDPOINT"):
        monkeypatch.delenv(name, raising=False)
    (cli.get_image_path() / "windows.boot").touch()
    iso = tmp_path / "w.iso"
    iso.touch()

    def run(*args):
        extra = ["--iso", str(iso), "--force"] if "setup" in args else []
        monkeypatch.setattr(sys, "argv", ["cli", *args, *extra])
        assert cli.main() == 0
        return next(c for c in calls if c[:2] == ["docker", "run"]), capsys.readouterr().out

    return run


COMMANDS = [("vm", "setup"), ("vm", "start"), ("task", "run")]


@pytest.mark.parametrize("command", COMMANDS)
def test_cli_publishes_on_loopback(run_cli, command):
    argv, out = run_cli(*command)
    assert _values(argv, "-p") == ["127.0.0.1:8006:8006", "127.0.0.1:3390:3389"]
    assert "Warning" not in out


@pytest.mark.parametrize("command", COMMANDS)
def test_cli_remote_bind_is_an_explicit_option(run_cli, command):
    argv, out = run_cli(*command, "--bind-address", "0.0.0.0", "--browser-port", "9000")
    assert _values(argv, "-p") == ["0.0.0.0:9000:8006", "0.0.0.0:3390:3389"]
    assert "no password" in out


def test_cli_bind_address_must_be_an_ip(run_cli):
    assert _values(run_cli("vm", "start", "--bind-address", "::1")[0], "-p")[0].startswith("[::1]:")
    with pytest.raises(SystemExit):
        run_cli("vm", "start", "--bind-address", "0.0.0.0:80 --privileged")


@pytest.mark.parametrize("command", COMMANDS)
def test_cli_mounts_setup_read_only(run_cli, command):
    mounts = _values(run_cli(*command)[0], "-v")
    assert [m.split(":", 1)[1] for m in mounts if ":/shared" in m] == ["/shared:ro"]
    assert any(m.endswith(":/storage") for m in mounts)  # the VM writes its disk
    assert all(m.endswith(":ro") for m in mounts if not m.endswith(":/storage"))


@pytest.mark.parametrize(
    "names", [("OPENAI_API_KEY",), ("AZURE_API_KEY", "AZURE_ENDPOINT")], ids=["openai", "azure"]
)
def test_cli_passes_keys_by_name(run_cli, monkeypatch, names):
    for name in names:
        monkeypatch.setenv(name, SECRET)
    argv, out = run_cli("task", "run")
    assert set(names) <= set(_values(argv, "-e"))
    assert SECRET not in out and not any(SECRET in arg for arg in argv)


def _in_container(argv):
    """What Docker executes for a `docker run` of the WinArena image."""
    image = argv.index(IMAGE)
    entrypoint = _values(argv[:image], "--entrypoint") or ["/bin/bash", "-c"]
    return [*entrypoint, *argv[image + 1 :]]


@pytest.mark.parametrize("flags, start_client", [((), "true"), (("--no-client",), "false")])
def test_cli_task_run_starts_the_benchmark(run_cli, flags, start_client):
    argv, _ = run_cli("task", "run", *flags)
    assert _in_container(argv) == [
        "./entry.sh",
        "--prepare-image",
        "false",
        "--start-client",
        start_client,
    ]


def test_cli_task_run_interactive_opens_a_shell(run_cli):
    assert _in_container(run_cli("task", "run", "--interactive")[0]) == ["/bin/bash"]


def test_cli_does_not_take_another_container_for_its_own(monkeypatch, capsys):
    """``docker ps -f name=X`` finds every container with X anywhere in its name."""
    cli = _load_cli()
    running, stopped = ["winarena-setup"], []

    def docker(argv, **kwargs):
        if argv[1] == "stop":
            stopped.append(argv[2])
        pattern = next((a.removeprefix("name=") for a in argv if a.startswith("name=")), "")
        found = "".join("id\n" for name in running if re.search(pattern, name))
        return SimpleNamespace(returncode=0, stdout=found, stderr="")

    monkeypatch.setattr(cli, "subprocess", SimpleNamespace(**{**vars(subprocess), "run": docker}))
    args = SimpleNamespace(container_name=None)
    assert cli.cmd_vm_stop(args) == 0 and stopped == []
    assert "No running container" in capsys.readouterr().out
    running.append("winarena")
    assert cli.cmd_vm_stop(args) == 0 and stopped == ["winarena"]


# --------------------------------------------------------------------- run.sh


@pytest.fixture
def run_script(tmp_path):
    """Run a script from a copy of ``infra/scripts`` with a stub docker first in PATH."""
    root = tmp_path / "in fra"  # a space: paths must survive as single arguments
    shutil.copytree(SCRIPTS, root / "scripts")
    container = root / "src" / "win-arena-container"
    for name in ("vm/image", "vm/storage", "vm/setup", "client"):
        (container / name).mkdir(parents=True)
    stub = tmp_path / "bin" / "docker"
    stub.parent.mkdir()
    record = tmp_path / "calls.jsonl"
    stub.write_text(
        f"#!{sys.executable}\n"
        "import json, os, sys\n"
        "keys = ('OPENAI_API_KEY', 'AZURE_API_KEY', 'AZURE_ENDPOINT')\n"
        "env = {k: os.environ[k] for k in keys if os.environ.get(k)}\n"
        f"with open({str(record)!r}, 'a') as f:\n"
        "    f.write(json.dumps([sys.argv[1:], env]) + '\\n')\n"
        "if sys.argv[1] == 'images':\n"
        "    print('trycua/winarena latest')\n"
    )
    stub.chmod(0o755)

    def run(*args, script="run.sh", env=None, config=None):
        record.unlink(missing_ok=True)
        if config is not None:
            (root / "config.json").write_text(json.dumps(config))
        out = subprocess.run(
            ["bash", f"./{script}", "--skip-build", "true", *args],
            cwd=root / "scripts",
            env={"PATH": f"{stub.parent}{os.pathsep}{os.environ['PATH']}", **(env or {})},
            capture_output=True,
            text=True,
            stdin=subprocess.DEVNULL,
        )
        calls = (
            [json.loads(line) for line in record.read_text().splitlines()]
            if record.exists()
            else []
        )
        launched = [c for c in calls if c[0][0] in ("run", "exec")]
        return out, *(launched[-1] if launched else (None, None))

    return run


@needs_bash
def test_run_sh_defaults(run_script):
    out, argv, _ = run_script("--prepare-image", "true", env={"OPENAI_API_KEY": SECRET})
    assert out.returncode == 0, out.stderr
    assert _values(argv, "-p") == ["127.0.0.1:8006:8006", "127.0.0.1:3390:3389"]
    assert "Warning" not in out.stdout + out.stderr
    mounts = {m.rsplit("/.:", 1)[1] for m in _values(argv, "-v")}
    assert mounts == {"/storage", "/shared:ro", "/client"}
    assert all("in fra/src/" in m for m in _values(argv, "-v"))
    assert _values(argv, "--mount")[0].endswith("target=/custom.iso,readonly")
    image = argv.index(IMAGE)
    assert argv[image + 1 : image + 4] == ["./entry.sh", "--prepare-image", "true"]


@needs_bash
@pytest.mark.parametrize("how", ["environment", "options"])
@pytest.mark.parametrize("keys", [("OPENAI_API_KEY",), ("AZURE_API_KEY", "AZURE_ENDPOINT")])
def test_run_sh_keeps_keys_out_of_argv_and_output(run_script, how, keys):
    if how == "environment":
        out, argv, env = run_script(env=dict.fromkeys(keys, SECRET))
    else:
        options = [x for k in keys for x in ("--" + k.lower().replace("_", "-"), SECRET)]
        out, argv, env = run_script(*options)
    assert out.returncode == 0, out.stderr
    assert env == dict.fromkeys(keys, SECRET)  # docker can still read them, unmangled
    assert set(keys) <= set(_values(argv, "-e"))
    for text in (out.stdout, out.stderr, *argv):
        assert "sk-secret" not in text


@needs_bash
def test_run_sh_key_options_win_over_the_environment(run_script):
    _, argv, _ = run_script(
        *("--azure-api-key", "a", "--azure-endpoint", "b"), env={"OPENAI_API_KEY": SECRET}
    )
    assert "AZURE_API_KEY" in _values(argv, "-e") and "OPENAI_API_KEY" not in _values(argv, "-e")


@needs_bash
def test_run_sh_does_not_evaluate_values(run_script, tmp_path):
    marker = tmp_path / "pwned"
    evil = f"x; touch '{marker}'; $(touch '{marker}')"
    env = {"OPENAI_API_KEY": "k"}
    _, argv, _ = run_script("--model", evil, "--container-name", evil, env=env)
    assert _values(argv, "--model") == [evil] and _values(argv, "--name") == [evil]
    _, argv, _ = run_script("--connect", "true", "--container-name", evil, env=env)
    assert argv == ["exec", evil, "/bin/bash"]
    assert not marker.exists()


@needs_bash
def test_run_sh_bind_address_and_interactive(run_script):
    out, argv, _ = run_script(
        *("--bind-address", "0.0.0.0", "--interactive", "true"), env={"OPENAI_API_KEY": "k"}
    )
    assert out.returncode == 0, out.stderr
    assert _values(argv, "-p") == ["0.0.0.0:8006:8006", "0.0.0.0:3390:3389"]
    assert "no password" in out.stdout
    assert argv[-1] == IMAGE


@needs_bash
@pytest.mark.parametrize(
    "address",
    [
        "",
        "   ",
        "localhost",
        "not-an-ip",
        "256.0.0.1",
        "01.02.03.04",
        "127.0.0",
        "127.0.0.1.",
        "0.0.0.0:80 --privileged",
        "[::1]",
        "1::2::3",
        ":::1",
        ":1",
        "1:",
        "1:2:3:4:5:6:7::8",
        "fe80::1%eth0",
        "127.0.0.1\n",
    ],
)
def test_run_sh_rejects_empty_and_invalid_bind_address(run_script, address):
    out, argv, _ = run_script("--bind-address", address, env={"OPENAI_API_KEY": "k"})
    assert out.returncode != 0 and argv is None


@needs_bash
def test_run_sh_rejects_missing_bind_address_value(run_script):
    out, argv, _ = run_script("--bind-address", env={"OPENAI_API_KEY": "k"})
    assert out.returncode != 0 and argv is None


@needs_bash
@pytest.mark.parametrize(
    ("address", "is_loopback"),
    [
        ("::1", True),
        ("0:0:0:0:0:0:0:1", True),
        ("2001:db8::1", False),
        ("::", False),
    ],
)
def test_run_sh_brackets_ipv6_bind_address(run_script, address, is_loopback):
    out, argv, _ = run_script("--bind-address", address, env={"OPENAI_API_KEY": "k"})
    assert out.returncode == 0, out.stderr
    assert _values(argv, "-p") == [f"[{address}]:8006:8006", f"[{address}]:3390:3389"]
    combined = out.stdout + out.stderr
    if is_loopback:
        assert "Warning" not in combined
    else:
        assert "Warning" in combined and "no password" in combined


@needs_bash
def test_run_sh_needs_a_key(run_script):
    out, argv, _ = run_script()
    assert out.returncode != 0 and argv is None


@needs_bash
@pytest.mark.skipif(
    subprocess.run(["grep", "-oP", "a", os.devnull], capture_output=True).returncode != 1
    if shutil.which("grep")
    else True,
    reason="shared.sh needs a grep with -P",
)
def test_run_local_passes_keys_through_the_environment(run_script):
    config = {"OPENAI_API_KEY": "sk-secret", "AZURE_API_KEY": "", "AZURE_ENDPOINT": ""}
    out, argv, env = run_script("--rdp-port", "4000", script="run-local.sh", config=config)
    assert out.returncode == 0, out.stderr
    assert env["OPENAI_API_KEY"] == "sk-secret"
    assert _values(argv, "-p") == ["127.0.0.1:8006:8006", "127.0.0.1:4000:3389"]
    assert "sk-secret" not in out.stdout + out.stderr


@needs_bash
@pytest.mark.parametrize("script", ["run.sh", "run-local.sh"])
def test_scripts_are_valid_bash_without_eval(script):
    text = (SCRIPTS / script).read_text()
    assert not any(line.strip().startswith("eval ") for line in text.splitlines())
    assert "sh --openai-api-key" not in text and "--openai-api-key $" not in text
    subprocess.run(["bash", "-n", str(SCRIPTS / script)], check=True)


def test_guest_does_not_log_to_the_read_only_share():
    """cmd skips a command whose redirect fails, so a log on /shared would stop the setup."""
    text = (CLI_PATH.parent / "infra/vm/setup/install.bat").read_text()
    log = next(line for line in text.splitlines() if line.startswith("SET LogFile="))
    assert "ScriptFolder" not in log and "host.lan" not in log
    psm1 = (CLI_PATH.parent / "infra/vm/setup/setup-tools.psm1").read_text()
    assert r"Out-File 'C:\Users\Public\$($TaskName)_Log.txt'" in psm1
    assert "Out-File $($TaskName)_Log.txt" not in psm1

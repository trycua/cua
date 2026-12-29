"""WAA downloads are pinned and verified, and no secret or VM output gets evaluated.

``run_azure_batch.py`` runs here against a stand-in for the Azure SDK, and the
PowerShell module for real where ``pwsh`` is installed.
"""

import ast
import base64
import hashlib
import importlib.util
import json
import re
import shutil
import subprocess
import sys
import types
import zipfile
from types import SimpleNamespace
from unittest import mock

import pytest

from .test_winarena_isolation_and_grading import ADAPTER, server, waa  # noqa: F401

INFRA = ADAPTER / "infra"
VM_SETUP = INFRA / "vm" / "setup"
PASSWORD = "acr-pass'word;$(id)"


# ------------------------------------------------------------------------ ISO


@pytest.fixture
def cli(waa, server, monkeypatch):  # noqa: F811
    cli = waa.load("cli")
    (server.root / "iso").write_bytes(b"windows")
    monkeypatch.setenv("XDG_DATA_HOME", str(waa.tmp / "data"))
    monkeypatch.setattr(cli, "WINDOWS_ISO_URL", f"{server.url}/iso")
    monkeypatch.setattr(cli, "check_platform_requirements", lambda *a: None)
    monkeypatch.setattr(cli, "check_docker", lambda: True)
    # Setup stops here once it has accepted an ISO.
    monkeypatch.setattr(cli, "check_image_exists", lambda name: False)
    return cli


def _setup(cli, monkeypatch, *args):
    pinned = hashlib.sha256(b"windows").hexdigest()
    monkeypatch.setattr(cli, "WINDOWS_ISO_SHA256", pinned)
    monkeypatch.setattr(sys, "argv", ["cli", "vm", "setup", "--skip-pull", *args])
    assert cli.main() == 1


def test_iso_with_another_hash_is_refused(cli):
    iso = cli.get_iso_path()
    assert cli.download_windows_iso(iso, "0" * 64) is False
    assert list(iso.parent.iterdir()) == []


def test_interrupted_iso_download_leaves_no_iso(cli, server, monkeypatch):  # noqa: F811
    monkeypatch.setattr(cli, "WINDOWS_ISO_URL", f"{server.url}/short")
    iso = cli.get_iso_path()
    assert cli.download_windows_iso(iso, "0" * 64) is False
    assert list(iso.parent.iterdir()) == []


def test_complete_iso_is_moved_into_place(cli):
    iso = cli.get_iso_path()
    assert cli.download_windows_iso(iso, hashlib.sha256(b"windows").hexdigest()) is True
    assert iso.read_bytes() == b"windows"
    assert list(iso.parent.iterdir()) == [iso]


def test_partial_iso_of_an_earlier_run_is_not_reused(cli, monkeypatch, capsys):
    iso = cli.get_iso_path()
    iso.parent.mkdir(parents=True)
    iso.write_bytes(b"wind")
    _setup(cli, monkeypatch)
    out = capsys.readouterr().out
    assert "incomplete" in out and "Using" not in out

    _setup(cli, monkeypatch, "--download-iso")
    assert iso.read_bytes() == b"windows"
    assert f"Using Windows ISO: {iso}" in capsys.readouterr().out


def test_own_iso_is_checked_when_a_hash_is_given(cli, monkeypatch, capsys, tmp_path):
    iso = tmp_path / "own.iso"
    iso.write_bytes(b"own")
    _setup(cli, monkeypatch, "--iso", str(iso), "--iso-sha256", "0" * 64)
    assert "Using" not in capsys.readouterr().out
    _setup(cli, monkeypatch, "--iso", str(iso), "--iso-sha256", hashlib.sha256(b"own").hexdigest())
    assert "Using Windows ISO" in capsys.readouterr().out
    with pytest.raises(SystemExit):
        _setup(cli, monkeypatch, "--iso-sha256", "")


def test_pinned_iso_is_a_fixed_build(waa):  # noqa: F811
    cli = waa.load("cli")
    assert re.fullmatch(r"[0-9a-f]{64}", cli.WINDOWS_ISO_SHA256)
    assert cli.WINDOWS_ISO_URL.endswith(".iso")


# ---------------------------------------------------------- images and guests


def test_every_guest_tool_is_pinned():
    tools = json.loads((VM_SETUP / "tools_config.json").read_text(encoding="utf-8"))
    for name, tool in tools.items():
        assert re.fullmatch(r"[0-9a-f]{64}", tool["sha256"]), name
        assert tool["mirrors"] and all(u.startswith("https://") for u in tool["mirrors"]), name
        assert not any("latest" in url for url in tool["mirrors"]), name


@pytest.mark.parametrize("name", ["setup.ps1", "setup-unified.ps1"])
def test_setup_scripts_only_use_the_verified_download(name):
    text = (VM_SETUP / name).read_text(encoding="utf-8")
    assert not re.search(r"Invoke-WebRequest|Invoke-RestMethod|Invoke-DownloadFile\s", text)
    calls = re.findall(r"= Invoke-DownloadFileFromAvailableMirrors (.*)", text)
    assert calls
    for call in calls:
        assert re.match(r"-mirrorUrls (\$\w+)\.mirrors -sha256 \1\.sha256 -outfile ", call), call


def test_nothing_is_piped_from_the_network_into_a_shell():
    text = "\n".join(p.read_text(encoding="utf-8") for p in INFRA.glob("Dockerfile*[!e]"))
    assert not re.search(r"(curl|wget)[^\n;&]*\|", text)
    downloads = re.findall(r"^\s*curl -", text, re.MULTILINE)
    assert len(downloads) == text.count("sha256sum -c") == 1


def _run_azcopy_step(tmp_path, sha256):
    """The Dockerfile's azcopy step, with a local archive and without apt-get."""
    dockerfile = (INFRA / "Dockerfile-WinArena").read_text(encoding="utf-8")
    [step] = re.findall(r"^RUN (set -eu;.*?[^\\])$", dockerfile, re.MULTILINE | re.DOTALL)
    bin_dir, stubs = tmp_path / "local-bin", tmp_path / "stubs"
    bin_dir.mkdir()
    stubs.mkdir()
    (tmp_path / "azcopy_linux_amd64_1").mkdir()
    (tmp_path / "azcopy_linux_amd64_1" / "azcopy").write_text("azcopy")
    subprocess.run(
        ["tar", "-czf", "azcopy.src", "azcopy_linux_amd64_1/azcopy"], cwd=tmp_path, check=True
    )
    for name, body in {
        "apt-get": "true",
        "curl": f'cp "{tmp_path}/azcopy.src" "$3"',
        "sha256sum": "exec shasum -a 256 -c -",
    }.items():
        (stubs / name).write_text(f"#!/bin/sh\n{body}\n")
        (stubs / name).chmod(0o755)
    paths = {"/usr/local/bin": str(bin_dir), "/tmp/": f"{tmp_path}/"}
    step = re.sub("|".join(map(re.escape, paths)), lambda match: paths[match.group(0)], step)
    actual = hashlib.sha256((tmp_path / "azcopy.src").read_bytes()).hexdigest()
    env = {
        "PATH": f"{stubs}:/usr/bin:/bin",
        "AZCOPY_VERSION": "1",
        "AZCOPY_SHA256": sha256 or actual,
    }
    result = subprocess.run(["sh", "-c", step], env=env, capture_output=True, text=True)
    return result, bin_dir / "azcopy"


@pytest.mark.skipif(not shutil.which("shasum"), reason="needs shasum")
def test_azcopy_step_refuses_another_archive(tmp_path):
    result, azcopy = _run_azcopy_step(tmp_path, "0" * 64)
    assert result.returncode != 0 and not azcopy.exists()


@pytest.mark.skipif(not shutil.which("shasum"), reason="needs shasum")
def test_azcopy_step_installs_the_pinned_archive(tmp_path):
    result, azcopy = _run_azcopy_step(tmp_path, None)
    assert result.returncode == 0, result.stderr
    assert azcopy.read_text() == "azcopy"


@pytest.mark.skipif(not shutil.which("shasum"), reason="needs shasum")
def test_azcopy_step_handles_tmp_in_workdir(tmp_path):
    workdir = tmp_path / "tmp" / "run"
    workdir.mkdir(parents=True)
    result, azcopy = _run_azcopy_step(workdir, None)
    assert result.returncode == 0, result.stderr
    assert azcopy.read_text() == "azcopy"


@pytest.mark.skipif(not shutil.which("pwsh"), reason="needs PowerShell")
def test_powershell_download_is_verified(tmp_path, server):  # noqa: F811
    (server.root / "good").write_bytes(b"good")
    (server.root / "bad").write_bytes(b"bad")
    with zipfile.ZipFile(server.root / "tool.zip", "w") as archive:
        archive.writestr("tool.exe", "tool")
    zipped = hashlib.sha256((server.root / "tool.zip").read_bytes()).hexdigest()
    good = hashlib.sha256(b"good").hexdigest()
    urls = f"'{server.url}/bad', '{server.url}/good'"
    script = f"""
        $ErrorActionPreference = 'Continue'
        Import-Module '{VM_SETUP / "setup-tools.psm1"}'
        function Try-It($name, $urls, $sha) {{
            $ok = Invoke-DownloadFileFromAvailableMirrors -mirrorUrls $urls -sha256 $sha -outfile "{tmp_path}/out/$name" 6>$null
            Write-Output "$name=$ok"
        }}
        Try-It 'fallback' @({urls}) '{good}'
        Try-It 'wrong' @('{server.url}/bad') '{good}'
        Try-It 'unpinned' @('{server.url}/good') ''
        $zip = @{{ mirrors = @('{server.url}/tool.zip'); sha256 = '{zipped}' }}
        $ok = Install-ExecutableFromZip -toolDetails $zip -executable 'tool.exe' -destination "{tmp_path}/out/bin/uv.exe" 6>$null
        Write-Output "zip=$ok"
        $zip.sha256 = '{good}'
        $ok = Install-ExecutableFromZip -toolDetails $zip -executable 'tool.exe' -destination "{tmp_path}/out/evil.exe" 6>$null
        Write-Output "badzip=$ok"
    """
    result = subprocess.run(
        ["pwsh", "-NoProfile", "-NonInteractive", "-Command", script],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.stdout.split() == [
        "fallback=True",
        "wrong=False",
        "unpinned=False",
        "zip=True",
        "badzip=False",
    ], result
    files = sorted(p.name for p in (tmp_path / "out").rglob("*") if p.is_file())
    assert files == ["fallback", "uv.exe"]
    assert (tmp_path / "out" / "fallback").read_bytes() == b"good"


@pytest.mark.skipif(not shutil.which("pwsh"), reason="needs PowerShell")
@pytest.mark.parametrize("name", ["setup.ps1", "setup-unified.ps1", "setup-tools.psm1"])
def test_powershell_scripts_parse(name):
    script = (
        "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile("
        f"'{VM_SETUP / name}', [ref]$null, [ref]$errors); $errors; exit $errors.Count"
    )
    result = subprocess.run(
        ["pwsh", "-NoProfile", "-NonInteractive", "-Command", script],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stdout


# ---------------------------------------------------------------- Azure Batch


class _Models(types.ModuleType):
    """``azure.batch.models``: every model keeps its arguments."""

    BatchErrorException = type("BatchErrorException", (Exception,), {})

    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)
        if name in (
            "CachingType",
            "StorageAccountType",
            "AutoUserScope",
            "ElevationLevel",
            "ComputeNodeFillType",
        ):
            return mock.MagicMock()
        return lambda **kwargs: SimpleNamespace(**kwargs)


@pytest.fixture
def azure_batch(monkeypatch):
    models = _Models("azure.batch.models")
    batch = types.ModuleType("azure.batch")
    batch.models, batch.BatchServiceClient = models, object
    auth = types.ModuleType("azure.batch.batch_auth")
    auth.SharedKeyCredentials = object
    blob = types.ModuleType("azure.storage.blob")
    blob.BlobServiceClient = blob.ContainerSasPermissions = blob.generate_container_sas = object
    for module in (types.ModuleType("azure"), batch, models, auth, blob):
        monkeypatch.setitem(sys.modules, module.__name__, module)
    monkeypatch.setitem(sys.modules, "azure.storage", types.ModuleType("azure.storage"))
    spec = importlib.util.spec_from_file_location(
        "run_azure_batch", INFRA / "scripts" / "run_azure_batch.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CONFIG = {
    "AZURE_STORAGE_ACCOUNT_NAME": "account",
    "AZURE_STORAGE_ACCOUNT_KEY": "key",
    "AZURE_STORAGE_CONTAINER_INPUT": "input",
    "AZURE_ACR_SERVER": "acr.example",
    "AZURE_ACR_USERNAME": "puller",
    "AZURE_ACR_PASSWORD": PASSWORD,
}


def _pool(azure_batch, image, config=CONFIG):
    client = mock.MagicMock()
    azure_batch.create_pool(client, "pool", "size", 1, image, config)
    return client.pool.add.call_args.args[0]


def test_registry_password_is_not_in_the_command_line(azure_batch):
    pool = _pool(azure_batch, "acr.example/winarena:latest")
    line = pool.start_task.command_line
    [encoded] = re.findall(r"echo (\S+) \| base64 -d", line)
    script = base64.b64decode(encoded).decode()
    for text in (line, script):
        assert PASSWORD not in text and "docker login" not in text
    assert "/var/lib/docker_new" in script

    [registry] = pool.virtual_machine_configuration.container_configuration.container_registries
    assert vars(registry) == {
        "registry_server": "acr.example",
        "user_name": "puller",
        "password": PASSWORD,
    }


@pytest.mark.parametrize("image", ["other.example/winarena", "acr.example.evil/winarena"])
def test_registry_password_only_goes_to_its_own_registry(azure_batch, image):
    pool = _pool(azure_batch, image)
    config = pool.virtual_machine_configuration.container_configuration
    assert config.container_registries is None


def test_missing_registry_password_is_an_error(azure_batch):
    config = {**CONFIG, "AZURE_ACR_PASSWORD": ""}
    with pytest.raises(ValueError, match="AZURE_ACR_PASSWORD"):
        _pool(azure_batch, "acr.example/winarena", config)


# --------------------------------------------------------------- safe parsing


def _load(path, monkeypatch, *stubs):
    for name in stubs:
        monkeypatch.setitem(sys.modules, name, mock.MagicMock())
    package = types.ModuleType("waa_stub")
    package.__path__ = []
    monkeypatch.setitem(sys.modules, "waa_stub", package)
    spec = importlib.util.spec_from_file_location("waa_stub.module", ADAPTER / "evaluators" / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_gnome_apps_are_parsed_not_evaluated(monkeypatch, tmp_path):
    check = _load("metrics/basic_os.py", monkeypatch).check_gnome_favorite_apps
    assert check("['a.desktop', 'b.desktop']", {"expected": ["b.desktop", "a.desktop"]}) == 1
    marker = tmp_path / "ran"
    with pytest.raises(ValueError):
        check(f"[open({str(marker)!r}, 'w').name]", {"expected": ["x"]})
    assert not marker.exists()


def test_png_names_are_parsed_not_evaluated(monkeypatch, tmp_path):
    get = _load("getters/fileexplorer.py", monkeypatch, "py7zr").get_all_png_file_names

    def run(first):
        output = f"File content: {first}\r\nPNG files: ['a.png']\r\nResult: true\r\n"
        response = {"status": "success", "output": output}
        env = SimpleNamespace(
            controller=SimpleNamespace(execute_python_command=lambda script: response)
        )
        return get(env, {"file_path": "f", "folder_path": "d"})

    assert run("['a.png']") == "true"
    marker = tmp_path / "ran"
    with pytest.raises(ValueError):
        run(f"[open({str(marker)!r}, 'w').name]")
    assert not marker.exists()


def test_yaml_cannot_construct_objects(monkeypatch, tmp_path):
    yaml = pytest.importorskip("yaml")
    general = _load(
        "metrics/general.py",
        monkeypatch,
        "lxml",
        "lxml.etree",
        "lxml.cssselect",
        "pdfplumber",
        "docx",
        "rapidfuzz",
        "waa_stub.utils",
    )
    general._match_value_to_rule = lambda value, rule: value == rule["ref"]
    path = tmp_path / "f.yaml"
    rules = {"expect": [{"key": ["a"], "ref": 1}]}
    path.write_text("a: 1\n")
    assert general.check_json(str(path), rules, is_yaml=True) == 1.0
    marker = tmp_path / "ran"
    path.write_text(f"a: !!python/object/apply:os.mkdir ['{marker}']\n")
    with pytest.raises(yaml.YAMLError):
        general.check_json(str(path), rules, is_yaml=True)
    assert not marker.exists()


def test_adapter_has_no_eval_or_unsafe_yaml():
    found = []
    for path in ADAPTER.rglob("*.py"):
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
            if isinstance(node, ast.Call):
                name = ast.unparse(node.func)
                if name in ("eval", "yaml.load", "yaml.unsafe_load", "yaml.full_load"):
                    found.append(f"{path.relative_to(ADAPTER)}:{node.lineno}: {name}")
    assert found == []

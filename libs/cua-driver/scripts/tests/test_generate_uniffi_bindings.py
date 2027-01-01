from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest


GENERATOR = Path(__file__).resolve().parents[1] / "generate-uniffi-bindings.mjs"


def _prepare_generator(
    tmp_path: Path, platform: str = "win32", layout: str = "default"
) -> tuple[Path, Path, dict[str, str], Path]:
    driver = tmp_path / "repo with spaces" / "libs" / "cua-driver"
    script = driver / "scripts" / GENERATOR.name
    script.parent.mkdir(parents=True)
    shutil.copyfile(GENERATOR, script)
    rust = driver / "rust"
    target = rust / "target" if layout == "default" else tmp_path / "configured output"
    library_name = {
        "darwin": "libcua_driver_sdk.dylib",
        "linux": "libcua_driver_sdk.so",
        "win32": "cua_driver_sdk.dll",
    }[platform]
    library = target / "release" / library_name
    library.parent.mkdir(parents=True)
    library.touch()
    # A stale default library must never win over this build's reported artifact.
    stale = rust / "target" / "release" / library_name
    stale.parent.mkdir(parents=True, exist_ok=True)
    stale.write_text("stale library", encoding="utf-8")
    manifest = (
        driver
        / "typescript"
        / "node_modules"
        / "uniffi-bindgen-react-native"
        / "crates"
        / "ubrn_cli"
        / "Cargo.toml"
    )
    manifest.parent.mkdir(parents=True)
    manifest.touch()
    # Keep the old launcher present: regression must fail on dispatch, not setup.
    launcher = driver / "typescript" / "node_modules" / ".bin" / "ubrn.cmd"
    launcher.parent.mkdir(parents=True)
    launcher.touch()
    calls = tmp_path / "calls.jsonl"
    preload = tmp_path / "intercept.mjs"
    preload.write_text(
        r"""
import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { appendFileSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { syncBuiltinESMExports } from "node:module";

const realSpawnSync = childProcess.spawnSync;
Object.defineProperty(process, "platform", { value: process.env.CUA_TEST_PLATFORM });
childProcess.spawnSync = (command, args, options) => {
  assert.equal(command, "cargo", "never launch an npm .cmd through spawnSync");
  assert.equal(options.shell, undefined, "generator must preserve argument boundaries");
  appendFileSync(process.env.CUA_TEST_CALLS, JSON.stringify({ command, args, cwd: options.cwd }) + "\n");
  if (args[0] === "build") {
    if (process.env.CUA_TEST_MODE === "spawn-error") {
      return { status: null, error: new Error("test Cargo executable unavailable") };
    }
    if (process.env.CUA_TEST_REAL_CARGO === "1") {
      return realSpawnSync(command, args, options);
    }
    const artifact = {
      reason: "compiler-artifact",
      target: { name: "cua_driver_sdk", crate_types: ["cdylib", "rlib"] },
      filenames: [process.env.CUA_TEST_LIBRARY.replace(/\.[^.]+$/, ".rlib"), process.env.CUA_TEST_LIBRARY],
      fresh: process.env.CUA_TEST_MODE === "cached",
    };
    const unrelated = { ...artifact, target: { name: "dependency", crate_types: ["cdylib"] } };
    const rlibOnly = { ...artifact, target: { name: "cua_driver_sdk", crate_types: ["rlib"] } };
    let messages = [unrelated, rlibOnly, artifact, { reason: "build-finished", success: true }];
    if (process.env.CUA_TEST_MODE === "no-artifact") messages = [];
    if (process.env.CUA_TEST_MODE === "ambiguous") {
      messages.push({ ...artifact, filenames: [process.env.CUA_TEST_LIBRARY + ".other.dll"] });
    }
    let stdout = messages.map(message => JSON.stringify(message)).join("\n") + "\n";
    if (process.env.CUA_TEST_MODE === "noisy") {
      stdout = "hello from a proc macro\n" + stdout + "proc macro finished\n";
    }
    return {
      status: process.env.CUA_TEST_MODE === "signalled" ? null
        : process.env.CUA_TEST_MODE === "failed" ? 1 : 0,
      signal: process.env.CUA_TEST_MODE === "signalled" ? "SIGTERM" : null,
      stdout: process.env.CUA_TEST_MODE === "malformed" ? "{invalid JSON}\n" : stdout,
    };
  }
  assert.equal(args[args.indexOf("--library") + 1], process.env.CUA_TEST_LIBRARY);
  if (args.includes("--ts-dir")) {
    const output = args[args.indexOf("--ts-dir") + 1];
    mkdirSync(output, { recursive: true });
    writeFileSync(join(output, "cua_driver_sdk-ffi.ts"), 'import lib from "@ubjs/node";\r\n');
    writeFileSync(join(output, "cua_driver_contract-ffi.ts"), 'import lib from "@ubjs/node";\r\nconst options = { crateName: "cua_driver_contract" };\r\n');
    writeFileSync(join(output, "index.ts"), 'export * from "./cua_driver_sdk";  \r\n');
  } else if (args.includes("--out-dir")) {
    const output = args[args.indexOf("--out-dir") + 1];
    mkdirSync(output, { recursive: true });
    writeFileSync(join(output, "cua_driver_sdk.py"), 'def _uniffi_future_dropped_callback(handle):\r\n    eventloop.call_soon(_uniffi_cancel_task, task)  \r\n' + (process.env.CUA_TEST_PYTHON_EXTRA ?? ""));
    writeFileSync(join(output, "cua_driver_contract.py"),
      Array(5).fill("effect:typing.Optional[CursorEffectSetting]\r\n").join("") +
      Array(2).fill("        if value == CursorEffectSetting.ON:\r\n").join(""));
  }
  return { status: 0 };
};
syncBuiltinESMExports();
""",
        encoding="utf-8",
    )
    environment = os.environ.copy()
    for name in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_TARGET"):
        environment.pop(name, None)
    environment["CUA_TEST_CALLS"] = str(calls)
    environment["CUA_TEST_LIBRARY"] = str(library)
    environment["CUA_TEST_PLATFORM"] = platform
    environment["NODE_OPTIONS"] = f'--import="{preload.as_uri()}"'
    # os.tmpdir() reads TEMP once process.platform reports win32.
    environment["TEMP"] = str(tmp_path)
    return script, library, environment, calls


def _run_generator(
    script: Path, environment: dict[str, str], *arguments: str
) -> subprocess.CompletedProcess:
    node = shutil.which("node")
    if node is None:
        pytest.skip("Node.js is required to exercise the binding generator")
    return subprocess.run(
        [node, str(script), *arguments],
        env=environment,
        text=True,
        capture_output=True,
        check=False,
        timeout=30,
    )


def test_windows_generator_preserves_paths_and_canonical_normalization(tmp_path: Path) -> None:
    script, library, environment, calls = _prepare_generator(tmp_path)
    for arguments in ([], ["--check"]):
        result = _run_generator(script, environment, *arguments)
        assert result.returncode == 0, result.stdout + result.stderr

    driver = script.parent.parent
    manifest = (
        driver
        / "typescript"
        / "node_modules"
        / "uniffi-bindgen-react-native"
        / "crates"
        / "ubrn_cli"
        / "Cargo.toml"
    )
    invocations = [json.loads(line) for line in calls.read_text().splitlines()]
    assert len(invocations) == 6
    typescript = invocations[2]
    assert typescript["cwd"] == str(driver / "rust")
    assert typescript["args"][:9] == [
        "run",
        "--quiet",
        "--manifest-path",
        str(manifest),
        "--",
        "generate",
        "napi",
        "bindings",
        "--library",
    ]
    assert typescript["args"][9] == str(library)
    assert typescript["args"][-4:] == [
        "--lib-package-base",
        "@trycua/cua-driver",
        "--lib-node-triple",
        "--no-format",
    ]
    native = driver / "typescript" / "src" / "native"
    assert (native / "index.ts").read_text() == 'export * from "./cua_driver_sdk.js";\n'
    assert (
        native / "cua_driver_sdk-ffi.ts"
    ).read_text() == 'import lib from "./node-runtime.js";\n'
    assert 'crateName: "cua_driver_sdk"' in (native / "cua_driver_contract-ffi.ts").read_text()
    python = driver / "python" / "src" / "cua_driver" / "_native.py"
    assert "eventloop.call_soon_threadsafe(_uniffi_cancel_task, task)" in python.read_text()


# The writer emitted by the pinned UniFFI 0.31 Python template.
UNIFFI_BUFFER_WRITER = """\
class _UniffiRustBufferBuilder:
    @contextlib.contextmanager
    def _reserve(self, num_bytes):
        if self.rbuf.len + num_bytes > self.rbuf.capacity:
            self.rbuf = _UniffiRustBuffer.reserve(self.rbuf, num_bytes)
        yield None
        self.rbuf.len += num_bytes

    def _pack_into(self, size, format, value):
        with self._reserve(size):
            # XXX TODO: I feel like I should be able to use `struct.pack_into` here but can't figure it out.
            for i, byte in enumerate(struct.pack(format, value)):
                self.rbuf.data[self.rbuf.len + i] = byte

    def write(self, value):
        with self._reserve(len(value)):
            for i, byte in enumerate(value):
                self.rbuf.data[self.rbuf.len + i] = byte
"""


def test_python_buffer_writes_are_bulk_copies(tmp_path: Path) -> None:
    script, _, environment, _ = _prepare_generator(tmp_path)
    environment["CUA_TEST_PYTHON_EXTRA"] = UNIFFI_BUFFER_WRITER
    result = _run_generator(script, environment)
    assert result.returncode == 0, result.stdout + result.stderr
    python = script.parent.parent / "python" / "src" / "cua_driver" / "_native.py"
    source = python.read_text()
    assert "ctypes.memmove(" in source
    assert "for i, byte in enumerate(" not in source


def test_changed_python_buffer_template_is_rejected(tmp_path: Path) -> None:
    script, _, environment, _ = _prepare_generator(tmp_path)
    environment["CUA_TEST_PYTHON_EXTRA"] = UNIFFI_BUFFER_WRITER.replace("yield None", "yield")
    result = _run_generator(script, environment)
    assert result.returncode != 0
    assert "unexpected UniFFI template" in result.stderr


@pytest.mark.parametrize("platform", ["darwin", "linux", "win32"])
@pytest.mark.parametrize("mode", ["fresh", "cached", "noisy"])
def test_both_generators_use_the_reported_artifact(
    tmp_path: Path, platform: str, mode: str
) -> None:
    script, library, environment, calls = _prepare_generator(tmp_path, platform, "custom")
    environment["CUA_TEST_MODE"] = mode
    result = _run_generator(script, environment)
    assert result.returncode == 0, result.stdout + result.stderr
    assert "Generated UniFFI bindings." in result.stdout
    invocations = [json.loads(line) for line in calls.read_text().splitlines()]
    assert "--message-format=json-render-diagnostics" in invocations[0]["args"]
    assert [call["args"][call["args"].index("--library") + 1] for call in invocations[1:]] == [
        str(library),
        str(library),
    ]


@pytest.mark.parametrize(
    "mode",
    [
        "failed",
        "spawn-error",
        "signalled",
        "no-artifact",
        "ambiguous",
        "malformed",
        "missing-library",
    ],
)
def test_bad_build_never_falls_back_to_a_stale_library(tmp_path: Path, mode: str) -> None:
    script, library, environment, calls = _prepare_generator(tmp_path, layout="custom")
    environment["CUA_TEST_MODE"] = mode
    if mode == "missing-library":
        library.unlink()
    result = _run_generator(script, environment)
    assert result.returncode != 0
    if mode == "malformed":
        assert "SyntaxError" in result.stderr
    assert len(calls.read_text().splitlines()) == 1
    assert not (script.parent.parent / "python" / "src").exists()
    assert not (script.parent.parent / "typescript" / "src").exists()


@pytest.mark.parametrize(
    "layout",
    [
        "default",
        "config",
        "relative-config",
        "absolute-env",
        "relative-env",
        "build-env",
        "env-over-config",
        "target-triple",
    ],
)
def test_real_cargo_build_selects_the_library_it_just_produced(tmp_path: Path, layout: str) -> None:
    if shutil.which("cargo") is None:
        pytest.skip("Cargo is required for the dependency-free build fixture")
    if sys.platform not in ("darwin", "linux", "win32"):
        pytest.skip("fixture expects a supported host dynamic-library extension")
    script, library, environment, calls = _prepare_generator(tmp_path, sys.platform, layout)
    library.unlink()
    # Cargo canonicalizes the fixture's /var path to /private/var on macOS.
    library = library.resolve()
    environment["CUA_TEST_LIBRARY"] = str(library)
    rust = script.parent.parent / "rust"
    (rust / "src").mkdir()
    (rust / "src/lib.rs").write_text("pub fn fixture() -> u32 { 42 }\n", encoding="utf-8")
    (rust / "Cargo.toml").write_text(
        '[package]\nname="cua-driver-sdk"\nversion="0.0.0"\nedition="2021"\n'
        '[lib]\ncrate-type=["cdylib"]\n',
        encoding="utf-8",
    )
    # Keep this integration offline and independent of the user's Cargo config.
    cargo_home = tmp_path / "cargo home"
    cargo_home.mkdir()
    environment["CARGO_HOME"] = str(cargo_home)
    environment["CARGO_NET_OFFLINE"] = "true"
    environment["CUA_TEST_REAL_CARGO"] = "1"
    for name in (
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
    ):
        environment.pop(name, None)
    if layout in ("config", "relative-config", "env-over-config"):
        (rust / ".cargo").mkdir()
        configured = (
            os.path.relpath(library.parent.parent, rust)
            if layout == "relative-config"
            else str(tmp_path / "wrong config output")
            if layout == "env-over-config"
            else str(library.parent.parent)
        )
        (rust / ".cargo/config.toml").write_text(
            "[build]\ntarget-dir=" + json.dumps(configured) + "\n",
            encoding="utf-8",
        )
        if layout == "env-over-config":
            environment["CARGO_TARGET_DIR"] = str(library.parent.parent)
    elif layout == "absolute-env":
        environment["CARGO_TARGET_DIR"] = str(library.parent.parent)
    elif layout == "relative-env":
        environment["CARGO_TARGET_DIR"] = os.path.relpath(library.parent.parent, rust)
    elif layout == "build-env":
        environment["CARGO_BUILD_TARGET_DIR"] = str(library.parent.parent)
    if layout == "target-triple":
        version = subprocess.check_output(["rustc", "-vV"], env=environment, text=True)
        triple = next(
            line.removeprefix("host: ")
            for line in version.splitlines()
            if line.startswith("host: ")
        )
        environment["CARGO_BUILD_TARGET"] = triple
        environment["CARGO_TARGET_DIR"] = str(library.parent.parent)
        library = library.parent.parent / triple / "release" / library.name
        environment["CUA_TEST_LIBRARY"] = str(library)
    locked = subprocess.run(
        ["cargo", "generate-lockfile", "--offline"],
        cwd=rust,
        env=environment,
        text=True,
        capture_output=True,
        check=False,
        timeout=30,
    )
    assert locked.returncode == 0, locked.stdout + locked.stderr
    for arguments in ([], ["--check"]):
        result = _run_generator(script, environment, *arguments)
        assert result.returncode == 0, result.stdout + result.stderr
    assert library.is_file()
    assert len(calls.read_text().splitlines()) == 6

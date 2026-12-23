"""Contract tests for libs/cua/scripts/build-node-runtime.mjs."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

try:
    import tomllib
except ImportError:  # pragma: no cover - Python < 3.11
    tomllib = None


SCRIPTS_DIR = Path(__file__).resolve().parents[1]
BUILDER = SCRIPTS_DIR / "build-node-runtime.mjs"
CACHE_RS = SCRIPTS_DIR / "node-runtime-trampoline-cache.rs"
REAL_LOCKFILE = SCRIPTS_DIR / "node-runtime-Cargo.lock"

FAKE_REGISTER_RS = """\
fn register() {
    let alloc_module = Arc::clone(&module);
    let alloc_fn = old_alloc;
    result.set_named_property("rustbuffer_alloc", alloc_fn)?;
    let free_module = Arc::clone(&module);
    let free_fn = old_free;
    result.set_named_property("rustbuffer_free", free_fn)?;
    let capacity_symbol = Arc::new(unsafe { CapacitySymbol::new(env.raw())? });
        let cap_sym_for_call = Arc::clone(&capacity_symbol);
        call(
                &cap_sym_for_call,
        );
}
"""

FAKE_CALL_RS = """\
fn dispatch(
    has_rust_call_status: bool,
    capacity_symbol: &CapacitySymbol,
) -> Result<JsUnknown> {
                let js_fn = unsafe { napi::JsFunction::from_raw(env.raw(), js_val.raw())? };
                let user_data = callback::create_callback_user_data(env, js_fn, cb_name, module)?;
                let fn_ptr = module
                    .make_callback_trampoline(
                        cb_name,
                        callback::on_js_thread,
                        callback::dispatch_to_js_thread,
                        callback::is_js_thread,
                        user_data,
                    )
                    .map_err(core_err)?;
                slot::write_pointer(slot, fn_ptr);
    rust_buffer_to_js_uint8array_handoff(env, *rb, capacity_symbol)
}

fn rust_buffer_to_js_uint8array_handoff(
    env: &napi::Env,
    rb: RustBufferC,
    capacity_symbol: &CapacitySymbol,
) -> Result<JsUnknown> {
    // Empty RustBuffer (capacity == 0 or null data): no allocation to alias,
    Ok(unsafe { JsUnknown::from_raw(raw_env, typedarray)? })
}
"""

FAKE_CALLBACK_RS = "pub(crate) mod vtable;\n"

PINNED_LOCKFILE = '# pinned lockfile\nversion = 4\n[[package]]\nname = "uniffi-runtime-napi"\n'
STALE_UPSTREAM_LOCKFILE = "# stale upstream lockfile\nversion = 3\n"

PRELOAD_JS = r"""
import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { syncBuiltinESMExports } from "node:module";

const behavior = JSON.parse(process.env.CUA_TEST_CARGO_BEHAVIOR || "{}");
childProcess.spawnSync = (command, args, options = {}) => {
  assert.equal(command, "cargo", "builder must invoke cargo directly");
  assert.equal(options.shell, undefined, "builder must not invoke cargo through a shell");
  const manifestIndex = args.indexOf("--manifest-path");
  assert.ok(manifestIndex >= 0 && args[manifestIndex + 1], "expected --manifest-path");
  const manifestPath = args[manifestIndex + 1];
  const napiDir = dirname(manifestPath);
  const targetDirIndex = args.indexOf("--target-dir");
  const targetDirArg = targetDirIndex >= 0 ? args[targetDirIndex + 1] : null;
  const stagedLockPath = join(napiDir, "Cargo.lock");
  const record = {
    command,
    args,
    napiDir,
    targetDirArg,
    rustflags: options.env?.RUSTFLAGS ?? null,
    stagedLockExists: existsSync(stagedLockPath),
    stagedLock: existsSync(stagedLockPath) ? readFileSync(stagedLockPath, "utf8") : null,
    stdio: options.stdio ?? null,
  };
  appendFileSync(process.env.CUA_TEST_CALLS, JSON.stringify(record) + "\n");

  if (behavior.stderr) {
    process.stderr.write(behavior.stderr);
  }
  if (behavior.status && behavior.status !== 0) {
    return { status: behavior.status, signal: null };
  }
  if (args[0] === "build" && behavior.writeArtifact !== false) {
    const targetIndex = args.indexOf("--target");
    const target = targetIndex >= 0 ? args[targetIndex + 1] : null;
    const baseTargetDir = targetDirArg ?? join(napiDir, "target");
    const targetDir = target
      ? join(baseTargetDir, target, "release")
      : join(baseTargetDir, "release");
    mkdirSync(targetDir, { recursive: true });
    const artifact = target?.endsWith("-pc-windows-msvc")
      ? "uniffi_runtime_napi.dll"
      : "libuniffi_runtime_napi.so";
    writeFileSync(join(targetDir, artifact), "fake-node-addon");
  } else if (args[0] === "generate-lockfile" && behavior.writeGeneratedLock !== false) {
    writeFileSync(stagedLockPath, behavior.generatedLock ?? "version = 4\n", "utf8");
  }
  return { status: 0, signal: null };
};
syncBuiltinESMExports();
"""


def _node() -> str:
    node = shutil.which("node")
    if node is None:
        pytest.fail("Node.js is required to exercise build-node-runtime.mjs")
    return node


def _setup_fixture(
    tmp_path: Path,
    *,
    include_lockfile: bool = True,
    upstream_lockfile: str | None = None,
) -> dict[str, Path]:
    cua = tmp_path / "repo" / "libs" / "cua"
    scripts = cua / "scripts"
    scripts.mkdir(parents=True)
    script = scripts / BUILDER.name
    shutil.copyfile(BUILDER, script)
    shutil.copyfile(CACHE_RS, scripts / CACHE_RS.name)
    lockfile = scripts / "node-runtime-Cargo.lock"
    if include_lockfile:
        lockfile.write_text(PINNED_LOCKFILE, encoding="utf-8", newline="\n")

    ts = cua / "typescript"
    ts.mkdir(parents=True)
    (ts / "package.json").write_text(
        json.dumps({"devDependencies": {"uniffi-bindgen-react-native": "0.31.0-3"}}),
        encoding="utf-8",
    )

    ubrn = ts / "node_modules" / "uniffi-bindgen-react-native"
    (ubrn / "runtimes" / "core" / "src").mkdir(parents=True)
    (ubrn / "runtimes" / "core" / "Cargo.toml").write_text(
        '[package]\nname = "uniffi-runtime-core"\nversion = "0.1.0"\n',
        encoding="utf-8",
    )
    (ubrn / "runtimes" / "napi" / "src" / "register").mkdir(parents=True)
    (ubrn / "runtimes" / "napi" / "src" / "call").mkdir(parents=True)
    (ubrn / "runtimes" / "napi" / "src" / "callback").mkdir(parents=True)
    (ubrn / "runtimes" / "napi" / "Cargo.toml").write_text(
        '[package]\nname = "uniffi-runtime-napi"\nversion = "0.1.0"\n',
        encoding="utf-8",
    )
    (ubrn / "runtimes" / "napi" / "src" / "register" / "mod.rs").write_text(FAKE_REGISTER_RS, encoding="utf-8")
    (ubrn / "runtimes" / "napi" / "src" / "call" / "mod.rs").write_text(FAKE_CALL_RS, encoding="utf-8")
    (ubrn / "runtimes" / "napi" / "src" / "callback" / "mod.rs").write_text(FAKE_CALLBACK_RS, encoding="utf-8")
    (ubrn / "package.json").write_text(json.dumps({"version": "0.31.0-3"}), encoding="utf-8")
    if upstream_lockfile is not None:
        (ubrn / "runtimes" / "napi" / "Cargo.lock").write_text(upstream_lockfile, encoding="utf-8")

    preload = tmp_path / "intercept.mjs"
    preload.write_text(PRELOAD_JS, encoding="utf-8")
    calls = tmp_path / "calls.jsonl"
    stage = tmp_path / "stage"
    stage.mkdir()
    return {
        "cua": cua,
        "script": script,
        "lockfile": lockfile,
        "preload": preload,
        "calls": calls,
        "stage": stage,
        "output": tmp_path / "out" / "cua_node_runtime.node",
    }


def _run(
    fixture: dict[str, Path],
    args: list[str],
    behavior: dict | None = None,
    extra_env: dict[str, str] | None = None,
) -> tuple[subprocess.CompletedProcess[str], list[dict]]:
    env = os.environ.copy()
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_TARGET_DIR", None)
    env["CUA_TEST_CALLS"] = str(fixture["calls"])
    env["CUA_TEST_CARGO_BEHAVIOR"] = json.dumps(behavior or {})
    env["TMPDIR"] = str(fixture["stage"])
    env["TEMP"] = str(fixture["stage"])
    env["TMP"] = str(fixture["stage"])
    if extra_env:
        env.update(extra_env)
    result = subprocess.run(
        [_node(), "--import", fixture["preload"].as_uri(), str(fixture["script"]), *args],
        env=env,
        text=True,
        capture_output=True,
        check=False,
        timeout=15,
    )
    if fixture["calls"].exists():
        calls = [json.loads(line) for line in fixture["calls"].read_text(encoding="utf-8").splitlines() if line]
    else:
        calls = []
    return result, calls


def test_build_copies_lockfile_and_passes_locked(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path, upstream_lockfile=STALE_UPSTREAM_LOCKFILE)
    result, calls = _run(
        fixture,
        ["--output", str(fixture["output"]), "--target", "x86_64-pc-windows-msvc"],
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert len(calls) == 1
    call = calls[0]
    assert call["args"][:4] == ["build", "--release", "--locked", "--manifest-path"]
    assert call["args"][5] == "--target-dir"
    assert Path(call["targetDirArg"]) == Path(call["napiDir"]) / "target"
    assert call["args"][-2:] == ["--target", "x86_64-pc-windows-msvc"]
    assert call["stagedLockExists"] is True
    assert call["stagedLock"] == PINNED_LOCKFILE
    assert call["rustflags"] == "-C target-feature=+crt-static"
    assert fixture["output"].read_text(encoding="utf-8") == "fake-node-addon"
    assert list(fixture["stage"].iterdir()) == []


def test_build_respects_cargo_target_dir(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path)
    shared_target = tmp_path / "shared-target"
    result, calls = _run(
        fixture,
        ["--output", str(fixture["output"])],
        extra_env={"CARGO_TARGET_DIR": str(shared_target)},
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert len(calls) == 1
    call = calls[0]
    assert "--locked" in call["args"]
    assert Path(call["targetDirArg"]) == shared_target.resolve()
    assert fixture["output"].read_text(encoding="utf-8") == "fake-node-addon"
    assert (shared_target / "release" / "libuniffi_runtime_napi.so").is_file()
    assert list(fixture["stage"].iterdir()) == []


def test_build_fails_without_invoking_cargo_when_lockfile_missing(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path, include_lockfile=False, upstream_lockfile=STALE_UPSTREAM_LOCKFILE)
    result, calls = _run(fixture, ["--output", str(fixture["output"])])
    assert result.returncode != 0
    assert "missing pinned Node runtime lockfile" in result.stderr
    assert "--update-lockfile" in result.stderr
    assert calls == []
    assert not fixture["output"].exists()
    assert list(fixture["stage"].iterdir()) == []


def test_build_fails_without_unlocked_fallback_when_lockfile_outdated(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path)
    result, calls = _run(
        fixture,
        ["--output", str(fixture["output"])],
        behavior={"status": 101, "stderr": "error: the lock file Cargo.lock needs to be updated\n"},
    )
    assert result.returncode != 0
    assert "--update-lockfile" in result.stderr
    assert len(calls) == 1
    assert "--locked" in calls[0]["args"]
    assert not fixture["output"].exists()
    assert fixture["lockfile"].read_text(encoding="utf-8") == PINNED_LOCKFILE
    assert list(fixture["stage"].iterdir()) == []


def test_check_copies_lockfile_and_runs_locked_metadata(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path, upstream_lockfile=STALE_UPSTREAM_LOCKFILE)
    result, calls = _run(fixture, ["--check"])
    assert result.returncode == 0, result.stdout + result.stderr
    assert "verified node-runtime-Cargo.lock" in result.stdout
    assert len(calls) == 1
    call = calls[0]
    assert call["args"][:5] == ["metadata", "--locked", "--format-version", "1", "--manifest-path"]
    assert call["stdio"] == ["ignore", "ignore", "inherit"]
    assert call["stagedLock"] == PINNED_LOCKFILE
    assert fixture["lockfile"].read_bytes() == PINNED_LOCKFILE.encode("utf-8")
    assert list(fixture["stage"].iterdir()) == []


def test_check_fails_when_lockfile_missing(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path, include_lockfile=False)
    result, calls = _run(fixture, ["--check"])
    assert result.returncode != 0
    assert "missing pinned Node runtime lockfile" in result.stderr
    assert "--update-lockfile" in result.stderr
    assert calls == []
    assert list(fixture["stage"].iterdir()) == []


def test_check_fails_when_lockfile_outdated_without_modifying_file(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path)
    result, calls = _run(
        fixture,
        ["--check"],
        behavior={"status": 101, "stderr": "error: the lock file Cargo.lock needs to be updated\n"},
    )
    assert result.returncode != 0
    assert "--update-lockfile" in result.stderr
    assert len(calls) == 1
    assert "--locked" in calls[0]["args"]
    assert fixture["lockfile"].read_bytes() == PINNED_LOCKFILE.encode("utf-8")
    assert list(fixture["stage"].iterdir()) == []


def test_update_lockfile_ignores_stale_upstream_lock_and_writes_lf(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path, include_lockfile=False, upstream_lockfile=STALE_UPSTREAM_LOCKFILE)
    generated = '# fresh\r\nversion = 4\r\n[[package]]\r\nname = "uniffi-runtime-napi"\r\n'
    result, calls = _run(fixture, ["--update-lockfile"], behavior={"generatedLock": generated})
    assert result.returncode == 0, result.stdout + result.stderr
    assert "updated node-runtime-Cargo.lock" in result.stdout
    assert len(calls) == 1
    assert calls[0]["args"][:2] == ["generate-lockfile", "--manifest-path"]
    assert calls[0]["stagedLockExists"] is False
    assert fixture["lockfile"].read_bytes() == generated.replace("\r\n", "\n").encode("utf-8")
    assert list(fixture["stage"].iterdir()) == []


def test_update_lockfile_preserves_existing_file_on_cargo_failure(tmp_path: Path) -> None:
    fixture = _setup_fixture(tmp_path)
    result, calls = _run(fixture, ["--update-lockfile"], behavior={"status": 101})
    assert result.returncode != 0
    assert len(calls) == 1
    assert fixture["lockfile"].read_bytes() == PINNED_LOCKFILE.encode("utf-8")
    assert list(fixture["stage"].iterdir()) == []


@pytest.mark.parametrize(
    "bad_args",
    [
        [],
        ["--output"],
        ["--output", "--target", "x86_64-unknown-linux-gnu"],
        ["--output", "out.node", "--target"],
        ["--output", "a.node", "--output", "b.node"],
        ["--output", "out.node", "--target", "a", "--target", "b"],
        ["--output", "out.node", "--check"],
        ["--output", "out.node", "--update-lockfile"],
        ["--check", "--update-lockfile"],
        ["--check", "--target", "aarch64-apple-darwin"],
        ["--update-lockfile", "--target", "aarch64-apple-darwin"],
        ["--unknown"],
    ],
)
def test_cli_rejects_invalid_arguments(tmp_path: Path, bad_args: list[str]) -> None:
    fixture = _setup_fixture(tmp_path)
    result, calls = _run(fixture, bad_args)
    assert result.returncode != 0
    assert "usage: build-node-runtime.mjs" in result.stderr
    assert calls == []


@pytest.mark.parametrize("flag", ["--help", "-h"])
def test_cli_help_exits_zero(tmp_path: Path, flag: str) -> None:
    fixture = _setup_fixture(tmp_path, include_lockfile=False)
    result, calls = _run(fixture, [flag])
    assert result.returncode == 0
    assert "usage: build-node-runtime.mjs" in result.stdout
    assert calls == []


def test_checked_in_lockfile_is_present_and_well_formed() -> None:
    assert REAL_LOCKFILE.is_file(), f"missing {REAL_LOCKFILE}"
    raw = REAL_LOCKFILE.read_bytes()
    assert b"\r\n" not in raw, "node-runtime-Cargo.lock must use LF line endings"
    text = raw.decode("utf-8")
    assert "version = 4\n" in text
    for required in ("uniffi-runtime-napi", "uniffi-runtime-core", "napi", "libffi-sys"):
        assert f'name = "{required}"' in text
    if tomllib is not None:
        parsed = tomllib.loads(text)
        assert parsed["version"] == 4
        packages = parsed["package"]
        by_name = {pkg["name"]: pkg for pkg in packages}
        assert {"uniffi-runtime-napi", "uniffi-runtime-core", "napi", "libffi-sys"} <= set(by_name)
        for pkg in packages:
            if pkg.get("source", "").startswith("registry+"):
                assert pkg.get("checksum"), f"missing checksum for registry crate {pkg['name']}"

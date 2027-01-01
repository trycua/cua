import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest
import yaml


ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = ROOT / ".github/workflows/e2e-rust-windows.yml"


def matrix_summary_script() -> str:
    workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    steps = workflow["jobs"]["summary"]["steps"]
    return next(step["run"] for step in steps if step.get("name") == "Publish matrix summary")


def test_canonical_certification_is_fail_closed_and_github_hosted() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    certification = workflow.split("\n  certify:\n", 1)[1]

    # Manual dispatches and stable-tag release-gate calls both certify.
    assert "if: success() && inputs.lane == 'all'" in certification
    assert "windows-latest|windows-2022|windows-2025" in certification
    assert "class=github-hosted" in certification


def test_release_gate_call_matches_dispatch_and_ignores_caller_artifacts() -> None:
    workflow = WORKFLOW.read_text(encoding="utf-8")
    trigger = workflow.split("\npermissions:", 1)[0]
    call, dispatch = trigger.split("  workflow_call:\n", 1)[1].split("  workflow_dispatch:\n", 1)
    for name in ("ref:", "runner:", "lane:"):
        assert name in call
        assert name in dispatch
    assert 'default: "windows-latest"' in call
    assert "github.event.inputs" not in workflow
    assert "pattern: rust-windows-*" in workflow


def test_video_ownership_accepts_trajectory_rows_under_strict_mode(tmp_path: Path) -> None:
    runner = (ROOT / "scripts/ci/windows/run-rust-e2e.ps1").read_text(encoding="utf-8")
    start = runner.index("    $ownedVideos = @{}")
    ownership = runner[start:runner.index("    foreach ($video in $videos)", start)]
    assert "$result.evidence.video" not in ownership
    assert "$ownedVideos.ContainsKey($relative)" in runner
    if not shutil.which("pwsh"):
        pytest.skip("PowerShell is installed on hosted runners")
    rows = [
        {"evidence": {"trajectory": "recordings/first/trajectory.json"}},
        {"evidence": {"video": None}},
        {"evidence": {"video": r"recordings\retry\recording.mp4"}},
    ]
    (tmp_path / "results.jsonl").write_text(
        "".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8"
    )
    script = """
        Set-StrictMode -Version Latest
        $ErrorActionPreference = "Stop"
        $resultsPath = "results.jsonl"
    """ + ownership + """
        if ($ownedVideos.Count -ne 1 -or !$ownedVideos.ContainsKey("recordings/retry/recording.mp4")) {
            throw "Expected exactly the recorded retry to own a clip"
        }
    """
    subprocess.run(["pwsh", "-NoProfile", "-NonInteractive", "-Command", script],
                   cwd=tmp_path, check=True)


def test_matrix_summary_recovers_results_when_lane_summary_is_missing(tmp_path: Path) -> None:
    artifact = tmp_path / "artifacts/rust-windows-native-wpf"
    artifact.mkdir(parents=True)
    web = tmp_path / "artifacts/rust-windows-native-webview2-winui3/recordings"
    web.mkdir(parents=True)
    (web / "recording.mp4").touch()
    for shard in ("electron", "tauri"):
        recordings = tmp_path / f"artifacts/rust-windows-shared-{shard}/recordings"
        recordings.mkdir(parents=True)
        (recordings / "recording.mp4").touch()
    records = [
        {
            "cell_id": "windows-wpf-click",
            "test_status": "fail",
            "observed_behavior": "error",
            "message": "fixture stopped | unexpectedly",
            "evidence": {"video": "recordings/windows-wpf-click/recording.mp4"},
        },
        {
            "cell_id": "windows-wpf-snapshot",
            "test_status": "pass",
            "observed_behavior": "delivered",
            "message": "",
            "evidence": {},
        },
    ]
    (artifact / "results.jsonl").write_text(
        "".join(json.dumps(record) + "\n" for record in records), encoding="utf-8"
    )

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    gh = bin_dir / "gh"
    gh.write_text(
        "#!/usr/bin/env bash\n"
        'printf \'%s\\n\' \'{"artifacts":[{"name":"rust-windows-native-wpf","id":1234}]}\'\n',
        encoding="utf-8",
    )
    gh.chmod(0o755)

    step_summary = tmp_path / "step-summary.md"
    env = os.environ.copy()
    env.update(
        {
            "PATH": f"{bin_dir}:{env['PATH']}",
            "GITHUB_REPOSITORY": "cua/example",
            "GITHUB_RUN_ID": "77",
            "GITHUB_SERVER_URL": "https://github.example",
            "GITHUB_STEP_SUMMARY": str(step_summary),
            "SOURCE_SHA": "0123456789abcdef0123456789abcdef01234567",
        }
    )
    (tmp_path / "scripts").symlink_to(ROOT / "scripts")
    subprocess.run(
        ["bash", "-euo", "pipefail", "-c", matrix_summary_script()],
        cwd=tmp_path,
        env=env,
        check=True,
    )

    summary = (tmp_path / "matrix-summary.md").read_text(encoding="utf-8")
    assert "Source commit: `0123456789abcdef0123456789abcdef01234567`" in summary
    assert "## rust-windows-native-wpf" in summary
    assert "| Native webview2-winui3 | 1 |" in summary
    assert "| Native wpf | 0 |" in summary
    for shard in ("electron", "tauri"):
        assert f"| Shared {shard} | 1 |" in summary
    assert "The lane did not produce `summary.md`." in summary
    assert "Records: 2; pass: 1; fail: 1; other: 0." in summary
    artifact_url = "https://github.example/cua/example/actions/runs/77/artifacts/1234"
    assert f"[Download rust-windows-native-wpf]({artifact_url})" in summary
    assert "| windows-wpf-click | fail | error | fixture stopped \\| unexpectedly |" in summary
    assert f"[recordings/windows-wpf-click/recording.mp4]({artifact_url})" in summary
    assert "No lane summary artifact was produced." not in summary
    assert step_summary.read_text(encoding="utf-8") == summary


def test_cache_saves_never_write_pull_request_scope_but_keep_dispatches() -> None:
    """Same invariant as the Linux matrix: no PR-scoped saves, dispatches still save."""
    workflow = (ROOT / ".github/workflows/e2e-rust-windows.yml").read_text(encoding="utf-8")
    save_guards = [line for line in workflow.splitlines() if 'save-if:' in line]
    assert not any("ref_type == 'branch'" in line for line in save_guards)
    assert len(save_guards) == 7
    assert save_guards.count('          save-if: "false"') == 5
    assert (
        "save-if: ${{ inputs.gate_browsers && github.ref == 'refs/heads/main' && "
        "needs.source.outputs.sha == github.sha && github.event_name != 'pull_request' && "
        "github.event_name != 'merge_group' }}" in workflow
    )
    assert (
        "save-if: ${{ github.event_name != 'pull_request' && github.event_name != 'merge_group'"
        " && needs.source.outputs.sha == github.sha && inputs.runner == 'windows-latest' }}"
        in workflow
    )


def test_windows_regression_and_update_jobs_cover_each_smoke_once():
    jobs = yaml.safe_load(WORKFLOW.read_text())["jobs"]
    installer = jobs["installer"]
    assert installer["strategy"] == {"fail-fast": False, "matrix": {"smoke": ["regression", "update"]}}
    assert installer["needs"] == "source" and installer["runs-on"] == "windows-latest"
    regression, update = [s for s in installer["steps"] if s.get("uses") == "./.github/actions/rust-cache"]
    assert regression["if"] == "matrix.smoke == 'regression'"
    assert regression["with"] == {"shared-key": "windows-unit", "save-if": "false"}
    assert update["if"] == "matrix.smoke == 'update'"
    steps = {step.get("name"): step for step in installer["steps"]}
    assert "if" not in steps["Verify installer runner is interactive"]
    assert steps["Run Windows installer regression contracts"]["if"] == "matrix.smoke == 'regression'"
    for name in ("Verify released install and legacy migration preserve state",
                 "Verify update --apply from the previous release", "Install into an isolated local namespace"):
        assert steps[name]["if"] == "matrix.smoke == 'update'"
    assert steps["Upload installer evidence"]["if"] == "always() && matrix.smoke == 'update'"
    for name in ("summary", "certify"):
        assert {"native", "installer"} <= set(jobs[name]["needs"])


def test_windows_native_shards_partition_tests_and_fixtures():
    import re
    native = yaml.safe_load(WORKFLOW.read_text())["jobs"]["native"]
    assert native["strategy"]["fail-fast"] is False
    matrix = native["strategy"]["matrix"]["shard"]
    assert """needs.source.outputs.desktop != '' && '["wpf","webview2-winui3"]' || '["all"]'""" in matrix
    steps = {s.get("name"): s for s in native["steps"]}
    assert steps["Run native Rust harnesses"]["env"]["CUA_E2E_NATIVE_SHARD"] == "${{ matrix.shard }}"
    assert steps["Upload native results"]["with"]["name"] == "rust-windows-native-${{ matrix.shard }}"
    script = (ROOT / "scripts/ci/windows/run-rust-e2e.ps1").read_text()
    assert 'if ($runWpf) { "wpf" }' in script
    assert 'if ($runWebAndWinUI) { @("webview", "winui3") }' in script
    assert '$nativeShard -ne "webview2-winui3"' in script and '$nativeShard -ne "wpf"' in script
    native_calls, web_calls = script.rsplit("if ($runWpf) {", 1)[1].split("if ($runWebAndWinUI) {", 1)
    web_calls = web_calls.split('if ($suite -in @("capture"', 1)[0]
    targets = lambda block: re.findall(r'"--test", "(\w+)"', block)
    assert sorted(targets(native_calls)) == sorted([
        "protocol_tools_call_test", "agent_cursor_showcase_test", "harness_wpf_test",
        "menu_hotkey_windows_test", "agent_cursor_windows_test",
    ])
    assert targets(web_calls) == ["harness_winui3_test", "harness_web_test", "launch_windows_test"]
    # Fixture validation follows the same shard as the build and the tests.
    fixtures = script.split("$requiredFixtures = @()", 1)[1].split("foreach ($fixture", 1)[0]
    assert 'if ($runWpf -or $suite -eq "capture")' in fixtures
    assert 'if ($runWebAndWinUI -or ($shared -and (Test-HarnessWanted "webview")))' in fixtures
    assert 'if ($runWebAndWinUI) {' in fixtures
    assert "CuaTestHarness.WinUI3.exe" in fixtures.split('if ($runWebAndWinUI) {', 1)[1]

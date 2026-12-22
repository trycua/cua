"""Unit and integration tests for the Cua Cloud CLI preview installer and CD workflow."""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

TESTS_DIR = Path(__file__).resolve().parent
INSTALL_DIR = TESTS_DIR.parent
REPO_ROOT = INSTALL_DIR.parent.parent
CLOUD_SH = INSTALL_DIR / "cloud-install.sh"
CLOUD_PS1 = INSTALL_DIR / "cloud-install.ps1"
CLOUD_TEST_SH = TESTS_DIR / "cloud-install.test.sh"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "cd-cua-cloud-cli.yml"


def _load_yaml(path: Path) -> dict | None:
    try:
        import yaml  # type: ignore
    except ImportError:
        return None
    return yaml.safe_load(path.read_text(encoding="utf-8"))


class CloudInstallTests(unittest.TestCase):
    @unittest.skipIf(shutil.which("sh") is None or sys.platform == "win32", "requires POSIX sh")
    def test_cloud_install_shell_suite(self) -> None:
        result = subprocess.run(
            ["sh", str(CLOUD_TEST_SH)],
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
        self.assertEqual(result.returncode, 0, f"{result.stdout}\n{result.stderr}")

    def test_no_em_dash_or_repo_latest_lookup(self) -> None:
        for path in (CLOUD_SH, CLOUD_PS1, CLOUD_TEST_SH, WORKFLOW):
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("\u2014", text, f"em dash found in {path}")
            self.assertNotIn("releases/latest", text, f"releases/latest found in {path}")
            self.assertNotIn("cua-install-latest", text, f"must not touch cua-install-latest in {path}")
            self.assertNotIn("cua-sdk-v", text, f"must not touch cua-sdk-v in {path}")

    def test_shell_installer_hygiene(self) -> None:
        text = CLOUD_SH.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("#!/bin/sh\n"))
        self.assertIn("set -eu\n", text)
        self.assertIn('curl --proto \'=https\' --proto-redir \'=https\' --tlsv1.2 -fsSL', text)
        self.assertNotRegex(text, r"(?m)^\s*eval\b")
        self.assertNotRegex(text, r"\bcua\s*(>=|<=|==|!=|>|<)\s*[0-9]")

    def test_powershell_installer_contracts(self) -> None:
        text = CLOUD_PS1.read_text(encoding="utf-8")
        for needle in (
            "[string]$Prefix = ''",
            "[string]$As = 'cua'",
            "[string]$Version = ''",
            "[switch]$NoModifyPath",
            "[switch]$RequireSignature",
            "[switch]$DryRun",
            "'windows-x64'",
            "'windows-arm64'",
            "Cua\\bin",
            "cua-cloud-preview-latest",
            "cloud-cli-manifest.json",
            "SHA256SUMS",
            "cua-spaces.exe",
            "GetEnvironmentVariable('Path', 'User')",
            "SetEnvironmentVariable('Path',",
            "CUA_CLOUD_INSTALL_NO_RUN",
            "Set-StrictMode -Version 3",
            "Tls12",
            "if (-not $ManifestUrl -or $ManifestUrl -notlike 'file://*')",
            "[Net.ServicePointManager]::SecurityProtocol = $tls",
            "cd-cua-cloud-cli.yml@refs/tags/cua-cloud-v",
        ):
            self.assertIn(needle, text, f"missing expected contract {needle!r} in cloud-install.ps1")
        self.assertNotIn(
            "SecurityProtocol -bor",
            text,
            "cloud-install.ps1 must set SecurityProtocol explicitly without retaining legacy TLS flags",
        )
        self.assertNotIn("'Machine'", text, "cloud-install.ps1 must not touch system PATH")
        self.assertNotIn('"Machine"', text, "cloud-install.ps1 must not touch system PATH")

        # Basic brace/paren balance (ignoring strings/comments) check.
        stripped = re.sub(r"<#.*?#>", "", text, flags=re.DOTALL)
        self.assertEqual(stripped.count("{"), stripped.count("}"), "unbalanced braces in cloud-install.ps1")

    def test_workflow_structure_and_stamping(self) -> None:
        wf_text = WORKFLOW.read_text(encoding="utf-8")
        sh_text = CLOUD_SH.read_text(encoding="utf-8")
        ps1_text = CLOUD_PS1.read_text(encoding="utf-8")

        # Exact default repo lines expected by the workflow stamping step.
        sh_default = 'REPO="${CUA_CLOUD_INSTALL_REPO:-trycua/cua}"'
        ps1_default = "$Repo = if ($env:CUA_CLOUD_INSTALL_REPO) { $env:CUA_CLOUD_INSTALL_REPO } else { 'trycua/cua' }"
        self.assertEqual(sh_text.count(sh_default), 1)
        self.assertEqual(ps1_text.count(ps1_default), 1)
        self.assertIn(sh_default, wf_text)
        self.assertIn(ps1_default, wf_text)

        self.assertIn("--prerelease", wf_text)
        self.assertIn("--latest=false", wf_text)
        self.assertIn("--prerelease --latest=false --verify-tag", wf_text)
        self.assertIn('if [ "$GITHUB_EVENT_NAME" = "push" ] && [[ "$GITHUB_REF" == refs/tags/cua-cloud-v* ]]; then', wf_text)
        self.assertIn("rustup target add --toolchain 1.97.1", wf_text)
        self.assertIn("pin_latest_release.py", wf_text)
        self.assertIn("cua-cloud-preview-latest", wf_text)
        self.assertIn("cloud-cli-manifest.json", wf_text)
        self.assertIn("SHA256SUMS", wf_text)
        self.assertIn("cosign sign-blob", wf_text)
        self.assertIn("xcrun notarytool submit", wf_text)

        data = _load_yaml(WORKFLOW)
        if data is None:
            self.skipTest("PyYAML is not installed")
        triggers = data.get(True) or data.get("on")
        self.assertIn("cua-cloud-v*", triggers["push"]["tags"])
        self.assertIn("tag", triggers["workflow_dispatch"]["inputs"])

        build = data["jobs"]["build"]
        self.assertEqual(build["environment"], "cua-driver-release-signing")
        platforms = {item["platform"] for item in build["strategy"]["matrix"]["include"]}
        self.assertEqual(
            platforms,
            {"darwin-arm64", "darwin-x64", "linux-x64", "linux-arm64", "windows-x64", "windows-arm64"},
        )

        # Every external GitHub Action in this workflow is pinned to a 40-char SHA.
        for job_id, job in data["jobs"].items():
            for step in job.get("steps", []):
                uses = step.get("uses")
                if not uses or uses.startswith("./"):
                    continue
                self.assertRegex(uses, r"^[^@]+@[0-9a-f]{40}$", f"{job_id}: unpinned action {uses}")
                if uses.startswith("azure/artifact-signing-action@"):
                    self.assertEqual(step["with"].get("cache-dependencies"), "false")

        # Validate the manifest renderer integration matches release_manifest.py schema 1.
        sys.path.insert(0, str(INSTALL_DIR))
        import release_manifest as rm  # type: ignore

        sample = {
            "schema": rm.SCHEMA,
            "repo": "trycua/cua",
            "versions": {"cloud-cli": "1.0.0-preview.1"},
            "artifacts": [
                {
                    "component": "cloud-cli",
                    "platform": "darwin-arm64",
                    "kind": "tar.gz",
                    "version": "1.0.0-preview.1",
                    "name": "cua-cloud-1.0.0-preview.1-darwin-arm64.tar.gz",
                    "url": "https://github.com/trycua/cua/releases/download/cua-cloud-v1.0.0-preview.1/cua-cloud-1.0.0-preview.1-darwin-arm64.tar.gz",
                    "sha256": "0" * 64,
                    "size": 42,
                    "cosign_bundle": "https://github.com/trycua/cua/releases/download/cua-cloud-v1.0.0-preview.1/cua-cloud-1.0.0-preview.1-darwin-arm64.tar.gz.sigstore.json",
                }
            ],
        }
        rendered = rm.render(sample)
        parsed = json.loads(rendered)
        self.assertEqual(parsed["schema"], 1)
        rows = [line for line in rendered.splitlines() if '"component"' in line]
        self.assertEqual(len(rows), 1)
        json.loads(rows[0].strip().rstrip(","))


if __name__ == "__main__":
    unittest.main()

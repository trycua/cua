"""Contract tests ensuring released `cua` CLI binaries include AWS support.

Regression guard for trycua/cua#7911: PR #7025 split the AWS SDK out of
`cua-cli`'s `byoc` feature into a separate `aws` feature, but `CD: cua SDK`
still passed `--features cua-cli/byoc`. Standalone CLI archives, the PyPI
`cua-cli` wheel, and the native npm packages therefore rejected the documented
`cua cloud add aws` command as unsupported.
"""

from __future__ import annotations

import shlex
import tomllib
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[3]
CD_WORKFLOW = ROOT / ".github/workflows/cd-cua-sdk.yml"
CLI_CARGO = ROOT / "libs/cua/crates/cua-cli/Cargo.toml"
SPACES_CLI_CARGO = ROOT / "libs/cua/crates/cua-spaces-cli/Cargo.toml"
SDK_NATIVE_CARGO = ROOT / "libs/cua/crates/cua-sdk-native/Cargo.toml"


def _step(wf: dict, job: str, name: str) -> dict:
    steps = wf["jobs"][job]["steps"]
    matches = [s for s in steps if s.get("name") == name]
    assert len(matches) == 1, f"{job}: expected 1 step named {name!r}, found {len(matches)}"
    return matches[0]


def _cargo_build_commands(script: str) -> list[list[str]]:
    commands: list[list[str]] = []
    for raw in script.replace("\\\n", " ").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        tokens = shlex.split(line)
        if len(tokens) >= 2 and tokens[0] == "cargo" and tokens[1] == "build":
            commands.append(tokens)
    return commands


def _feature_set(tokens: list[str]) -> set[str]:
    features: set[str] = set()
    i = 0
    while i < len(tokens):
        tok = tokens[i]
        if tok in ("--features", "-F") and i + 1 < len(tokens):
            features.update(f for f in tokens[i + 1].replace(",", " ").split() if f)
            i += 2
        elif tok.startswith("--features="):
            features.update(f for f in tok.split("=", 1)[1].replace(",", " ").split() if f)
            i += 1
        else:
            i += 1
    return features


def test_cd_cua_sdk_builds_release_cli_with_aws_feature() -> None:
    wf = yaml.safe_load(CD_WORKFLOW.read_text(encoding="utf-8"))
    step = _step(wf, "native", "Build libcua_sdk, the cua CLI and the N-API runtime")
    assert "if" not in step, "cua-cli release build must apply to every matrix target"

    cli_builds = [cmd for cmd in _cargo_build_commands(step["run"]) if "cua-cli" in cmd]
    assert len(cli_builds) == 1, f"expected 1 cargo build of cua-cli, found {cli_builds!r}"
    features = _feature_set(cli_builds[0])
    assert "cua-cli/aws" in features, f"expected cua-cli/aws in {cli_builds[0]!r}"
    assert "cua-cli/byoc" not in features, f"cua-cli/byoc is superseded by cua-cli/aws in {cli_builds[0]!r}"


def test_cua_cli_aws_feature_implies_byoc_and_stays_opt_in() -> None:
    cli_features = tomllib.loads(CLI_CARGO.read_text(encoding="utf-8"))["features"]
    default_features = set(cli_features.get("default", []))
    byoc_features = set(cli_features["byoc"])
    aws_features = set(cli_features["aws"])

    # Enabling cua-cli/aws in release builds brings BYOC plus all AWS crates.
    assert {"byoc", "cua-sdk/aws", "cua-daemon/aws", "cua-byoc/aws"} <= aws_features
    # Default and byoc-only builds stay free of the AWS SDK for local dev builds.
    assert "aws" not in default_features and "byoc" not in default_features
    assert "aws" not in byoc_features and "cua-byoc/aws" not in byoc_features

    # The native SDK and Spaces-bundled CLI continue to include AWS by default.
    sdk_native_default = set(tomllib.loads(SDK_NATIVE_CARGO.read_text(encoding="utf-8"))["features"]["default"])
    assert "aws" in sdk_native_default

    spaces_cli_features = tomllib.loads(SPACES_CLI_CARGO.read_text(encoding="utf-8"))["features"]
    assert "aws" in spaces_cli_features["default"]
    assert "cua-cli/aws" in spaces_cli_features["aws"]


def test_cd_cua_sdk_smoke_tests_cloud_add_aws() -> None:
    wf = yaml.safe_load(CD_WORKFLOW.read_text(encoding="utf-8"))

    wheel_smoke = _step(wf, "wheels", "Import the wheel")["run"]
    assert "cua cloud add aws" in wheel_smoke
    assert "aws is not connected here" in wheel_smoke

    publish_smoke = _step(wf, "publish", "Attach artifacts to the release")["run"]
    assert '"$RUNNER_TEMP/thin/bin/cua" cloud add aws' in publish_smoke
    assert "aws is not connected here" in publish_smoke

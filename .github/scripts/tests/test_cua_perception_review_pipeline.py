from __future__ import annotations

import json
from pathlib import Path
import re

import yaml


ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = ROOT / ".github/workflows/cd-cua-perception-review-supplied-inputs.yml"
LOCK = ROOT / "libs/cua-driver/rust/crates/cua-perception/scripts/artifacts.lock.json"


def workflow_text() -> str:
    return WORKFLOW.read_text(encoding="utf-8")


def workflow_triggers(parsed: dict) -> dict:
    return parsed.get("on", parsed.get(True))


def test_review_pipeline_declares_equal_literal_trigger_inputs() -> None:
    text = workflow_text()
    parsed = yaml.safe_load(text)
    triggers = workflow_triggers(parsed)
    assert triggers["workflow_dispatch"]["inputs"] == triggers["workflow_call"]["inputs"]
    assert "&review_inputs" not in text
    assert "*review_inputs" not in text


def test_review_pipeline_is_valid_pinned_and_nonpublishing() -> None:
    text = workflow_text()
    parsed = yaml.safe_load(text)
    assert isinstance(parsed, dict)
    assert parsed["permissions"] == {
        "actions": "read",
        "contents": "read",
        "pull-requests": "read",
    }
    assert all(access != "write" for access in parsed["permissions"].values())
    assert "contents: write" not in text
    uses = re.findall(r"^\s*(?:-\s+)?uses:\s*([^\s#]+)", text, flags=re.MULTILINE)
    assert uses
    # Third-party actions are pinned to a full SHA; repo-local composite
    # actions (./.github/actions/...) are versioned with the workflow itself.
    assert all(
        use.startswith("./.github/actions/")
        or re.fullmatch(r"[^@]+@[0-9a-f]{40}", use)
        for use in uses
    )
    lowered = text.lower()
    assert "gh release" not in lowered
    assert "--method" not in lowered
    assert "method=" not in lowered
    assert "data=" not in lowered
    assert "softprops/action-gh-release" not in lowered
    assert "actions/create-release" not in lowered
    assert "actions/upload-release-asset" not in lowered
    assert "perception_ed25519_private_key_base64" not in lowered
    assert "review_only: true" in lowered
    assert "environment:" not in text
    assert "secrets." not in text
    assert parsed["jobs"]["reviewed-model"]["permissions"] == {
        "actions": "read",
        "contents": "read",
        "pull-requests": "read",
    }
    assert parsed["jobs"]["supplied-input"]["permissions"] == {
        "actions": "read",
        "contents": "read",
        "pull-requests": "read",
    }
    assert parsed["jobs"]["aggregate"]["permissions"] == {
        "actions": "read",
        "contents": "read",
    }


def test_reviewed_model_broker_is_read_only_pinned_and_immutable() -> None:
    text = workflow_text()
    parsed = yaml.safe_load(text)
    broker = parsed["jobs"]["reviewed-model"]
    broker_text = str(broker)
    assert "actions/checkout" not in broker_text
    assert "libs/cua-driver" not in broker_text
    assert broker["outputs"] == {"source_asset_id": "${{ steps.verify.outputs.source_asset_id }}"}
    assert broker["permissions"] == {
        "actions": "read",
        "contents": "read",
        "pull-requests": "read",
    }
    assert "35438356263" in broker_text
    assert "10582583541" in broker_text
    assert "571471639" in broker_text
    assert "289372dea8b2b11f572f0f6a15824315bc74026b" in broker_text
    assert ".github/workflows/review-cua-perception-pr3943.yml" in broker_text
    assert '"$workflow_path" == "$expected_workflow"@*' in broker_text
    assert '[[ "$(jq -r .conclusion <<<"$run_json")" == "success" ]]' in broker_text
    assert '[[ "$(jq -r .expired <<<"$artifact_json")" == "false" ]]' in broker_text
    assert (
        '[[ "$(jq -r .workflow_run.id <<<"$artifact_json")" == "$REVIEWED_RUN_ID" ]]' in broker_text
    )
    assert (
        '[[ "$(jq -r .workflow_run.head_sha <<<"$artifact_json")" == "$REVIEWED_SOURCE_SHA" ]]'
        in broker_text
    )
    assert "omniparser-icon-detect-1280-opset17.onnx" in broker_text
    assert "d8a876bf7f9fb73d7da9432904ade7fa78e092e9a91674e5a2806b45562a9ab2" in broker_text
    assert "80_933_219" in broker_text
    producer_download = next(
        step
        for step in broker["steps"]
        if step.get("name") == "Download the exact reviewed producer artifact"
    )
    assert producer_download["with"] == {
        "artifact-ids": "10582583541",
        "github-token": "${{ github.token }}",
        "path": "reviewed-producer-input",
        "repository": "trycua/cua",
        "run-id": "35438356263",
    }
    assert "actions/upload-artifact@65c4c4a1ddee5b72f698fdd19549f0f0fb45cf08" in broker_text

    supplied = parsed["jobs"]["supplied-input"]
    assert supplied["needs"] == "reviewed-model"
    assert any(
        step.get("uses", "").startswith("actions/download-artifact@")
        and step["with"]
        == {
            "name": "reviewed-cua-perception-model",
            "path": "reviewed-inputs",
        }
        for step in supplied["steps"]
    )
    assert "${{ needs.reviewed-model.outputs.source_asset_id }}" in text
    assert "${{ needs.reviewed-model.outputs.asset_id }}" not in text
    for job in parsed["jobs"].values():
        if "actions/checkout@" in str(job):
            assert job["permissions"]["contents"] == "read"


def test_review_pipeline_binds_current_pr_head_and_authenticated_supplied_model() -> None:
    text = workflow_text()
    lock = json.loads(LOCK.read_text(encoding="utf-8"))
    detector = next(item for item in lock["artifacts"] if item["role"] == "icon-detect")
    assert detector["url"] is None
    assert detector["size"] == 80_933_219
    assert detector["sha256"] == "d8a876bf7f9fb73d7da9432904ade7fa78e092e9a91674e5a2806b45562a9ab2"
    assert "digest != expected_sha256" in text
    assert "refs/pull/$REQUESTED_PR_NUMBER/head" in text
    assert "pulls/$REQUESTED_PR_NUMBER" in text
    assert "actions/runs/$REVIEWED_RUN_ID" in text
    assert "actions/artifacts/$REVIEWED_ARTIFACT_ID" in text
    assert "browser_download_url" not in text
    assert text.index("differ from the reviewed size or SHA-256") < text.index(
        "Generate an ephemeral review signing key"
    )
    assert 'test "$EVENT_HEAD_SHA" = "$REQUESTED_SHA"' in text
    assert 'test "$GITHUB_SHA" = "$REQUESTED_SHA"' in text
    assert 'test "$EVENT_PR_NUMBER" = "$REQUESTED_PR_NUMBER"' in text
    assert 'test "$EVENT_LABEL" = cua-perception-live-review' in text
    assert '"$GITHUB_EVENT_NAME" == pull_request' in text
    assert '"$REQUESTED_PR_NUMBER" =~ ^[1-9][0-9]*$' in text


def test_macos_review_candidate_uses_ephemeral_certificate_signing() -> None:
    script = (ROOT / ".github/scripts/macos-review-codesign.sh").read_text()
    assert "Developer ID" not in script
    assert "set -x" not in script

    for production_workflow in ("cd-rust-cua-driver.yml", "cd-swift-lume.yml"):
        production = (ROOT / ".github/workflows" / production_workflow).read_text()
        assert " -A " not in production

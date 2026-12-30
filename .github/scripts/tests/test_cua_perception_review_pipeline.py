from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]


def test_macos_review_candidate_uses_ephemeral_certificate_signing() -> None:
    script = (ROOT / ".github/scripts/macos-review-codesign.sh").read_text()
    assert "Developer ID" not in script
    assert "set -x" not in script

    for production_workflow in ("cd-rust-cua-driver.yml", "cd-swift-lume.yml"):
        production = (ROOT / ".github/workflows" / production_workflow).read_text()
        assert " -A " not in production

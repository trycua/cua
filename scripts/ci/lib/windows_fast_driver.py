# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Reuse a small immutable executable only inside the same unprivileged PR."""

import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import zipfile

PRODUCERS = {
    ".github/workflows/ci-check-docs.yml",
    ".github/workflows/e2e-cua-driver-release-gate.yml",
    ".github/workflows/smoke-cua-driver-live.yml",
}
MAX_BYTES = 256 * 1024 * 1024
EXE = "cua-driver.exe"


def api(path):
    return subprocess.check_output(["gh", "api", f"repos/{os.environ['GITHUB_REPOSITORY']}/{path}"], timeout=45)


def restore(get, artifact_name, pr, binary):
    # GitHub indexes PR runs by *head* SHA. The artifact name additionally
    # binds the actual checkout (the synthetic merge, including its base).
    head = pr["head"]
    repo_id = pr["base"]["repo"]["id"]
    artifacts = json.loads(get(f"actions/artifacts?name={artifact_name}"))["artifacts"]
    for item in artifacts:
        source = item["workflow_run"]
        if (item["name"] != artifact_name or item["expired"] or not 0 < item["size_in_bytes"] <= MAX_BYTES
                or source["repository_id"] != repo_id or source["head_repository_id"] != repo_id
                or source["head_sha"] != head["sha"] or source["head_branch"] != head["ref"]):
            continue
        run = json.loads(get(f"actions/runs/{source['id']}"))
        if (run["event"] != "pull_request" or run["path"] not in PRODUCERS
                or run["head_sha"] != head["sha"] or run["head_repository"]["id"] != repo_id
                or not any(p["number"] == pr["number"] for p in run["pull_requests"])):
            continue
        data = get(f"actions/artifacts/{item['id']}/zip")
        if "sha256:" + hashlib.sha256(data).hexdigest() != item["digest"]:
            raise ValueError("artifact digest mismatch")
        with zipfile.ZipFile(io.BytesIO(data)) as archive:
            if archive.namelist() != [EXE] or not 0 < archive.getinfo(EXE).file_size <= MAX_BYTES:
                raise ValueError("unexpected executable archive")
            image = archive.read(EXE)
        # Never extract archive paths into the checkout.
        binary.parent.mkdir(parents=True, exist_ok=True)
        binary.write_bytes(image)
        print(f"Reused {EXE} from run {source['id']}, artifact {item['id']}")
        return True
    return False


def main():
    rust = Path(os.environ["GITHUB_WORKSPACE"]) / "libs/cua-driver/rust"
    binary = rust / "target/release" / EXE
    sha = os.environ["GITHUB_SHA"]
    if subprocess.check_output(["git", "rev-parse", "HEAD"], text=True, cwd=rust).strip() != sha:
        raise SystemExit("Windows Driver checkout does not match the requested revision")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        print(f"binary={binary}", file=out)
        if os.environ["GITHUB_EVENT_NAME"] != "pull_request" or os.environ["HOSTED"] != "true":
            return
        pr = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))["pull_request"]
        if pr["head"]["repo"]["id"] != pr["base"]["repo"]["id"]:
            return
        compiler = subprocess.check_output(["rustc", "-vV"], text=True, cwd=rust).splitlines()
        if "host: x86_64-pc-windows-msvc" not in compiler or "release: 1.97.1" not in compiler:
            return
        name = f"driver-fast-x64-msvc-default-1.97.1-pr{pr['number']}-{sha}"
        print(f"artifact={name}", file=out)
        try:
            if restore(api, name, pr, binary):
                print("found=true", file=out)
        except (OSError, subprocess.SubprocessError, KeyError, ValueError, TypeError, zipfile.BadZipFile) as exc:
            print(f"::warning::Cannot verify Windows Driver artifact ({exc}). Building locally.")


if __name__ == "__main__":
    main()

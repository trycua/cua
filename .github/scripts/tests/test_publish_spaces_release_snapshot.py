# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Offline tests for publish_spaces_release_snapshot.py and cd-cua-spaces.yml wiring."""

from __future__ import annotations

import copy
import hashlib
import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

import yaml

SCRIPTS = Path(__file__).resolve().parents[1]
REPO_ROOT = SCRIPTS.parent.parent


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


snap = _load("publish_spaces_release_snapshot")
cdn = _load("publish_downloads_cdn")


def _sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _dl(version: str, name: str, repo: str = "trycua/cua") -> str:
    return f"https://github.com/{repo}/releases/download/cua-spaces-v{version}/{name}"


def _manifest_for(version: str, repo: str = "trycua/cua") -> dict:
    return {
        "schema": 1,
        "repo": repo,
        "versions": {"cli": "0.34.10", "app": version},
        "artifacts": [
            {
                "component": "app",
                "platform": "darwin-arm64",
                "kind": "dmg",
                "version": version,
                "name": f"cua-spaces-{version}-darwin-universal.dmg",
                "url": _dl(version, f"cua-spaces-{version}-darwin-universal.dmg", repo),
                "size": 335_183_638,
                "cosign_bundle": _dl(version, f"cua-spaces-{version}-darwin-universal.dmg.sigstore.json", repo),
            },
            {
                "component": "app",
                "platform": "windows-x64",
                "kind": "nsis",
                "version": version,
                "name": f"cua-spaces-{version}-windows-x64-setup.exe",
                "url": _dl(version, f"cua-spaces-{version}-windows-x64-setup.exe", repo),
                "size": 219_672_600,
                "cosign_bundle": _dl(version, f"cua-spaces-{version}-windows-x64-setup.exe.sigstore.json", repo),
            },
            {
                "component": "app",
                "platform": "linux-x64",
                "kind": "deb",
                "version": version,
                "name": f"cua-spaces-{version}-linux-x64.deb",
                "url": _dl(version, f"cua-spaces-{version}-linux-x64.deb", repo),
                "size": 233_081_580,
                "cosign_bundle": None,
            },
            {
                "component": "cli",
                "platform": "darwin-arm64",
                "kind": "tar.gz",
                "version": "0.34.10",
                "name": "cua-cli-0.34.10-darwin-arm64.tar.gz",
                "size": 93_000_000,
            },
        ],
    }


def _release(
    version: str,
    *,
    tag_name: str | None = None,
    draft: bool = False,
    prerelease: bool = False,
    with_manifest: bool = True,
    asset_id: int = 100,
    manifest_bytes: bytes | None = None,
    manifest_digest: str | None = None,
    extra_assets: list[dict] | None = None,
    repo: str = "trycua/cua",
) -> tuple[dict, dict[int, bytes]]:
    tag = tag_name or f"cua-spaces-v{version}"
    blobs: dict[int, bytes] = {}
    dmg_name = f"cua-spaces-{version}-darwin-universal.dmg"
    assets: list[dict] = [
        {
            "id": asset_id + 1,
            "name": dmg_name,
            "size": 335_183_638,
            "browser_download_url": f"https://github.com/{repo}/releases/download/{tag}/{dmg_name}",
            "digest": "sha256:" + "A" * 64,
        },
        {
            "id": asset_id + 2,
            "name": f"{dmg_name}.sigstore.json",
            "size": 1200,
            "browser_download_url": f"https://github.com/{repo}/releases/download/{tag}/{dmg_name}.sigstore.json",
        },
        {
            "id": asset_id + 3,
            "name": "checksums.txt",
            "size": 500,
            "browser_download_url": f"https://github.com/{repo}/releases/download/{tag}/checksums.txt",
        },
    ]
    if with_manifest:
        raw = manifest_bytes if manifest_bytes is not None else json.dumps(_manifest_for(version, repo)).encode("utf-8")
        blobs[asset_id] = raw
        assets.append(
            {
                "id": asset_id,
                "name": "release-artifacts.json",
                "size": len(raw),
                "browser_download_url": f"https://github.com/{repo}/releases/download/{tag}/release-artifacts.json",
                "digest": manifest_digest if manifest_digest is not None else f"sha256:{_sha(raw)}",
            }
        )
    if extra_assets:
        assets.extend(extra_assets)
    rel = {
        "tag_name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "html_url": f"https://github.com/{repo}/releases/tag/{tag}",
        "assets": assets,
    }
    return rel, blobs


class FakeClient:
    def __init__(self, snapshots_per_call: list[list[list[dict]]], blobs: dict[int, bytes]):
        self.snapshots_per_call = snapshots_per_call
        self.blobs = blobs
        self.call_idx = 0

    def list_releases_page(self, page: int, per_page: int = 100) -> list[dict]:
        pages = self.snapshots_per_call[min(self.call_idx, len(self.snapshots_per_call) - 1)]
        if page > len(pages):
            self.call_idx += 1
            return []
        batch = pages[page - 1]
        if page == len(pages) or len(batch) < per_page:
            self.call_idx += 1
        return batch

    def download_asset(self, asset: dict) -> bytes:
        return self.blobs[asset["id"]]


class FakeStore:
    def __init__(self, initial: dict[str, dict] | None = None, *, corrupt_after_put: bool = False):
        self.objs: dict[str, dict] = dict(initial or {})
        self.puts: list[str] = []
        self.invalidations: list[str] = []
        self.corrupt_after_put = corrupt_after_put

    def head(self, key: str) -> dict | None:
        obj = self.objs.get(key)
        if obj is None:
            return None
        return {
            "size": len(obj["body"]),
            "sha256": obj["meta"].get("sha256"),
            "version": obj["meta"].get("version"),
            "content_type": obj["ct"],
            "cache_control": obj["cc"],
        }

    def put_bytes(self, key: str, data: bytes, ct: str, cc: str, meta: dict[str, str]) -> None:
        stored = data[:-1] if self.corrupt_after_put else data
        self.objs[key] = {"body": stored, "ct": ct, "cc": cc, "meta": dict(meta)}
        self.puts.append(key)

    def invalidate(self, path: str) -> str:
        self.invalidations.append(path)
        return "INV123"


def _valid_snapshot() -> dict:
    r2, blobs = _release("0.44.14", asset_id=200)
    r1, blobs1 = _release("0.44.2", asset_id=100)
    blobs.update(blobs1)
    client = FakeClient([[[r1, r2]]], blobs)
    built, _ = snap.build_snapshot(client)
    return built


class TestPublishSpacesReleaseSnapshot(unittest.TestCase):
    def test_defaults_match_publish_downloads_cdn(self) -> None:
        self.assertEqual(snap.DEFAULT_BUCKET, cdn.DEFAULT_BUCKET)
        self.assertEqual(snap.DEFAULT_REGION, cdn.DEFAULT_REGION)
        self.assertEqual(snap.DEFAULT_DISTRIBUTION, cdn.DEFAULT_DISTRIBUTION)
        self.assertEqual(snap.CACHE_CONTROL, "public, max-age=60")

    def test_format_size_matches_js_round_half_up(self) -> None:
        self.assertEqual(snap.format_size(335_183_638), "335 MB")
        self.assertEqual(snap.format_size(219_672_600), "220 MB")
        self.assertEqual(snap.format_size(2_500_000), "3 MB")
        self.assertEqual(snap.format_size(1_234_000_000), "1.2 GB")
        for bad in (0, -1, None, True, False, "100", float("inf"), float("nan")):
            self.assertIsNone(snap.format_size(bad))

    def test_compact_filters_sorts_caps_and_drops_foreign_urls(self) -> None:
        rels = []
        blobs: dict[int, bytes] = {}
        for i in range(25):
            r, b = _release(f"0.1.{i}", asset_id=1000 + i * 10)
            rels.append(r)
            blobs.update(b)
        draft, _ = _release("9.0.0", draft=True)
        pre, _ = _release("9.0.0", tag_name="cua-spaces-v9.0.0-beta.1", prerelease=True)
        other, _ = _release("9.0.0", tag_name="cua-driver-rs-v9.0.0")
        evil_r, _ = _release(
            "0.2.0",
            extra_assets=[
                {
                    "id": 999,
                    "name": "cua-spaces-0.2.0-linux-x64.deb",
                    "size": 10,
                    "browser_download_url": "https://evil.example/a.deb",
                }
            ],
        )
        evil_r["html_url"] = "https://evil.example/release"
        out = snap.compact_releases([draft, pre, other, evil_r, *rels])
        self.assertEqual(len(out), snap.MAX_RELEASES)
        self.assertEqual(out[0]["tag_name"], "cua-spaces-v0.2.0")
        self.assertEqual(out[0]["html_url"], "https://github.com/trycua/cua/releases/tag/cua-spaces-v0.2.0")
        self.assertEqual([a["name"] for a in out[0]["assets"]], ["checksums.txt", "cua-spaces-0.2.0-darwin-universal.dmg", "release-artifacts.json"])
        dmg = next(a for a in out[0]["assets"] if a["name"].endswith(".dmg"))
        self.assertEqual(dmg["sha256"], "a" * 64)
        self.assertEqual(out[1]["tag_name"], "cua-spaces-v0.1.24")
        self.assertEqual(out[-1]["tag_name"], "cua-spaces-v0.1.6")

    def test_validate_snapshot_rejects_invalid_shapes_and_urls(self) -> None:
        base = _valid_snapshot()
        snap.validate_snapshot(base)

        bad_cases: list[tuple[str, object]] = [
            ("non-dict", []),
            ("bool-schema", {**base, "schema": True}),
            ("wrong-schema", {**base, "schema": 2}),
            ("missing-schema", {k: v for k, v in base.items() if k != "schema"}),
            ("bad-version", {**base, "version": "0.44.14-beta.1"}),
            ("padded-version", {**base, "version": "01.0.0"}),
            ("huge-version", {**base, "version": "9999999999.0.0"}),
            ("empty-releases", {**base, "releases": []}),
            ("non-list-releases", {**base, "releases": {}}),
            ("unsorted-releases", {**base, "releases": list(reversed(base["releases"]))}),
            ("duplicate-releases", {**base, "releases": [base["releases"][0], base["releases"][0]]}),
            ("version-mismatch", {**base, "version": "0.44.13"}),
        ]

        for label, bad_url in [
            ("foreign-host", "https://evil.example/x"),
            ("http-scheme", "http://github.com/trycua/cua/releases/tag/cua-spaces-v0.44.14"),
            ("javascript", "javascript:alert(1)"),
            ("userinfo", "https://github.com@evil.example/trycua/cua/releases/tag/cua-spaces-v0.44.14"),
            ("dot-segment", "https://github.com/trycua/cua/releases/tag/../tag/cua-spaces-v0.44.14"),
            ("query", "https://github.com/trycua/cua/releases/tag/cua-spaces-v0.44.14?x=1"),
            ("fragment", "https://github.com/trycua/cua/releases/tag/cua-spaces-v0.44.14#x"),
            ("wrong-repo", "https://github.com/other/cua/releases/tag/cua-spaces-v0.44.14"),
            ("port-443", "https://github.com:443/trycua/cua/releases/tag/cua-spaces-v0.44.14"),
            ("uppercase-host", "https://GITHUB.COM/trycua/cua/releases/tag/cua-spaces-v0.44.14"),
        ]:
            mut = copy.deepcopy(base)
            mut["releases"][0]["html_url"] = bad_url
            bad_cases.append((f"html_url-{label}", mut))

        mut_draft = copy.deepcopy(base)
        mut_draft["releases"][0]["draft"] = True
        bad_cases.append(("draft-true", mut_draft))

        mut_pre = copy.deepcopy(base)
        mut_pre["releases"][0]["prerelease"] = True
        bad_cases.append(("prerelease-true", mut_pre))

        mut_asset = copy.deepcopy(base)
        mut_asset["releases"][0]["assets"].append(
            {
                "name": "evil.sh",
                "browser_download_url": _dl("0.44.14", "evil.sh"),
            }
        )
        bad_cases.append(("disallowed-asset", mut_asset))

        mut_asset_url = copy.deepcopy(base)
        mut_asset_url["releases"][0]["assets"][0]["browser_download_url"] = _dl("0.44.2", mut_asset_url["releases"][0]["assets"][0]["name"])
        bad_cases.append(("wrong-tag-asset-url", mut_asset_url))

        mut_sha = copy.deepcopy(base)
        mut_sha["releases"][0]["assets"][0]["sha256"] = "not-a-sha"
        bad_cases.append(("bad-sha256", mut_sha))

        mut_info_ver = copy.deepcopy(base)
        mut_info_ver["info"]["version"] = "0.44.13"
        bad_cases.append(("info-version-mismatch", mut_info_ver))

        mut_info_url = copy.deepcopy(base)
        mut_info_url["info"]["checksumsUrl"] = "https://evil.example/checksums.txt"
        bad_cases.append(("info-checksums-foreign", mut_info_url))

        mut_info_files = copy.deepcopy(base)
        del mut_info_files["info"]["files"]["linux"]
        bad_cases.append(("info-files-missing-os", mut_info_files))

        mut_sig = copy.deepcopy(base)
        mut_sig["info"]["files"]["mac"]["sigstore"] = "https://evil.example/a.sigstore.json"
        bad_cases.append(("info-sigstore-foreign", mut_sig))

        mut_sig_ext = copy.deepcopy(base)
        mut_sig_ext["info"]["files"]["mac"]["sigstore"] = _dl("0.44.14", "checksums.txt")
        bad_cases.append(("info-sigstore-ext", mut_sig_ext))

        mut_size = copy.deepcopy(base)
        mut_size["info"]["files"]["mac"]["size"] = "335 MB\n"
        bad_cases.append(("info-size-control", mut_size))

        mut_fname = copy.deepcopy(base)
        mut_fname["info"]["files"]["mac"]["name"] = "cua-spaces-0.44.14-linux-x64.deb"
        bad_cases.append(("info-name-wrong-os", mut_fname))

        for label, case in bad_cases:
            with self.subTest(label=label):
                with self.assertRaises(snap.SnapshotError):
                    snap.validate_snapshot(case)

    def test_build_fails_on_manifest_corruption_or_sha_mismatch(self) -> None:
        r_bad_json, blobs_json = _release("1.0.0", manifest_bytes=b"{not-json")
        with self.assertRaises(snap.SnapshotError):
            snap.build_snapshot(FakeClient([[[r_bad_json]]], blobs_json), attempts=1)

        r_bad_sha, blobs_sha = _release("1.0.0", manifest_digest="sha256:" + "0" * 64)
        with self.assertRaises(snap.SnapshotError):
            snap.build_snapshot(FakeClient([[[r_bad_sha]]], blobs_sha), attempts=1)

        bad_ver_manifest = json.dumps(_manifest_for("0.9.9")).encode("utf-8")
        r_bad_ver, blobs_ver = _release("1.0.0", manifest_bytes=bad_ver_manifest)
        with self.assertRaises(snap.SnapshotError):
            snap.build_snapshot(FakeClient([[[r_bad_ver]]], blobs_ver), attempts=1)

    def test_expected_version_retries_and_accepts_newer_release(self) -> None:
        r1, b1 = _release("0.44.13", asset_id=10)
        r2, b2 = _release("0.44.14", asset_id=20)
        r3, b3 = _release("0.44.15", asset_id=30)
        blobs = {**b1, **b2, **b3}
        sleeps: list[float] = []
        client = FakeClient([[[r1]], [[r1, r2]]], blobs)
        built, _ = snap.build_snapshot(client, expected_version="0.44.14", attempts=3, retry_delay_s=0.1, sleep_fn=sleeps.append)
        self.assertEqual(built["version"], "0.44.14")
        self.assertEqual(sleeps, [0.1])

        # A strictly newer stable release already published is accepted (never downgraded).
        newer_client = FakeClient([[[r1, r2, r3]]], blobs)
        built_newer, _ = snap.build_snapshot(newer_client, expected_version="0.44.14", attempts=1)
        self.assertEqual(built_newer["version"], "0.44.15")

        # Never appearing fails closed.
        stale_client = FakeClient([[[r1]]], blobs)
        with self.assertRaises(snap.SnapshotError):
            snap.build_snapshot(stale_client, expected_version="0.44.14", attempts=2, retry_delay_s=0.0, sleep_fn=lambda _: None)

    def test_publish_idempotent_monotonic_and_verified(self) -> None:
        built = _valid_snapshot()
        payload = snap.encode_and_validate(built)
        store = FakeStore()

        res1 = snap.publish_snapshot(built, payload, store)
        self.assertEqual(res1["status"], "published")
        self.assertEqual(res1["invalidation_id"], "INV123")
        obj = store.objs[snap.DEFAULT_KEY]
        self.assertEqual(obj["ct"], "application/json; charset=utf-8")
        self.assertEqual(obj["cc"], "public, max-age=60")
        self.assertEqual(obj["meta"]["sha256"], _sha(payload))
        self.assertEqual(obj["meta"]["version"], "0.44.14")
        self.assertEqual(store.invalidations, [f"/{snap.DEFAULT_KEY}"])

        # Re-run is unchanged: no second put, no second invalidation.
        res2 = snap.publish_snapshot(built, payload, store)
        self.assertEqual(res2["status"], "unchanged")
        self.assertEqual(len(store.puts), 1)
        self.assertEqual(len(store.invalidations), 1)

        # Older snapshot must never downgrade CDN.
        r_old, b_old = _release("0.44.2", asset_id=100)
        old_snap, old_payload = snap.build_snapshot(FakeClient([[[r_old]]], b_old))
        res3 = snap.publish_snapshot(old_snap, old_payload, store)
        self.assertEqual(res3["status"], "skipped-older")
        self.assertEqual(res3["existing_version"], "0.44.14")
        self.assertEqual(len(store.puts), 1)

        # Post-put verification catches truncated uploads.
        bad_store = FakeStore(corrupt_after_put=True)
        with self.assertRaises(snap.SnapshotError):
            snap.publish_snapshot(built, payload, bad_store)
        self.assertEqual(bad_store.invalidations, [])

    def test_main_dry_run_and_out_file(self) -> None:
        r2, blobs = _release("0.44.14", asset_id=200)
        client = FakeClient([[[r2]]], blobs)
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "release-snapshot.json"
            rc = snap.main(["--repo", "trycua/cua", "--dry-run", "--out", str(out_path)], client=client)
            self.assertEqual(rc, 0)
            parsed = json.loads(out_path.read_text(encoding="utf-8"))
            self.assertEqual(parsed["version"], "0.44.14")
            self.assertEqual(parsed["schema"], 1)

    def test_cd_cua_spaces_cdn_publish_wiring(self) -> None:
        wf = yaml.safe_load((REPO_ROOT / ".github/workflows/cd-cua-spaces.yml").read_text(encoding="utf-8"))
        job = wf["jobs"]["cdn-publish"]
        self.assertEqual(job["environment"], "cua-driver-release-signing")
        self.assertEqual(job["permissions"].get("id-token"), "write")
        steps = job["steps"]
        aws_idx = next(
            i for i, s in enumerate(steps) if s.get("name") == "Assume the downloads publish role for release snapshot"
        )
        pub_idx = next(
            i for i, s in enumerate(steps) if s.get("name") == "Publish release-snapshot.json to the downloads CDN"
        )
        cdn_idx = next(i for i, s in enumerate(steps) if s.get("uses") == "./.github/actions/publish-downloads-cdn")
        fail_idx = next(
            i for i, s in enumerate(steps) if s.get("name") == "Fail if release-snapshot.json publish failed"
        )
        self.assertLess(aws_idx, pub_idx)
        self.assertLess(pub_idx, cdn_idx)
        self.assertLess(cdn_idx, fail_idx)
        self.assertRegex(steps[aws_idx]["uses"], r"^aws-actions/configure-aws-credentials@[0-9a-f]{40}$")
        self.assertIn("prerelease != 'true'", steps[aws_idx]["if"])
        self.assertIn("prerelease != 'true'", steps[pub_idx]["if"])
        self.assertEqual(steps[pub_idx]["working-directory"], ".")
        self.assertTrue(steps[pub_idx]["continue-on-error"])
        self.assertIn("publish_spaces_release_snapshot.py", steps[pub_idx]["run"])
        self.assertIn("--expected-version", steps[pub_idx]["run"])
        self.assertEqual(steps[fail_idx]["working-directory"], ".")
        self.assertIn("steps.release-snapshot.outcome == 'failure'", steps[fail_idx]["if"])


if __name__ == "__main__":
    unittest.main()

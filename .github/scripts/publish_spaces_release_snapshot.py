#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Build, validate, and publish cua-spaces-latest/release-snapshot.json to the downloads CDN.

Reads stable Cua Spaces releases from GitHub Releases, summarizes the latest release's
release-artifacts.json, validates the full snapshot schema and GitHub release URLs
(fail-closed on any malformed or unexpected value), writes it to
s3://<bucket>/<prefix>cua-spaces-latest/release-snapshot.json with
Cache-Control: public, max-age=60, verifies size and SHA-256 metadata, and invalidates
the CloudFront path.

Only the standard library plus the `aws`, `gh`, and `curl` CLIs are used.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import subprocess
import sys
import time
from pathlib import Path
from typing import Any
from urllib.parse import quote, urlsplit

SCHEMA_VERSION = 1
DEFAULT_BUCKET = "trycua-cua-downloads"
DEFAULT_REGION = "us-west-2"
DEFAULT_DISTRIBUTION = "E2OVJ13Z0CUD0S"
DEFAULT_KEY = "cua-spaces-latest/release-snapshot.json"
CONTENT_TYPE = "application/json; charset=utf-8"
CACHE_CONTROL = "public, max-age=60"

MAX_RELEASES = 20
MAX_PAGES = 10
SCAN_TARGET_RELEASES = MAX_RELEASES + 5
MAX_ASSETS_PER_RELEASE = 32
MAX_MANIFEST_BYTES = 1024 * 1024
MAX_SNAPSHOT_BYTES = 1024 * 1024
MAX_RELEASE_URL = 2048
MAX_SIZE_TEXT = 64

PART = r"(?:0|[1-9]\d{0,8})"
VERSION_RE = re.compile(rf"^({PART})\.({PART})\.({PART})$")
TAG_RE = re.compile(rf"^cua-spaces-v({PART})\.({PART})\.({PART})$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
DIGEST_RE = re.compile(r"^sha256:([0-9a-fA-F]{64})$")
PRINTABLE_ASCII_RE = re.compile(r"^[!-~]+$")
SIZE_TEXT_RE = re.compile(r"^[\x20-\x7e]{1,64}$")
DELIMITER_RE = re.compile(r"""["'<>`{}|^\\]""")
DOT_SEGMENT_RE = re.compile(r"^(?:\.|%2e){1,2}$", re.IGNORECASE)
ENCODED_SEP_RE = re.compile(r"%(?:2f|5c)", re.IGNORECASE)

KEEP_ASSET_RE = re.compile(
    rf"^(release-artifacts\.json|checksums\.txt|cua-spaces-{PART}\.{PART}\.{PART}-"
    r"(darwin-universal\.dmg|windows-(x64|arm64)-setup\.exe|linux-(x64|arm64)\.(deb|AppImage)))$"
)

OS_SUFFIXES = (
    ("mac", "-darwin-universal.dmg"),
    ("windows", "-windows-x64-setup.exe"),
    ("linux", "-linux-x64.deb"),
)
EXPECTED_OS_KEYS = frozenset(os_name for os_name, _ in OS_SUFFIXES)


class SnapshotError(Exception):
    """Raised when snapshot generation, validation, or publishing cannot proceed safely."""


def _is_strict_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def parse_version(raw: Any) -> tuple[int, int, int] | None:
    if not isinstance(raw, str):
        return None
    m = VERSION_RE.fullmatch(raw)
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def parse_tag(raw: Any) -> tuple[int, int, int] | None:
    if not isinstance(raw, str):
        return None
    m = TAG_RE.fullmatch(raw)
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def is_allowed_release_url(raw: Any, repo: str = "trycua/cua") -> bool:
    prefix = f"https://github.com/{repo}/releases/"
    if not isinstance(raw, str) or len(raw) <= len(prefix) or len(raw) > MAX_RELEASE_URL:
        return False
    if not PRINTABLE_ASCII_RE.fullmatch(raw) or DELIMITER_RE.search(raw):
        return False
    if not raw.startswith(prefix):
        return False
    if any(ch in raw for ch in ("@", "?", "#")):
        return False
    after_scheme = raw[len("https://") :]
    if "//" in after_scheme or ENCODED_SEP_RE.search(after_scheme):
        return False
    if any(DOT_SEGMENT_RE.fullmatch(seg) for seg in after_scheme.split("/")):
        return False
    parsed = urlsplit(raw)
    if parsed.scheme != "https" or parsed.netloc != "github.com":
        return False
    if parsed.username is not None or parsed.password is not None:
        return False
    if parsed.query or parsed.fragment:
        return False
    return parsed.geturl() == raw


def format_size(byte_count: Any) -> str | None:
    """Format decimal MB/GB matching JavaScript Math.round()."""
    if isinstance(byte_count, bool) or not isinstance(byte_count, (int, float)):
        return None
    if not math.isfinite(byte_count) or byte_count <= 0:
        return None
    if byte_count >= 1e9:
        return f"{byte_count / 1e9:.1f} GB"
    return f"{math.floor(byte_count / 1e6 + 0.5)} MB"


def _extract_sha256(asset: dict[str, Any]) -> str | None:
    digest = asset.get("digest")
    if not isinstance(digest, str):
        return None
    m = DIGEST_RE.fullmatch(digest)
    return m.group(1).lower() if m else None


def compact_releases(raw_releases: list[Any], repo: str = "trycua/cua") -> list[dict[str, Any]]:
    """Return up to MAX_RELEASES stable cua-spaces releases sorted newest-first."""
    by_version: dict[tuple[int, int, int], dict[str, Any]] = {}
    for rel in raw_releases:
        if not isinstance(rel, dict) or rel.get("draft") or rel.get("prerelease"):
            continue
        tag_name = rel.get("tag_name")
        ver = parse_tag(tag_name)
        if ver is None or ver in by_version:
            continue
        tag_url = f"https://github.com/{repo}/releases/tag/{tag_name}"
        raw_html = rel.get("html_url")
        html_url = raw_html if raw_html == tag_url and is_allowed_release_url(raw_html, repo) else tag_url
        assets_by_name: dict[str, dict[str, Any]] = {}
        raw_assets = rel.get("assets")
        if isinstance(raw_assets, list):
            for asset in raw_assets:
                if not isinstance(asset, dict):
                    continue
                name = asset.get("name")
                if not isinstance(name, str) or not KEEP_ASSET_RE.fullmatch(name):
                    continue
                if name in assets_by_name:
                    continue
                expected_url = f"https://github.com/{repo}/releases/download/{tag_name}/{name}"
                url = asset.get("browser_download_url")
                if url != expected_url or not is_allowed_release_url(url, repo):
                    continue
                entry: dict[str, Any] = {"name": name, "browser_download_url": url}
                sha = _extract_sha256(asset)
                if sha is not None:
                    entry["sha256"] = sha
                assets_by_name[name] = entry
        assets = [assets_by_name[name] for name in sorted(assets_by_name)]
        by_version[ver] = {
            "tag_name": tag_name,
            "draft": False,
            "prerelease": False,
            "html_url": html_url,
            "assets": assets,
        }
    return [by_version[ver] for ver in sorted(by_version, reverse=True)[:MAX_RELEASES]]


def pick_latest_with_manifest(releases: list[dict[str, Any]]) -> dict[str, Any] | None:
    for rel in releases:
        for asset in rel.get("assets", []):
            if asset.get("name") == "release-artifacts.json":
                return rel
    return None


def summarize_manifest(manifest: Any, release: dict[str, Any], repo: str = "trycua/cua") -> dict[str, Any]:
    if not isinstance(manifest, dict):
        raise SnapshotError("release-artifacts.json must be a JSON object")
    versions = manifest.get("versions")
    version = versions.get("app") if isinstance(versions, dict) else None
    if parse_version(version) is None:
        raise SnapshotError("release-artifacts.json has no valid versions.app")
    tag = release["tag_name"]
    expected_version = tag[len("cua-spaces-v") :]
    if version != expected_version:
        raise SnapshotError(f"release-artifacts.json version {version!r} does not match tag {tag!r}")
    artifacts = manifest.get("artifacts")
    if not isinstance(artifacts, list):
        raise SnapshotError("release-artifacts.json artifacts must be a list")

    download_prefix = f"https://github.com/{repo}/releases/download/{tag}/"
    files: dict[str, dict[str, Any] | None] = {}
    for os_name, suffix in OS_SUFFIXES:
        matched = None
        for item in artifacts:
            if not isinstance(item, dict):
                continue
            name = item.get("name")
            if (
                item.get("component") == "app"
                and item.get("version") == version
                and isinstance(name, str)
                and KEEP_ASSET_RE.fullmatch(name)
                and name.startswith(f"cua-spaces-{version}")
                and name.endswith(suffix)
            ):
                matched = item
                break
        if matched is None:
            files[os_name] = None
            continue
        bundle = matched.get("cosign_bundle")
        sigstore = (
            bundle
            if isinstance(bundle, str)
            and bundle.startswith(download_prefix)
            and bundle.endswith(".sigstore.json")
            and is_allowed_release_url(bundle, repo)
            else None
        )
        files[os_name] = {
            "name": matched["name"],
            "size": format_size(matched.get("size")),
            "sigstore": sigstore,
        }

    return {
        "version": version,
        "releaseUrl": f"https://github.com/{repo}/releases/tag/{tag}",
        "checksumsUrl": f"https://github.com/{repo}/releases/download/{tag}/checksums.txt",
        "files": files,
    }


def validate_snapshot(snapshot: Any, repo: str = "trycua/cua") -> None:
    """Strictly validate a release snapshot object; raise SnapshotError on any violation."""
    if not isinstance(snapshot, dict):
        raise SnapshotError("snapshot must be a JSON object")
    schema = snapshot.get("schema")
    if not _is_strict_int(schema) or schema != SCHEMA_VERSION:
        raise SnapshotError(f"snapshot schema must be {SCHEMA_VERSION}")
    version = snapshot.get("version")
    if parse_version(version) is None:
        raise SnapshotError(f"invalid snapshot version: {version!r}")

    releases = snapshot.get("releases")
    if not isinstance(releases, list) or not releases or len(releases) > MAX_RELEASES:
        raise SnapshotError(f"snapshot releases must contain 1..{MAX_RELEASES} entries")

    prev_ver: tuple[int, int, int] | None = None
    seen_tags: set[str] = set()
    latest_manifest_version: str | None = None
    for rel in releases:
        if not isinstance(rel, dict):
            raise SnapshotError("release entry must be an object")
        if rel.get("draft") is not False or rel.get("prerelease") is not False:
            raise SnapshotError("release entry must have draft=false and prerelease=false")
        tag_name = rel.get("tag_name")
        ver = parse_tag(tag_name)
        if ver is None:
            raise SnapshotError(f"invalid release tag_name: {tag_name!r}")
        if tag_name in seen_tags:
            raise SnapshotError(f"duplicate release tag_name: {tag_name}")
        seen_tags.add(tag_name)
        if prev_ver is not None and ver >= prev_ver:
            raise SnapshotError("releases must be strictly sorted newest-first")
        prev_ver = ver

        expected_html = f"https://github.com/{repo}/releases/tag/{tag_name}"
        if rel.get("html_url") != expected_html or not is_allowed_release_url(rel.get("html_url"), repo):
            raise SnapshotError(f"invalid html_url for {tag_name}: {rel.get('html_url')!r}")

        assets = rel.get("assets")
        if not isinstance(assets, list) or len(assets) > MAX_ASSETS_PER_RELEASE:
            raise SnapshotError(f"invalid assets list for {tag_name}")
        seen_assets: set[str] = set()
        for asset in assets:
            if not isinstance(asset, dict):
                raise SnapshotError(f"asset entry in {tag_name} must be an object")
            name = asset.get("name")
            if not isinstance(name, str) or not KEEP_ASSET_RE.fullmatch(name):
                raise SnapshotError(f"disallowed asset name in {tag_name}: {name!r}")
            if name in seen_assets:
                raise SnapshotError(f"duplicate asset {name} in {tag_name}")
            seen_assets.add(name)
            expected_url = f"https://github.com/{repo}/releases/download/{tag_name}/{name}"
            url = asset.get("browser_download_url")
            if url != expected_url or not is_allowed_release_url(url, repo):
                raise SnapshotError(f"invalid asset URL for {tag_name}/{name}: {url!r}")
            if "sha256" in asset and asset["sha256"] is not None:
                sha = asset["sha256"]
                if not isinstance(sha, str) or not SHA256_RE.fullmatch(sha):
                    raise SnapshotError(f"invalid sha256 for {tag_name}/{name}: {sha!r}")
        if latest_manifest_version is None and "release-artifacts.json" in seen_assets:
            latest_manifest_version = tag_name[len("cua-spaces-v") :]

    if latest_manifest_version is None:
        raise SnapshotError("no release entry contains release-artifacts.json")
    if latest_manifest_version != version:
        raise SnapshotError(
            f"snapshot version {version!r} does not match latest manifest release {latest_manifest_version!r}"
        )

    info = snapshot.get("info")
    if not isinstance(info, dict):
        raise SnapshotError("snapshot info must be an object")
    if info.get("version") != version:
        raise SnapshotError("snapshot info.version must match snapshot version")
    tag = f"cua-spaces-v{version}"
    expected_release_url = f"https://github.com/{repo}/releases/tag/{tag}"
    expected_checksums_url = f"https://github.com/{repo}/releases/download/{tag}/checksums.txt"
    if info.get("releaseUrl") != expected_release_url or not is_allowed_release_url(info.get("releaseUrl"), repo):
        raise SnapshotError(f"invalid info.releaseUrl: {info.get('releaseUrl')!r}")
    if info.get("checksumsUrl") != expected_checksums_url or not is_allowed_release_url(
        info.get("checksumsUrl"), repo
    ):
        raise SnapshotError(f"invalid info.checksumsUrl: {info.get('checksumsUrl')!r}")

    files = info.get("files")
    if not isinstance(files, dict) or set(files.keys()) != EXPECTED_OS_KEYS:
        raise SnapshotError("snapshot info.files must contain exactly mac, windows, linux")
    download_prefix = f"https://github.com/{repo}/releases/download/{tag}/"
    for os_name, suffix in OS_SUFFIXES:
        entry = files[os_name]
        if entry is None:
            continue
        if not isinstance(entry, dict):
            raise SnapshotError(f"info.files.{os_name} must be an object or null")
        name = entry.get("name")
        if (
            not isinstance(name, str)
            or not KEEP_ASSET_RE.fullmatch(name)
            or not name.startswith(f"cua-spaces-{version}-")
            or not name.endswith(suffix)
        ):
            raise SnapshotError(f"invalid info.files.{os_name}.name: {name!r}")
        size = entry.get("size")
        if size is not None and (not isinstance(size, str) or len(size) > MAX_SIZE_TEXT or not SIZE_TEXT_RE.fullmatch(size)):
            raise SnapshotError(f"invalid info.files.{os_name}.size: {size!r}")
        sigstore = entry.get("sigstore")
        if sigstore is not None and (
            not isinstance(sigstore, str)
            or not sigstore.startswith(download_prefix)
            or not sigstore.endswith(".sigstore.json")
            or not is_allowed_release_url(sigstore, repo)
        ):
            raise SnapshotError(f"invalid info.files.{os_name}.sigstore: {sigstore!r}")


def encode_and_validate(snapshot: dict[str, Any], repo: str = "trycua/cua") -> bytes:
    payload = (json.dumps(snapshot, indent=2, ensure_ascii=True) + "\n").encode("utf-8")
    if len(payload) > MAX_SNAPSHOT_BYTES:
        raise SnapshotError(f"snapshot payload is {len(payload)} bytes, exceeds {MAX_SNAPSHOT_BYTES}")
    try:
        reparsed = json.loads(payload.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise SnapshotError(f"encoded snapshot is not valid JSON: {exc}") from None
    validate_snapshot(reparsed, repo=repo)
    return payload


class GitHubClient:
    def __init__(self, repo: str):
        self.repo = repo
        self.token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN") or ""

    def list_releases_page(self, page: int, per_page: int = 100) -> list[dict[str, Any]]:
        endpoint = f"repos/{self.repo}/releases?per_page={per_page}&page={page}"
        proc = subprocess.run(["gh", "api", endpoint], capture_output=True, text=True)
        if proc.returncode != 0:
            raise SnapshotError(f"gh api {endpoint} failed: {proc.stderr.strip()[:300]}")
        try:
            data = json.loads(proc.stdout)
        except ValueError as exc:
            raise SnapshotError(f"invalid JSON from {endpoint}: {exc}") from None
        if not isinstance(data, list):
            raise SnapshotError(f"unexpected non-list response from {endpoint}")
        return data

    def download_asset(self, asset: dict[str, Any]) -> bytes:
        asset_id = asset.get("id")
        if not _is_strict_int(asset_id) or asset_id <= 0:
            raise SnapshotError(f"invalid asset id for {asset.get('name')!r}")
        size = asset.get("size")
        if _is_strict_int(size) and size > MAX_MANIFEST_BYTES:
            raise SnapshotError(f"asset {asset.get('name')!r} is too large ({size} bytes)")
        url = f"https://api.github.com/repos/{self.repo}/releases/assets/{asset_id}"
        cmd = [
            "curl",
            "-sSL",
            "--fail",
            "--max-time",
            "30",
            "--max-filesize",
            str(MAX_MANIFEST_BYTES),
            "--retry",
            "3",
            "--retry-all-errors",
            "--retry-delay",
            "2",
            "-H",
            "Accept: application/octet-stream",
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
        ]
        if self.token:
            cmd += ["-H", f"Authorization: Bearer {self.token}"]
        proc = subprocess.run(cmd + [url], capture_output=True)
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", errors="replace").strip()[:300]
            raise SnapshotError(f"download of {asset.get('name')!r} failed (curl exit {proc.returncode}): {err}")
        return proc.stdout


class S3SnapshotStore:
    def __init__(self, bucket: str, region: str, distribution: str):
        self.bucket = bucket
        self.region = region
        self.distribution = distribution

    def _aws(self, *args: str, check: bool = True, input_bytes: bytes | None = None) -> subprocess.CompletedProcess:
        if input_bytes is not None:
            proc = subprocess.run(["aws", *args, "--region", self.region], input=input_bytes, capture_output=True)
        else:
            proc = subprocess.run(["aws", *args, "--region", self.region], capture_output=True, text=True)
        if check and proc.returncode != 0:
            stderr = proc.stderr.decode("utf-8", errors="replace") if isinstance(proc.stderr, bytes) else proc.stderr
            raise SnapshotError(f"aws {' '.join(args[:3])} failed: {stderr.strip()[:400]}")
        return proc

    def head(self, key: str) -> dict[str, Any] | None:
        proc = self._aws("s3api", "head-object", "--bucket", self.bucket, "--key", key, check=False)
        if proc.returncode != 0:
            if re.search(r"\b404\b|Not Found|NoSuchKey", proc.stderr):
                return None
            raise SnapshotError(f"head-object {key} failed: {proc.stderr.strip()[:400]}")
        data = json.loads(proc.stdout)
        meta = data.get("Metadata") or {}
        return {
            "size": data.get("ContentLength"),
            "sha256": meta.get("sha256"),
            "version": meta.get("version"),
            "content_type": data.get("ContentType"),
            "cache_control": data.get("CacheControl"),
        }

    def put_bytes(self, key: str, data: bytes, content_type: str, cache_control: str, metadata: dict[str, str]) -> None:
        meta_arg = ",".join(f"{k}={v}" for k, v in metadata.items())
        self._aws(
            "s3",
            "cp",
            "-",
            f"s3://{self.bucket}/{key}",
            "--only-show-errors",
            "--expected-size",
            str(max(len(data), 1)),
            "--content-type",
            content_type,
            "--cache-control",
            cache_control,
            "--metadata",
            meta_arg,
            input_bytes=data,
        )

    def invalidate(self, path: str) -> str:
        proc = self._aws(
            "cloudfront",
            "create-invalidation",
            "--distribution-id",
            self.distribution,
            "--paths",
            quote(path, safe="/"),
            "--query",
            "Invalidation.Id",
            "--output",
            "text",
        )
        return proc.stdout.strip()


def _collect_raw_releases(client: Any) -> list[dict[str, Any]]:
    collected: list[dict[str, Any]] = []
    stable_seen: set[tuple[int, int, int]] = set()
    for page in range(1, MAX_PAGES + 1):
        batch = client.list_releases_page(page, per_page=100)
        if not batch:
            break
        for rel in batch:
            if not isinstance(rel, dict) or rel.get("draft") or rel.get("prerelease"):
                continue
            ver = parse_tag(rel.get("tag_name"))
            if ver is not None:
                stable_seen.add(ver)
                collected.append(rel)
        if len(batch) < 100 or len(stable_seen) >= SCAN_TARGET_RELEASES:
            break
    return collected


def _find_raw_manifest_asset(raw_releases: list[dict[str, Any]], tag_name: str) -> dict[str, Any] | None:
    for rel in raw_releases:
        if rel.get("tag_name") == tag_name:
            assets = rel.get("assets")
            if isinstance(assets, list):
                for asset in assets:
                    if isinstance(asset, dict) and asset.get("name") == "release-artifacts.json":
                        return asset
    return None


def build_snapshot(
    client: Any,
    repo: str = "trycua/cua",
    expected_version: str | None = None,
    attempts: int = 5,
    retry_delay_s: float = 3.0,
    sleep_fn: Any = time.sleep,
) -> tuple[dict[str, Any], bytes]:
    expected_tuple = None
    if expected_version:
        expected_tuple = parse_version(expected_version)
        if expected_tuple is None:
            raise SnapshotError(f"invalid --expected-version: {expected_version!r}")

    last_reason = "no stable cua-spaces release with release-artifacts.json found"
    raw_releases: list[dict[str, Any]] = []
    releases: list[dict[str, Any]] = []
    latest: dict[str, Any] | None = None
    for attempt in range(1, max(attempts, 1) + 1):
        raw_releases = _collect_raw_releases(client)
        releases = compact_releases(raw_releases, repo=repo)
        latest = pick_latest_with_manifest(releases)
        if latest is not None:
            latest_tuple = parse_tag(latest["tag_name"])
            assert latest_tuple is not None
            if expected_tuple is None or latest_tuple >= expected_tuple:
                break
            last_reason = (
                f"newest stable release with release-artifacts.json is {latest['tag_name']}, "
                f"older than expected cua-spaces-v{expected_version}"
            )
            latest = None
        if attempt < attempts and expected_tuple is not None:
            sleep_fn(retry_delay_s)

    if latest is None:
        raise SnapshotError(last_reason)

    raw_asset = _find_raw_manifest_asset(raw_releases, latest["tag_name"])
    if raw_asset is None:
        raise SnapshotError(f"release-artifacts.json metadata missing for {latest['tag_name']}")
    manifest_bytes = client.download_asset(raw_asset)
    if len(manifest_bytes) > MAX_MANIFEST_BYTES:
        raise SnapshotError(f"release-artifacts.json exceeds {MAX_MANIFEST_BYTES} bytes")
    expected_size = raw_asset.get("size")
    if _is_strict_int(expected_size) and len(manifest_bytes) != expected_size:
        raise SnapshotError(
            f"release-artifacts.json size mismatch: got {len(manifest_bytes)} bytes, expected {expected_size}"
        )
    expected_sha = _extract_sha256(raw_asset)
    if expected_sha is not None:
        got_sha = hashlib.sha256(manifest_bytes).hexdigest()
        if got_sha != expected_sha:
            raise SnapshotError(
                f"release-artifacts.json sha256 mismatch: got {got_sha}, expected {expected_sha}"
            )
    try:
        manifest = json.loads(manifest_bytes.decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as exc:
        raise SnapshotError(f"release-artifacts.json is not valid JSON: {exc}") from None

    info = summarize_manifest(manifest, latest, repo=repo)
    snapshot = {
        "schema": SCHEMA_VERSION,
        "version": info["version"],
        "info": info,
        "releases": releases,
    }
    payload = encode_and_validate(snapshot, repo=repo)
    return snapshot, payload


def publish_snapshot(
    snapshot: dict[str, Any],
    payload: bytes,
    store: Any,
    key: str = DEFAULT_KEY,
    invalidate: bool = True,
) -> dict[str, Any]:
    version = snapshot["version"]
    new_tuple = parse_version(version)
    if new_tuple is None:
        raise SnapshotError(f"invalid snapshot version: {version!r}")
    sha256_hex = hashlib.sha256(payload).hexdigest()

    existing = store.head(key)
    if existing:
        if existing.get("sha256") == sha256_hex and existing.get("size") == len(payload):
            return {"status": "unchanged", "version": version, "sha256": sha256_hex, "size": len(payload), "key": key}
        existing_tuple = parse_version(existing.get("version"))
        if existing_tuple is not None and existing_tuple > new_tuple:
            return {
                "status": "skipped-older",
                "version": version,
                "existing_version": existing["version"],
                "sha256": sha256_hex,
                "size": len(payload),
                "key": key,
            }

    metadata = {
        "sha256": sha256_hex,
        "version": version,
        "schema": str(SCHEMA_VERSION),
        "source-tag": "cua-spaces-latest",
    }
    store.put_bytes(key, payload, CONTENT_TYPE, CACHE_CONTROL, metadata)
    after = store.head(key)
    if not after or after.get("size") != len(payload) or after.get("sha256") != sha256_hex:
        raise SnapshotError(f"uploaded {key} failed post-put verification: {after!r}")

    invalidation_id = ""
    if invalidate:
        invalidation_id = store.invalidate("/" + key.lstrip("/"))
    return {
        "status": "published",
        "version": version,
        "sha256": sha256_hex,
        "size": len(payload),
        "key": key,
        "invalidation_id": invalidation_id,
    }


def _write_step_summary(lines: list[str]) -> None:
    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        with open(summary_path, "a", encoding="utf-8") as fh:
            fh.write("\n".join(lines) + "\n")


def main(argv: list[str] | None = None, client: Any = None, store: Any = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "trycua/cua"))
    parser.add_argument("--bucket", default=DEFAULT_BUCKET)
    parser.add_argument("--region", default=DEFAULT_REGION)
    parser.add_argument("--distribution", default=DEFAULT_DISTRIBUTION)
    parser.add_argument("--prefix", default="", help="optional key prefix, e.g. test/")
    parser.add_argument("--key", default=DEFAULT_KEY)
    parser.add_argument("--expected-version", default="", help="stable X.Y.Z version expected to be published")
    parser.add_argument("--attempts", type=int, default=5)
    parser.add_argument("--retry-delay", type=float, default=3.0)
    parser.add_argument("--dry-run", action="store_true", help="build and validate without uploading or using AWS")
    parser.add_argument("--no-invalidate", action="store_true", help="skip CloudFront invalidation after upload")
    parser.add_argument("--out", default="", help="optional local path to write the validated JSON")
    args = parser.parse_args(argv)

    if not REPO_RE.fullmatch(args.repo):
        parser.error(f"invalid --repo: {args.repo!r}")
    prefix = args.prefix
    if prefix and not prefix.endswith("/"):
        prefix += "/"
    key = f"{prefix}{args.key.lstrip('/')}"

    try:
        gh_client = client or GitHubClient(args.repo)
        snapshot, payload = build_snapshot(
            gh_client,
            repo=args.repo,
            expected_version=args.expected_version or None,
            attempts=args.attempts,
            retry_delay_s=args.retry_delay,
        )
        if args.out:
            Path(args.out).write_bytes(payload)
        sha256_hex = hashlib.sha256(payload).hexdigest()
        if args.dry_run:
            msg = (
                f"dry-run: {key} version={snapshot['version']} "
                f"releases={len(snapshot['releases'])} bytes={len(payload)} sha256={sha256_hex}"
            )
            print(msg)
            return 0
        s3_store = store or S3SnapshotStore(args.bucket, args.region, args.distribution)
        result = publish_snapshot(snapshot, payload, s3_store, key=key, invalidate=not args.no_invalidate)
        status = result["status"]
        if status == "skipped-older":
            print(
                f"::warning::skipping {key}: built {result['version']}, "
                f"but CDN already holds newer {result['existing_version']}"
            )
        else:
            extra = f" invalidation={result['invalidation_id']}" if result.get("invalidation_id") else ""
            print(
                f"{status}: s3://{args.bucket}/{key} version={result['version']} "
                f"releases={len(snapshot['releases'])} bytes={result['size']} sha256={result['sha256']}{extra}"
            )
        _write_step_summary(
            [
                "### Cua Spaces release snapshot",
                "",
                f"- status: `{status}`",
                f"- key: `{key}`",
                f"- version: `{result['version']}` ({len(snapshot['releases'])} releases)",
                f"- bytes: `{result['size']}`",
                f"- sha256: `{result['sha256']}`",
            ]
        )
        return 0
    except SnapshotError as exc:
        print(f"::error title=Release snapshot publish failed::{exc}", file=sys.stderr)
        _write_step_summary([f"- ERROR: release snapshot publish failed: `{exc}`"])
        return 1


if __name__ == "__main__":
    sys.exit(main())

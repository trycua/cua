#!/usr/bin/env python3
"""Never let an older release regress a rolling Cua Spaces feed or manifest.

Two Cua Spaces CD runs can finish out of order (for example, 0.38.12 finishing
after 0.38.13, or 0.46.10 finishing after 0.46.11). Even when a feed was merged
during the build job (as make-appcast.sh does), uploading it later with
--clobber can overwrite a newer concurrent release unless the publish step reads
and compares against the live rolling asset right before uploading.

  python3 feed_monotonic.py select FEED_DIR OUT_DIR --repo R [--tag T]
      Copies each FEED_DIR/*.yml to OUT_DIR unless the feed of the same name
      already published on the rolling release names a higher semver version;
      the skip is logged. An equal version is kept (a re-run republishes the
      same feed). The caller uploads OUT_DIR/*.yml.

  python3 feed_monotonic.py select-manifest CANDIDATE OUT --component C \
      --repo R [--tag T] [--asset release-artifacts.json]
      Writes OUT unless the published manifest already names a higher semver for
      component C. When publishing, preserves any strictly newer sibling
      component (e.g. a newer cli published concurrently) and any strictly newer
      per-platform entry for component C, using the one-artifact-per-line JSON
      format expected by install.sh.

  python3 feed_monotonic.py merge-appcast CANDIDATE OUT --repo R [--tag T] \
      [--asset cua-spaces-appcast.xml] [--paused-asset cua-spaces-appcast-paused.xml] \
      [--version V] [--max-versions 10]
      Merges <item> entries from CANDIDATE into the published Sparkle appcast at
      publish time, keeping existing live items on ties (except refreshing
      --version on an equal or newer sparkle:version), sorting newest-first,
      capping at --max-versions per channel, skipping paused items, and refusing
      to lower the top semver or sparkle:version of any channel. Writes OUT only
      when the merged feed differs from live (or when no live feed exists yet).

All subcommands fail closed (non-zero exit, no output written) if GitHub cannot
be queried or if a candidate or published asset is malformed.
"""

from __future__ import annotations

import argparse
import copy
import io
import json
import re
import shutil
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

SEMVER = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?\Z")
BUILD_VERSION = re.compile(r"^\d+(?:\.\d+)*\Z")
MANIFEST_SCHEMA = 1
SAFE_MANIFEST_STR = re.compile(r'^[^"\\\x00-\x1f]*\Z')
SPARKLE_NS = "http://www.andymatuschak.org/xml-namespaces/sparkle"
DEFAULT_MAX_APPCAST_VERSIONS = 10

ET.register_namespace("sparkle", SPARKLE_NS)


def feed_version(text):
    m = re.search(r"^version:\s*['\"]?([^'\"\s]+)['\"]?\s*$", text, re.M)
    if not m:
        raise ValueError("no top-level version: in feed")
    return m.group(1)


def semver_key(version):
    """Sortable key following semver 2.0 precedence (build metadata ignored)."""
    if not isinstance(version, str):
        raise ValueError("not a semver version: %r" % (version,))
    m = SEMVER.match(version)
    if not m:
        raise ValueError("not a semver version: %r" % version)
    core = tuple(int(m.group(i)) for i in (1, 2, 3))
    if m.group(4) is None:
        return core, (1,)  # a release outranks any of its prereleases
    parts = m.group(4).split(".")
    if any(not p for p in parts):
        raise ValueError("not a semver version: %r" % version)
    ids = tuple((0, int(p), "") if p.isdigit() else (1, 0, p) for p in parts)
    return core, (0,) + ids


def is_older(candidate, published):
    return semver_key(candidate) < semver_key(published)


def select(feed_dir, out_dir, published_text):
    """published_text(name) -> text of the published feed, or None if absent."""
    out_dir.mkdir(parents=True, exist_ok=True)
    kept = []
    for path in sorted(feed_dir.glob("*.yml")):
        mine = feed_version(path.read_text(encoding="utf-8"))
        theirs_text = published_text(path.name)
        if theirs_text is not None:
            theirs = feed_version(theirs_text)
            if is_older(mine, theirs):
                print("::warning::skipping %s: this run's %s is older than the published %s" % (path.name, mine, theirs))
                continue
        print("%s: publishing %s" % (path.name, mine))
        shutil.copy(path, out_dir / path.name)
        kept.append(path.name)
    return kept


def _parse_manifest(text, label):
    if not isinstance(text, str) or not text.strip():
        raise ValueError("%s: empty JSON" % label)
    try:
        data = json.loads(text)
    except ValueError as exc:
        raise ValueError("%s: invalid JSON: %s" % (label, exc))
    if not isinstance(data, dict):
        raise ValueError("%s: root must be a JSON object" % label)
    if data.get("schema") != MANIFEST_SCHEMA:
        raise ValueError("%s: unsupported schema %r" % (label, data.get("schema")))
    versions = data.get("versions")
    if not isinstance(versions, dict):
        raise ValueError("%s: versions must be a JSON object" % label)
    for comp, ver in versions.items():
        if not isinstance(comp, str) or not comp:
            raise ValueError("%s: invalid component key %r" % (label, comp))
        try:
            semver_key(ver)
        except ValueError as exc:
            raise ValueError("%s: versions.%s: %s" % (label, comp, exc))
    artifacts = data.get("artifacts")
    if not isinstance(artifacts, list):
        raise ValueError("%s: artifacts must be a list" % label)
    for idx, row in enumerate(artifacts):
        if not isinstance(row, dict):
            raise ValueError("%s: artifacts[%d] must be a JSON object" % (label, idx))
        for field in ("component", "platform", "kind"):
            val = row.get(field)
            if not isinstance(val, str) or not val:
                raise ValueError("%s: artifacts[%d].%s must be a non-empty string" % (label, idx, field))
        try:
            semver_key(row.get("version"))
        except ValueError as exc:
            raise ValueError("%s: artifacts[%d].version: %s" % (label, idx, exc))
    return data


def _render_manifest(manifest):
    """JSON with one artifact object per line (matching scripts/install/release_manifest.py)."""
    for artifact in manifest["artifacts"]:
        for key, value in artifact.items():
            if isinstance(value, str) and not SAFE_MANIFEST_STR.match(value):
                raise ValueError("unsafe characters in artifact %s: %r" % (key, value))
    head = {k: v for k, v in manifest.items() if k != "artifacts"}
    lines = ["{"]
    for key, value in head.items():
        lines.append("  %s: %s," % (json.dumps(key), json.dumps(value, separators=(", ", ": "))))
    lines.append('  "artifacts": [')
    rows = [json.dumps(a, separators=(",", ":")) for a in manifest["artifacts"]]
    lines.extend("    %s%s" % (row, "," if i < len(rows) - 1 else "") for i, row in enumerate(rows))
    lines.append("  ]")
    lines.append("}")
    return "\n".join(lines) + "\n"


def select_manifest_text(candidate_text, published_text, component, asset_name="release-artifacts.json"):
    """Return manifest text to publish, or None if candidate regresses component."""
    cand = _parse_manifest(candidate_text, "candidate %s" % asset_name)
    mine = cand["versions"].get(component)
    if mine is None:
        raise ValueError("candidate %s: missing versions.%s" % (asset_name, component))
    mine_key = semver_key(mine)
    if published_text is None:
        print("%s: publishing %s %s" % (asset_name, component, mine))
        return candidate_text
    live = _parse_manifest(published_text, "published %s" % asset_name)
    theirs = live["versions"].get(component)
    if theirs is not None and mine_key < semver_key(theirs):
        print("::warning::skipping %s: this run's %s %s is older than the published %s"
              % (asset_name, component, mine, theirs))
        return None

    merged_versions = dict(cand["versions"])
    preserved_siblings = set()
    overridden = False
    for other in sorted(set(live["versions"]) - {component}):
        live_v = live["versions"][other]
        cand_v = cand["versions"].get(other)
        if cand_v is None or semver_key(cand_v) < semver_key(live_v):
            merged_versions[other] = live_v
            preserved_siblings.add(other)
            overridden = True
            print("::notice::%s: preserving newer published %s %s over %s"
                  % (asset_name, other, live_v, cand_v if cand_v is not None else "absent"))

    merged_artifacts = []
    other_components = sorted(
        (set(merged_versions) | {a["component"] for a in live["artifacts"]} | {a["component"] for a in cand["artifacts"]})
        - {component}
    )
    for other in other_components:
        if other in preserved_siblings:
            merged_artifacts.extend(a for a in live["artifacts"] if a["component"] == other)
        else:
            merged_artifacts.extend(a for a in cand["artifacts"] if a["component"] == other)

    cand_by_plat = {}
    for row in cand["artifacts"]:
        if row["component"] == component:
            cand_by_plat.setdefault(row["platform"], []).append(row)
    live_by_plat = {}
    for row in live["artifacts"]:
        if row["component"] == component:
            live_by_plat.setdefault(row["platform"], []).append(row)

    for plat in sorted(cand_by_plat):
        c_rows = cand_by_plat[plat]
        l_rows = live_by_plat.get(plat, [])
        if l_rows:
            c_max = max(semver_key(a["version"]) for a in c_rows)
            l_max = max(semver_key(a["version"]) for a in l_rows)
            if l_max > c_max:
                merged_artifacts.extend(l_rows)
                overridden = True
                print("::notice::%s: preserving newer published %s/%s artifact entries"
                      % (asset_name, component, plat))
                continue
        merged_artifacts.extend(c_rows)

    if not overridden:
        print("%s: publishing %s %s" % (asset_name, component, mine))
        return candidate_text

    merged_artifacts.sort(key=lambda a: (a["component"], a["platform"], a["kind"]))
    merged = {}
    for key, value in cand.items():
        if key == "versions":
            merged["versions"] = merged_versions
        elif key == "artifacts":
            merged["artifacts"] = merged_artifacts
        else:
            merged[key] = value
    print("%s: publishing %s %s (merged with newer published entries)" % (asset_name, component, mine))
    return _render_manifest(merged)


def select_manifest(candidate_path, out_path, published_text, component, asset_name="release-artifacts.json"):
    """Write out_path if candidate should be published; return True when written."""
    candidate_path = Path(candidate_path)
    out_path = Path(out_path)
    if out_path.exists():
        out_path.unlink()
    cand_text = candidate_path.read_text(encoding="utf-8")
    result = select_manifest_text(cand_text, published_text(asset_name), component, asset_name=asset_name)
    if result is None:
        return False
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(result, encoding="utf-8")
    return True


def _build_key(build, label):
    if not isinstance(build, str) or not BUILD_VERSION.match(build):
        raise ValueError("%s: invalid sparkle:version %r" % (label, build))
    return tuple(int(p) for p in build.split("."))


def _item_meta(item, label):
    short = (item.findtext("{%s}shortVersionString" % SPARKLE_NS) or item.findtext("title") or "").strip()
    if not short:
        raise ValueError("%s: appcast item is missing sparkle:shortVersionString and title" % label)
    try:
        s_key = semver_key(short)
    except ValueError as exc:
        raise ValueError("%s: %s" % (label, exc))
    build = (item.findtext("{%s}version" % SPARKLE_NS) or "").strip()
    b_key = _build_key(build, "%s (%s)" % (label, short))
    raw_channel = item.findtext("{%s}channel" % SPARKLE_NS)
    channel = raw_channel.strip() if raw_channel and raw_channel.strip() else None
    return channel, short, build, s_key, b_key


def _parse_appcast(xml_text, label):
    if not isinstance(xml_text, str) or not xml_text.strip():
        raise ValueError("%s: empty appcast XML" % label)
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError as exc:
        raise ValueError("%s: malformed XML: %s" % (label, exc))
    if root.tag != "rss":
        raise ValueError("%s: expected <rss> root element, got <%s>" % (label, root.tag))
    channel_el = root.find("channel")
    if channel_el is None:
        raise ValueError("%s: missing <channel> element" % label)
    entries = [(item, _item_meta(item, label)) for item in channel_el.findall("item")]
    return root, channel_el, entries


def _canonical_item_bytes(item):
    clone = copy.deepcopy(item)
    clone.tail = None
    ET.indent(clone, space="    ")
    return ET.tostring(clone, encoding="utf-8")


def _serialize_appcast(root):
    tree = ET.ElementTree(root)
    ET.indent(tree, space="    ")
    buf = io.BytesIO()
    tree.write(buf, encoding="utf-8", xml_declaration=True)
    return buf.getvalue().decode("utf-8")


def _insert_item(table, item, meta, prefer_new):
    key = (meta[0], meta[1])
    existing = table.get(key)
    if existing is None:
        table[key] = (item, meta)
        return
    old_b_key = existing[1][4]
    new_b_key = meta[4]
    if new_b_key > old_b_key or (new_b_key == old_b_key and prefer_new):
        table[key] = (item, meta)


def merge_appcast(
    candidate_text,
    published_text,
    *,
    target_version=None,
    max_per_channel=DEFAULT_MAX_APPCAST_VERSIONS,
    paused_text=None,
    asset_name="cua-spaces-appcast.xml",
):
    """Merge candidate appcast XML into published XML without regressing any channel.

    Returns (merged_xml, changed). Raises ValueError on malformed inputs or if
    the result would drop or regress the top version of any live channel.
    """
    if max_per_channel is not None and max_per_channel < 1:
        raise ValueError("max_per_channel must be >= 1")
    if target_version is not None:
        target_version = target_version.strip()
        semver_key(target_version)

    cand_root, _, cand_entries = _parse_appcast(candidate_text, "candidate %s" % asset_name)
    if not cand_entries:
        raise ValueError("candidate %s: no <item> entries found" % asset_name)
    cand_by_key = {}
    for item, meta in cand_entries:
        _insert_item(cand_by_key, item, meta, prefer_new=False)
    target_meta = None
    if target_version is not None:
        matches = [meta for _, meta in cand_by_key.values() if meta[1] == target_version]
        if not matches:
            raise ValueError("candidate %s: missing item for version %s" % (asset_name, target_version))
        target_meta = max(matches, key=lambda m: (m[3], m[4]))

    paused_keys = set()
    if paused_text is not None:
        _, _, paused_entries = _parse_appcast(paused_text, "paused appcast")
        paused_keys = {(m[0], m[1]) for _, m in paused_entries}

    merged = {}
    live_entries = []
    live_top_by_channel = {}
    if published_text is not None:
        live_root, _, live_entries = _parse_appcast(published_text, "published %s" % asset_name)
        for item, meta in live_entries:
            _insert_item(merged, item, meta, prefer_new=False)
            ch, short, _, s_key, b_key = meta
            prev = live_top_by_channel.get(ch)
            if prev is None:
                live_top_by_channel[ch] = (s_key, b_key, (s_key, b_key), short)
            else:
                max_s = s_key if s_key > prev[0] else prev[0]
                max_b = b_key if b_key > prev[1] else prev[1]
                pair = (s_key, b_key)
                top_pair, top_short = (pair, short) if pair > prev[2] else (prev[2], prev[3])
                live_top_by_channel[ch] = (max_s, max_b, top_pair, top_short)
        base_root = copy.deepcopy(live_root)
    else:
        base_root = copy.deepcopy(cand_root)

    live_keys = set(merged)
    for key, (item, meta) in cand_by_key.items():
        if key in paused_keys and key not in live_keys:
            print("::warning::%s: skipping paused item %s" % (asset_name, meta[1]))
            continue
        prefer_new = target_version is not None and meta[1] == target_version
        _insert_item(merged, item, meta, prefer_new=prefer_new)

    by_channel = {}
    for entry in merged.values():
        by_channel.setdefault(entry[1][0], []).append(entry)

    kept = []
    for ch in sorted(by_channel, key=lambda c: (c is not None, c or "")):
        ch_entries = by_channel[ch]
        ch_entries.sort(key=lambda e: e[1][1])
        ch_entries.sort(key=lambda e: (e[1][3], e[1][4]), reverse=True)
        if max_per_channel is not None:
            ch_entries = ch_entries[:max_per_channel]
        kept.extend(ch_entries)

    kept.sort(key=lambda e: (e[1][0] or "", e[1][1]))
    kept.sort(key=lambda e: (e[1][3], e[1][4]), reverse=True)

    for ch, (live_max_s, live_max_b, _, live_top_short) in live_top_by_channel.items():
        ch_kept = [m for _, m in kept if m[0] == ch]
        if not ch_kept:
            raise ValueError(
                "%s: merge dropped all items for channel %s (was %s)" % (asset_name, ch or "stable", live_top_short)
            )
        if max(m[3] for m in ch_kept) < live_max_s or max(m[4] for m in ch_kept) < live_max_b:
            raise ValueError(
                "%s: merge would regress channel %s below published %s" % (asset_name, ch or "stable", live_top_short)
            )

    base_channel = base_root.find("channel")
    for old in list(base_channel.findall("item")):
        base_channel.remove(old)
    for item, _meta in kept:
        base_channel.append(copy.deepcopy(item))
    merged_xml = _serialize_appcast(base_root)

    if not kept:
        print("::warning::skipping %s: no unpaused items to publish" % asset_name)
        return merged_xml, False

    if published_text is None:
        changed = True
    else:
        live_sig = [_canonical_item_bytes(item) for item, _ in live_entries]
        kept_sig = [_canonical_item_bytes(item) for item, _ in kept]
        changed = kept_sig != live_sig

    if target_meta is not None:
        live_ch = live_top_by_channel.get(target_meta[0])
        is_stale = live_ch is not None and (target_meta[3] < live_ch[0] or target_meta[4] < live_ch[1])
        if is_stale and not changed:
            print("::warning::skipping %s: this run's %s is older than the published %s and no items changed"
                  % (asset_name, target_version, live_ch[3]))
        elif is_stale and changed:
            print("::warning::%s: this run's %s is older than the published %s; keeping %s on top while merging history"
                  % (asset_name, target_version, live_ch[3], live_ch[3]))
        elif not changed:
            print("%s: unchanged for %s; skipping upload" % (asset_name, target_version))
        else:
            print("%s: publishing %s (%d items)" % (asset_name, target_version, len(kept)))
    else:
        if not changed:
            print("%s: unchanged; skipping upload" % asset_name)
        else:
            print("%s: publishing top %s (%d items)" % (asset_name, kept[0][1][1], len(kept)))
    return merged_xml, changed


def merge_appcast_file(
    candidate_path,
    out_path,
    published_text,
    *,
    asset_name="cua-spaces-appcast.xml",
    paused_asset=None,
    target_version=None,
    max_per_channel=DEFAULT_MAX_APPCAST_VERSIONS,
):
    """Merge candidate_path with published appcast; write out_path only when changed."""
    candidate_path = Path(candidate_path)
    out_path = Path(out_path)
    if out_path.exists():
        out_path.unlink()
    cand_text = candidate_path.read_text(encoding="utf-8")
    live_text = published_text(asset_name)
    paused_text = published_text(paused_asset) if paused_asset else None
    merged_xml, changed = merge_appcast(
        cand_text,
        live_text,
        target_version=target_version,
        max_per_channel=max_per_channel,
        paused_text=paused_text,
        asset_name=asset_name,
    )
    if not changed:
        return False
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(merged_xml, encoding="utf-8")
    return True


def gh_published(repo, tag):
    assets = json.loads(subprocess.run(
        ["gh", "release", "view", tag, "--repo", repo, "--json", "assets"],
        check=True, capture_output=True, text=True).stdout)["assets"]
    names = {a["name"] for a in assets}

    def fetch(name):
        if name not in names:
            return None
        with tempfile.TemporaryDirectory() as d:
            subprocess.run(["gh", "release", "download", tag, "--pattern", name, "--dir", d, "--repo", repo, "--clobber"],
                           check=True, capture_output=True)
            return (Path(d) / name).read_text(encoding="utf-8")
    return fetch


def main(argv):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_select = sub.add_parser("select")
    p_select.add_argument("feed_dir", type=Path)
    p_select.add_argument("out_dir", type=Path)
    p_select.add_argument("--repo", required=True)
    p_select.add_argument("--tag", default="cua-spaces-latest")

    p_manifest = sub.add_parser("select-manifest")
    p_manifest.add_argument("candidate", type=Path)
    p_manifest.add_argument("out", type=Path)
    p_manifest.add_argument("--component", choices=("app", "cli"), required=True)
    p_manifest.add_argument("--repo", required=True)
    p_manifest.add_argument("--tag", default="cua-install-latest")
    p_manifest.add_argument("--asset", default="release-artifacts.json")

    p_appcast = sub.add_parser("merge-appcast")
    p_appcast.add_argument("candidate", type=Path)
    p_appcast.add_argument("out", type=Path)
    p_appcast.add_argument("--repo", required=True)
    p_appcast.add_argument("--tag", default="cua-spaces-latest")
    p_appcast.add_argument("--asset", default="cua-spaces-appcast.xml")
    p_appcast.add_argument("--paused-asset", default=None)
    p_appcast.add_argument("--version", default=None)
    p_appcast.add_argument("--max-versions", type=int, default=DEFAULT_MAX_APPCAST_VERSIONS)

    a = ap.parse_args(argv)
    if a.cmd in ("select-manifest", "merge-appcast") and a.out.exists():
        a.out.unlink()
    try:
        fetch = gh_published(a.repo, a.tag)
        if a.cmd == "select":
            select(a.feed_dir, a.out_dir, fetch)
        elif a.cmd == "select-manifest":
            select_manifest(a.candidate, a.out, fetch, a.component, asset_name=a.asset)
        elif a.cmd == "merge-appcast":
            merge_appcast_file(
                a.candidate,
                a.out,
                fetch,
                asset_name=a.asset,
                paused_asset=a.paused_asset,
                target_version=a.version,
                max_per_channel=a.max_versions,
            )
    except subprocess.CalledProcessError as exc:
        raw = exc.stderr or exc.stdout or ""
        if isinstance(raw, bytes):
            raw = raw.decode("utf-8", "replace")
        detail = raw.strip()
        print("::error::feed_monotonic: gh command failed (exit %d)%s" % (exc.returncode, ": " + detail if detail else ""),
              file=sys.stderr)
        return 1
    except (ValueError, OSError) as exc:
        print("::error::feed_monotonic: %s" % exc, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env python3
"""Fail if any tracked lockfile or manifest is below the versions that distrust
the compromised eMudhra intermediates (reported 2026-10-17, CUA-1948).

Checks, over `git ls-files`:
  - Cargo.lock: rustls-webpki >= 0.103.16 (rejects paths through the eight
    compromised intermediate keys); webpki-roots 1.x >= 1.0.10 (drops emSign
    ECC Root CA - G3). webpki-roots 0.26.x has no fix upstream; the webpki
    check covers it (see libs/cua/crates/cua-spacesd-client/tests/emudhra_distrust.rs).
  - uv.lock / requirements*.txt pins: certifi >= 2026.10.19.
  - package.json / package-lock.json / pnpm-lock.yaml: Electron >= 42.11.16,
    43.8.1, 44.9.1 on those lines, any later major.
  - Dockerfiles: any that install ca-certificates carry the eMudhra distrust block.
  - go.mod: toolchain (or go) directive >= go1.26.10 on 1.26, >= go1.27.3 on 1.27+.
Offline and fast. Exit 1 listing every offender. A file or version that cannot
be read is an offender too: what was not checked must not pass.
"""
import json
import os
import re
import subprocess
import sys
from pathlib import Path

MIN_WEBPKI = (0, 103, 16)
MIN_WEBPKI_ROOTS_1 = (1, 0, 10)
MIN_CERTIFI = (2026, 10, 19)
MIN_ELECTRON = {42: (42, 11, 16), 43: (43, 8, 1), 44: (44, 9, 1)}
MIN_GO = {26: (1, 26, 10), 27: (1, 27, 3)}


def ver(s):
    m = re.match(r"v?(\d+)(?:\.(\d+))?(?:\.(\d+))?", s.strip())
    return tuple(int(x or 0) for x in m.groups()) if m else None


def lock_packages(text):
    """Yield (name, version) for [[package]] tables of a Cargo.lock / uv.lock."""
    for m in re.finditer(r'^name = "([^"]+)"\nversion = "([^"]+)"', text, re.M):
        yield m.group(1), m.group(2)


def check_cargo_lock(text):
    bad = []
    for name, v in lock_packages(text):
        t = ver(v)
        if name == "rustls-webpki" and t < MIN_WEBPKI:
            bad.append(f"rustls-webpki {v} < 0.103.16")
        if name == "webpki-roots" and t[0] == 1 and t < MIN_WEBPKI_ROOTS_1:
            bad.append(f"webpki-roots {v} < 1.0.10")
    return bad


def check_uv_lock(text):
    return [f"certifi {v} < 2026.10.19" for n, v in lock_packages(text) if n == "certifi" and ver(v) < MIN_CERTIFI]


def check_requirements(text):
    bad = []
    for line in text.splitlines():
        m = re.match(r"\s*certifi\s*(?:\[[^\]]*\])?\s*((?:[=<>~!]).*)", line, re.I)
        if not m:
            continue
        # Every bound that keeps the version down, up to a marker, hash or comment.
        for op, v in re.findall(r"(===|==|<=|<|~=)\s*([0-9.]+)", re.split(r"[;#\\]|\s--", m.group(1))[0]):
            if ver(v) < MIN_CERTIFI or (op == "<" and ver(v) == MIN_CERTIFI):
                bad.append(f"certifi {op}{v} < 2026.10.19")
    return bad


def electron_ok(v):
    """Whether the locked version `v` is on a fixed line. False when it cannot be read."""
    t = ver(v or "")
    if t is None:
        return False
    if t[0] > max(MIN_ELECTRON):
        return True
    return t[0] in MIN_ELECTRON and t >= MIN_ELECTRON[t[0]]


def electron_spec_ok(spec):
    """Whether every alternative of a package.json version range starts on a fixed line."""
    spec = re.sub(r"^npm:electron@", "", spec.strip())
    if spec == "latest":
        return True
    # An alternative that opens with < has no lower bound, so electron_ok cannot read it.
    return all(electron_ok(re.sub(r"^(\^|~|>=|>|=)\s*", "", part.strip())) for part in spec.split("||"))


def load_json(text):
    """The object in `text`, or None when it does not hold one."""
    try:
        d = json.loads(text)
    except ValueError:
        return None
    return d if isinstance(d, dict) else None


NOT_JSON = "is not a JSON object, so its Electron version cannot be checked"


def check_package_json(text):
    d = load_json(text)
    if d is None:
        return [NOT_JSON]
    bad = []
    for sect in ("dependencies", "devDependencies", "optionalDependencies"):
        spec = (d.get(sect) or {}).get("electron")
        if spec and not electron_spec_ok(spec):
            bad.append(f"electron {spec} is not on a fixed line (42.11.16, 43.8.1, 44.9.1)")
    return bad


def locked_electrons(d):
    """Yield the version of each Electron in a package-lock.json of any lockfileVersion."""
    for k, p in (d.get("packages") or {}).items():
        if (k.endswith("node_modules/electron") or p.get("name") == "electron" and k) and not p.get("link"):
            yield p.get("version")
    if not d.get("packages"):
        # lockfileVersion 1 nests `dependencies` instead.
        pending = [d]
        while pending:
            for k, p in (pending.pop().get("dependencies") or {}).items():
                if k == "electron":
                    yield p.get("version")
                pending.append(p)


def check_package_lock(text):
    d = load_json(text)
    if d is None:
        return [NOT_JSON]
    return [f"locked electron {v} is not on a fixed line" for v in locked_electrons(d) if not electron_ok(v)]


def check_pnpm_lock(text):
    # electron@1.2.3 today; /electron@1.2.3 and /electron/1.2.3 in older lockfiles.
    found = re.findall(r"^  '?/?electron[@/](\d[^:(_']*)", text, re.M)
    return [f"locked electron {m} is not on a fixed line" for m in found if not electron_ok(m)]


def check_go_mod(text):
    tc = re.search(r"^toolchain go(\S+)", text, re.M)
    go = re.search(r"^go (\S+)", text, re.M)
    v = ver((tc or go).group(1)) if (tc or go) else None
    if v is None:
        return []
    if len(v) == 3 and v[0] == 1:
        need = MIN_GO.get(v[1])
        if (need is None and v[1] < 26) or (need and v < need):
            return [f"Go {'.'.join(map(str, v))} is below 1.26.10 / 1.27.3"]
    return []


def check_dockerfile(text):
    """A Dockerfile that installs ca-certificates must also take the fixed package
    and disable the two roots (Debian has no fix yet); see the CUA-1948 block."""
    # A comment neither installs nor distrusts anything.
    text = re.sub(r"^\s*#.*\n?", "", text, flags=re.M)
    # The package by its name (on any line of a RUN), or any other use in a RUN.
    installs = re.search(r"(?<![\w/-])ca-certificates(?![\w/-])|^\s*(RUN|\s).*ca-certificates", text, re.M | re.I)
    if installs and "emSign_ECC_Root_CA_-_G3" not in text and "distrust-emudhra" not in text:
        return ["installs ca-certificates without the CUA-1948 eMudhra distrust block"]
    return []


CHECKS = [
    (lambda f: re.search(r"(^|/)[^/]*(Dockerfile|\.dockerfile)[^/]*$", f) and not f.endswith("ignore"), check_dockerfile),
    (lambda f: f.endswith("Cargo.lock"), check_cargo_lock),
    (lambda f: f.endswith("uv.lock"), check_uv_lock),
    (lambda f: re.search(r"requirements[^/]*\.txt$", f), check_requirements),
    (lambda f: f.endswith("package.json"), check_package_json),
    (lambda f: f.endswith("package-lock.json"), check_package_lock),
    (lambda f: f.endswith("pnpm-lock.yaml"), check_pnpm_lock),
    (lambda f: f.endswith("go.mod"), check_go_mod),
]


# Test harnesses that never ship and never connect to Cua endpoints. Each needs a reason.
EXEMPT = {
    # Electron 42 fails to install on the Windows E2E runners (npm install leaves no electron.exe,
    # build.ps1 aborts); the fixture is a UI-automation target, not a client. Revisit with the E2E owners.
    "libs/cua-driver/tests/fixtures/apps/cross-platform/electron/": "UI-automation fixture pinned at Electron 39.8.5",
}


def main(root="."):
    # -z: without it git quotes a path with other than ASCII characters.
    listed = subprocess.run(["git", "ls-files", "-z"], cwd=root, capture_output=True, check=True).stdout
    files = [os.fsdecode(f) for f in listed.split(b"\0")]
    failures = []
    checked = 0
    for f in filter(None, files):
        if f.startswith(tuple(EXEMPT)):
            continue
        for match, fn in CHECKS:
            if match(f):
                checked += 1
                try:
                    # Every name and version looked for is ASCII.
                    text = (Path(root) / f).read_text(encoding="utf-8", errors="replace")
                except OSError as e:
                    failures.append(f"{f}: cannot be read ({e.strerror})")
                    continue
                failures += [f"{f}: {m}" for m in fn(text)]
    if failures:
        print("Below the eMudhra-distrust versions (CUA-1948):", *failures, sep="\n  ")
        return 1
    if not checked:
        print("eMudhra distrust: no lockfile or manifest found to check")
        return 1
    print("eMudhra distrust: all lockfiles and manifests are at or above the fixed versions")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "."))

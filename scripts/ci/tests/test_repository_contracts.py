"""Check repository boundaries without resolving dependencies or starting a desktop."""

import json
import os
import runpy
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
CLIENT = ROOT / "libs/cua"
DRIVER = ROOT / "libs/cua-driver/rust"
GUEST = ROOT / "libs/cua-spacesd"
MODELS = ROOT / ".cursor/skills/formally-verify-cua-driver"


# Directories that never hold this repository's own crates: build output, VCS
# metadata, virtualenvs and installed packages (npm ships third-party Rust
# fixtures under node_modules that must not count as repository crates).
IGNORED_DIRECTORIES = {"target", "node_modules", ".git", ".venv"}


def manifests(root):
    for directory, subdirectories, files in os.walk(root):
        subdirectories[:] = sorted(d for d in subdirectories if d not in IGNORED_DIRECTORIES)
        if "Cargo.toml" in files:
            path = Path(directory) / "Cargo.toml"
            yield path, tomllib.loads(path.read_text())


def dependencies(path, manifest):
    sections = [manifest, manifest.get("workspace", {}), *manifest.get("target", {}).values()]
    tables = [
        section.get(kind, {})
        for section in sections
        for kind in (
            "dependencies",
            "build-dependencies",
            "dev-dependencies",
            "build_dependencies",
            "dev_dependencies",
        )
    ]
    tables.extend(manifest.get("patch", {}).values())
    tables.append(manifest.get("replace", {}))
    for table in tables:
        for alias, value in table.items():
            details = value if isinstance(value, dict) else {}
            directory = (path.parent / details["path"]).resolve() if "path" in details else None
            yield alias, details.get("package", alias.split(":")[0]), directory, details.get("features", [])


class RepositoryContracts(unittest.TestCase):
    def test_claude_imports_root_guidance(self):
        self.assertEqual((ROOT / "CLAUDE.md").read_bytes(), b"@AGENTS.md\n")

    def test_manifests_skip_installed_packages_but_keep_real_crates(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            layout = {
                "Cargo.toml": "real-root",
                "crates/real/Cargo.toml": "real-member",
                "pkg/node_modules/dep/fixtures/one/Cargo.toml": "third-party",
                "node_modules/dep/Cargo.toml": "third-party-top",
                "crates/real/target/debug/Cargo.toml": "build-output",
                "crates/rogue/Cargo.toml": "rogue",
            }
            for relative, name in layout.items():
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f'[package]\nname = "{name}"\nversion = "0.0.0"\n')
            found = {m["package"]["name"] for _, m in manifests(root)}
            self.assertEqual(found, {"real-root", "real-member", "rogue"})
            # An unauthorized crate outside node_modules is still seen, so the
            # boundary check still rejects it.
            self.assertIn("rogue", found)
            self.assertNotIn("third-party", found)

    def test_client_dependency_boundary(self):
        servers = (DRIVER.parent, GUEST)
        names = set()
        for root in servers:
            packages = {m["package"]["name"] for _, m in manifests(root) if "package" in m}
            self.assertTrue(packages, root)
            names.update(packages)
        clients = dict(manifests(CLIENT))
        self.assertIn(CLIENT / "Cargo.toml", clients)
        for path, manifest in clients.items():
            for alias, package, directory, _ in dependencies(path, manifest):
                with self.subTest(path=path.relative_to(ROOT), dependency=alias):
                    self.assertNotIn(package, names)
                    if directory:
                        for server in servers:
                            self.assertFalse(directory.is_relative_to(server), directory)
                    if package == "uniffi" and "package" in manifest:
                        self.assertIn(
                            manifest["package"]["name"], {"cua-sdk", "cua-bindgen", "cua-spaces-ffi"}
                        )

    def test_guest_native_input_dependencies(self):
        # Use the native source scanner's policy, including for Cargo aliases and
        # multiline tables outside its immediate production crate inventory.
        desktop = GUEST / "crates/cua-spacesd-desktop"
        policy = (desktop / "tests/no_native_input.rs").read_text()

        def forbidden(name):
            values = policy.split(f"const {name}:", 1)[1].split("= &[", 1)[1].split("];", 1)[0]
            return set(re.findall(r'"([^"]+)"', values))

        banned = forbidden("FORBIDDEN_DEPENDENCIES")
        extensions = forbidden("FORBIDDEN_X11RB_FEATURES")
        self.assertIn("enigo", banned)
        self.assertIn("xtest", extensions)
        guests = dict(manifests(GUEST))
        self.assertIn(GUEST / "Cargo.toml", guests)
        workspace = guests[GUEST / "Cargo.toml"]["workspace"]["dependencies"]
        for path, manifest in guests.items():
            for alias, package, directory, features in dependencies(path, manifest):
                with self.subTest(path=path.relative_to(ROOT), dependency=alias):
                    if directory and (directory / "Cargo.toml").is_file():
                        local = tomllib.loads((directory / "Cargo.toml").read_text())
                        package = local.get("package", {}).get("name", package)
                    if package == "core-graphics" and path.parent == desktop:
                        continue  # display enumeration, also checked by no_native_input.rs
                    self.assertNotIn(package, banned)
                    shared = workspace.get(alias)
                    if package == "x11rb" or isinstance(shared, dict) and shared.get("package") == "x11rb":
                        self.assertFalse(extensions.intersection(features), features)
                        for flags in manifest.get("features", {}).values():
                            for flag in flags:
                                dep, _, feature = flag.partition("/")
                                if dep.rstrip("?") == alias:
                                    self.assertNotIn(feature, extensions)

    def test_bundled_skills_match_upstream(self):
        subprocess.run(["bash", "libs/cua/scripts/sync-skills.sh", "--check"], cwd=ROOT, check=True)

    def test_driver_cli_keeps_every_public_command(self):
        """The compiled check is compatibility_contract_test.rs; this one needs no build."""
        fixture = json.loads((ROOT / "libs/cua-driver/compat-fixtures/cli.json").read_text())
        source = (DRIVER / "crates/cua-driver/src/cli/args.rs").read_text()
        body = re.search(r"^pub enum Cmd \{\n(.*?)^\}", source, re.M | re.S).group(1)
        # One entry per variant: its name, then everything up to the next one.
        parts = re.split(r"^    ([A-Z]\w*)", body, flags=re.M)
        variants = {
            re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower(): fields
            for name, fields in zip(parts[1::2], parts[2::2])
        }
        required = fixture["commands"]
        self.assertGreaterEqual(len(required), 28, "removing a public command is a breaking change")
        self.assertEqual(set(required) - set(variants), set(), "args.rs lost a public command")
        for command, option in (("doctor", "fix"), ("update", "apply")):
            self.assertIn([f"--{option}", "flag"], required[command])
        self.assertRegex(variants["update"], r"(?m)^        apply: bool,$")
        for command in ("doctor", "test", "diagnose"):
            self.assertIn("(DoctorArgs)", variants[command])
        self.assertRegex(source, r"(?s)pub struct DoctorArgs \{.*?\n    pub fix: bool,\n")
        for command, names in fixture["subcommands"].items():
            enum = re.search(rf"^pub enum {command.title()}Command \{{\n(.*?)^\}}", source, re.M | re.S).group(1)
            found = {
                re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower() for name in re.findall(r"^    ([A-Z]\w*)", enum, re.M)
            }
            self.assertEqual(set(names) - found, set(), f"args.rs lost a `{command}` subcommand")

    def test_isolated_desktop_registration(self):
        checker = ROOT / ".cursor/skills/verify-cua-spaces/scripts/check-registration.py"
        row = dict(
            id="direct:127.0.0.1:1234",
            name="verify",
            provider="direct",
            spacesd_version="1.0.0",
            features=["desktop_stream"],
        )
        for spaces, error in (
            ([row], ""),
            ([row, row], "expected one isolated Space"),
            ([dict(row, id="local:other")], "expected id="),
            ([dict(row, name="other")], "expected name="),
            ([dict(row, provider="relay")], "expected provider="),
            ([dict(row, spacesd_version="")], "missing spacesd version"),
            ([dict(row, features=[])], "missing desktop_stream"),
        ):
            with self.subTest(error=error):
                result = subprocess.run(
                    [sys.executable, "-I", checker, row["id"], row["name"]],
                    input=json.dumps({"spaces": spaces}),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, int(bool(error)), result.stderr)
                if error:
                    self.assertTrue(result.stderr.startswith(f"invalid registration: {error}"), result.stderr)

    def test_every_model_and_config_is_run(self):
        runner = runpy.run_path(str(MODELS / "scripts/check_models.py"))
        directories = [MODELS / "models", *(DRIVER / "crates").glob("*/models")]
        specs, configs = set(), set()
        for line in (MODELS / "models.tsv").read_text().splitlines():
            if not line or line.startswith("#"):
                continue
            spec, config, expected = line.split("\t")
            crate, _, name = spec.rpartition("/")
            directory = DRIVER / "crates" / crate / "models" if crate else MODELS / "models"
            path = directory / config
            self.assertNotIn(path, configs)
            specs.add(directory / name)
            configs.add(path)
            if expected != "pass":
                checks = runner["rules"](
                    path.read_text(), {"INVARIANT", "INVARIANTS", "PROPERTY", "PROPERTIES"}
                )
                self.assertIn(expected, list(checks), config)
        self.assertTrue(configs)
        for extension, covered in (("cfg", configs), ("tla", specs)):
            self.assertEqual(covered, {p for d in directories for p in d.glob(f"*.{extension}")})

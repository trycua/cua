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


def capture_source(path):
    return re.sub(r"//[^\n]*|/\*.*?\*/", " ", path.read_text(), flags=re.S)


def capture_modules():
    for platform in ("linux", "macos", "windows"):
        src = DRIVER / f"crates/platform-{platform}/src"
        yield src / "capture.rs"
        yield from (src / "capture").rglob("*.rs")


def production_source(path):
    # Exclude only rustfmt-delimited test modules, keeping any following production code.
    return re.sub(r"^#\[cfg\(test\)\]\s*mod \w+\s*\{.*?^\}", "", capture_source(path), flags=re.M | re.S)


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

    def test_driver_capture_returns_raw_frames(self):
        crates = DRIVER / "crates"
        for crate in ("cua-driver-core", "platform-linux", "platform-macos", "platform-windows"):
            for path in (crates / crate / "src").rglob("*.rs"):
                self.assertIsNone(re.search(r"\bCapturedImage\b", path.read_text()), path)
        core = crates / "cua-driver-core/src"
        self.assertRegex(
            (core / "os/native.rs").read_text(), r"struct RawCapture\s*\{\s*pub image:\s*RgbaFrame\b"
        )
        self.assertRegex(
            (core / "recording/mod.rs").read_text(),
            r"fn screenshot\s*\([^)]*\)\s*->\s*Result<RgbaFrame,",
        )

    def test_capture_keeps_encoding_and_transforms_out_of_platforms(self):
        encoding = (
            r"\b(?:PngEncoder|JpegEncoder|ImageEncoder|encode_(?:bgra|rgba)_to_png|"
            r"into_png|encode_png|png_bytes_to_jpeg|resize_png_if_needed|base64|BASE64|"
            r"ScreenshotEncoding|write_to)\b|\.\s*encode\s*\("
        )
        for path in capture_modules():
            if path.name == "tests.rs":
                continue
            with self.subTest(path=path):
                code = production_source(path)
                self.assertNotRegex(code, encoding)
                self.assertNotRegex(code, r"\b(?:resize|resize_exact|downscaled_to|fit)\s*\(")
        core = DRIVER / "crates/cua-driver-core/src"
        for path in (core / "image_utils.rs", core / "region.rs"):
            with self.subTest(path=path):
                code = production_source(path)
                self.assertNotRegex(code, encoding)
                self.assertNotRegex(code, r"\b(?:serde_json|Content|ToolResult)\b")

    def test_live_camera_keeps_native_pixels_until_the_wire(self):
        live = DRIVER / "crates/cua-driver-live/src"
        core = DRIVER / "crates/cua-driver-core/src"
        camera = production_source(live / "camera.rs")
        self.assertRegex(camera, r"Arc\s*<\s*RgbaFrame\s*>")
        self.assertNotRegex(camera, r"Arc\s*<\s*Value\s*>")
        # Encoded input belongs to the SDK/remote adapter. Only the wire
        # layer should create an encoded output from an observation.
        codecs = (
            r"\b(?:png_bytes_to_jpeg|from_png|into_png|encode_png|encode_pixels|"
            r"encode_rgba_to_png|base64|BASE64|STANDARD|data_base64|ImageReader|"
            r"load_from_memory(?:_with_format)?|PngDecoder|PngEncoder|JpegEncoder)\b"
            r"|\.\s*decode(?:_slice|_vec)?\s*\("
        )
        for path in (live / "camera.rs", core / "engine/observe.rs", core / "engine/observe/window.rs"):
            with self.subTest(path=path):
                self.assertNotRegex(production_source(path), codecs)
        # Only a forwarded, already-encoded MCP response needs header parsing.
        self.assertNotRegex(
            production_source(live / "transport/media.rs"),
            r"\b(?:png_dimensions|JpegDecoder|png_bytes_to_jpeg)\b|\.\s*decode(?:_slice|_vec)?\s*\(",
        )

    def test_driver_one_shot_capture_state(self):
        # Pin names AND types per file, including function-local statics.
        # Only live capture, screencast and duplication modules own streams.
        allowed = {
            "platform-linux/src/capture.rs": [
                "XSHM: Mutex<XShmState>",
                "SESSION: Mutex<Option<XGetImageSession>>",
            ],
            "platform-windows/src/capture.rs": ["BLACK_PRINT_WINDOWS: Mutex<BlackPrintWindows>"],
            "platform-macos/src/capture.rs": [
                "SCREENCAPTUREKIT: Gate",
                "SKYLIGHT: Gate",
                "WINDOW_DESCRIBE: Gate",
                "WARMUP: CaptureWarmup",
            ],
            "platform-macos/src/capture/coalesce.rs": [
                "WINDOW_NATIVE_SIZES: LazyLock<Mutex<NativeSizeCache>>",
                "COORDINATOR: LazyLock<WindowCaptureCoordinator<CapturedWindow>>",
            ],
            "platform-macos/src/capture/displays.rs": [
                "CACHE: Mutex<ActiveDisplayCache>",
                "FLIGHTS: OnceLock<ActiveDisplayFlights>",
            ],
            # Framework constant declared in extern "C", not an SCStream.
            "platform-macos/src/capture/frame_status.rs": ["SCStreamFrameInfoStatus: CFStringRef"],
            "platform-macos/src/capture/parent.rs": [
                "CACHE: OnceLock<Mutex<WindowParentCache>>",
                "FLIGHTS: OnceLock<WindowParentFlights>",
                "INSTALLED: AtomicBool",
            ],
            "platform-macos/src/capture/sck.rs": ["LISTED: Mutex<Option<Arc<Listed>>>"],
            "platform-macos/src/capture/shared_display.rs": [
                "GATE: LazyLock<Arc<SingleFlight>>",
                "CACHE: Mutex<VisibleFrameCache>",
                "FLIGHTS: OnceLock<VisibleFrameFlights>",
                "REGISTER: Once",
                "INSTALLED: AtomicBool",
            ],
        }
        crates = DRIVER / "crates"
        for path in capture_modules():
            if path.name == "live.rs":
                continue
            name = path.relative_to(crates).as_posix()
            with self.subTest(path=name):
                code = capture_source(path)
                self.assertIsNone(re.search(r"\bthread_local\s*!", code))
                stream = re.search(
                    r"\b(?:SCStream|IDXGIOutputDuplication|pw_stream\w*|PipeWireStream\w*|PwStream\w*)\b"
                    r"|\b(?:pipewire|pw)\s*::\s*(?:stream|Stream\w*)\b",
                    code,
                )
                self.assertIsNone(stream)
                # Exclude Rust's 'static lifetime. Count duplicates so a second
                # function cannot quietly introduce another CACHE of the same type.
                items = re.findall(r"(?<!')\bstatic\s+([^=;]+)", code)
                self.assertCountEqual([" ".join(item.split()) for item in items], allowed.pop(name, []))
        self.assertFalse(allowed, "remove stale capture exemptions")

    def test_driver_display_capture_prefers_native_backends(self):
        def body(platform, function):
            path = DRIVER / f"crates/platform-{platform}/src/capture.rs"
            # A rustfmt-formatted top-level function ends at a column-zero brace.
            code = capture_source(path)
            match = re.search(rf"\bfn {function}\s*\([^{{]*\{{(.*?)^\}}", code, re.M | re.S)
            self.assertIsNotNone(match, function)
            return " ".join(match[1].split())

        display = body("linux", "screenshot_display_x11")
        root = body("linux", "screenshot_root")
        cascade = body("linux", "capture_with_backends")
        self.assertNotRegex(display + root + cascade, r"Command\s*::\s*new\s*\(")
        self.assertRegex(display, r"^require_x11_capture_unlocked\(\)\?.*screenshot_root\(")
        self.assertIn(
            "capture_via_xshm, capture_via_persistent_xgetimage, capture_via_import, Some(compose_root)",
            root,
        )
        self.assertRegex(cascade, r"xshm\(xid\).*xgetimage\(xid\).*is_root_unreadable\(.*imagemagick\(xid\)")
        mac = body("macos", "screenshot_display_image")
        self.assertNotRegex(mac, r"tool\s*::\s*capture\s*\(")
        self.assertRegex(mac, r"let id = displays::main_id\(\); match display_native\(id, Vec::new\(\), 0, None\) \{ Err\(.*display_tool\(id\)")
        selected = body("macos", "display_without_overlay")
        self.assertRegex(selected, r"wake_for_capture\(id\).*display_native\(id,.*cap, policy\).*display_tool\(id\)")
        self.assertIn("if let Some(policy) = policy { visibility::masked(id, policy, || display_tool(id))?", selected)
        self.assertNotIn("main_id(", selected)
        self.assertLess(mac.index("display_native("), mac.index("display_tool("))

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

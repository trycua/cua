"""Keep real clipboard access out of ordinary Cua Driver Rust tests."""

import re
import unittest
from pathlib import Path

DRIVER = Path(__file__).resolve().parents[3] / "libs/cua-driver/rust"
TEST = re.compile(
    r"(?P<attrs>(?:#\s*\[[^\]]*\]\s*)+)"
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(?P<name>\$?\w+)[^{]*\{"
)
# Ignore comments and keep braces inside strings out of the function depth.
TOKEN = re.compile(r'//[^\n]*|/\*.*?\*/|r(#+)".*?"\1|"(?:\\.|[^"\\])*"|\'[{}]\'', re.S)
GATE = re.compile(
    r'if(?:std::)?env::var_os\("CUA_TEST_ALLOW_CLIPBOARD"\)\.as_deref\(\)'
    r'!=Some\((?:std::ffi::)?OsStr::new\("1"\)\)\{return;\}'
)
NATIVE = re.compile(
    r"\b(?:ClipboardContext|Clipboard|ClipboardProvider|WindowsClipboard)::(?:new|default)\("
    r"|\b(?:NSPasteboard|OpenClipboard|GetClipboardData|SetClipboardData|generalPasteboard|"
    r"get_clipboard_contents|set_clipboard_contents|clipboard_get|clipboard_set|"
    r"get_clipboard|set_clipboard|read_clipboard|write_clipboard)\b"
    r'|"(?:pbcopy|pbpaste|xclip|xsel|wl-copy|wl-paste)"'
)
ROUND_TRIP = re.compile(r"clipboard.*round_?trip|round_?trip.*clipboard", re.I)
BACKEND = re.compile(r"\b(?:Linux|Macos)Clipboard::(?:new|default)\(")
ACCESS = re.compile(r"\.(?:read_text|write_text|available_formats|context|get_text|set_text)\(")


def clipboard_violations(source):
    def mask(match):
        token = match[0]
        if token.startswith("/"):
            return " "
        return token.replace("{", " ").replace("}", " ")

    code = TOKEN.sub(mask, source)
    for match in TEST.finditer(code):
        attrs = re.sub(r"\s+", "", match["attrs"])
        if not re.search(r"#\[(?:\w+::)*test(?:\(|\])", attrs) or re.search(r"#\[ignore[=\]]", attrs):
            continue
        depth = 1
        for end in range(match.end(), len(code)):
            depth += (code[end] == "{") - (code[end] == "}")
            if not depth:
                break
        raw = code[match.end() : end]
        body = re.sub(r"\s+", "", raw)
        if GATE.match(body):
            continue
        # Linux and macOS initialize lazily. A literal relative filename is
        # rejected by both before they open the native context.
        file_access = re.search(r'\.write_(?:image|file_url)\((?!"[\w.-]+"\))', body)
        if (
            ROUND_TRIP.search(match["name"])
            or NATIVE.search(raw)
            or NATIVE.search(body)
            or (BACKEND.search(body) and (ACCESS.search(body) or file_access))
        ):
            yield match["name"]


class ClipboardContracts(unittest.TestCase):
    def test_host_clipboard_requires_opt_in(self):
        violations = []
        for path in DRIVER.rglob("*.rs"):
            relative = path.relative_to(DRIVER)
            if "target" in relative.parts or relative.parts[:2] == ("crates", "cua-driver-e2e"):
                continue
            source = path.read_text()
            if NATIVE.search(source) or "clipboard" in source.lower():
                violations.extend(f"{relative}::{name}" for name in clipboard_violations(source))
        self.assertEqual(violations, [], "Use CUA_TEST_ALLOW_CLIPBOARD=1, #[ignore] or cua-driver-e2e")

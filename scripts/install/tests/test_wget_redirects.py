"""Downloads with wget, for computers without curl (python3 -m unittest discover scripts/install/tests).

The download functions of install.sh and uninstall.sh run against a fake wget
that treats redirects as GNU wget does: it follows them, from HTTPS to plain
HTTP too, unless --max-redirect=0. Like GNU wget's, its --https-only changes
nothing, because that option covers recursive downloads only.
"""

import json
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent

FAKE_WGET = """#!{python}
import json, sys
from pathlib import Path
from urllib.parse import urljoin
root = Path({root!r})
pages = json.loads((root / "pages.json").read_text())
args, limit, dest, headers = sys.argv[1:], 20, None, False
while args and args[0].startswith("-"):
    arg = args.pop(0)
    if arg == "-O": dest = args.pop(0)
    elif arg == "-S": headers = True
    elif arg.startswith("--max-redirect="): limit = int(arg.split("=")[1])
url, = args
for hop in range(limit + 1):
    with open(root / "requests", "a") as log: log.write(url + "\\n")
    code, value = pages.get(url, [404, ""])
    if headers: print(f"  HTTP/1.1 {{code}} Status\\r", file=sys.stderr)
    if code == 200:
        Path(dest).write_text(value)
        sys.exit(0)
    if code == 404: sys.exit(8)
    if headers: print(f"  Location: {{value}}\\r", file=sys.stderr)
    print(f"Location: {{value}} [following]", file=sys.stderr)
    url = urljoin(url, value)
print(f"{{limit}} redirections exceeded.", file=sys.stderr)
sys.exit(8)
"""


def function(script, name):
    found = re.search(rf"^{name}\(\) \{{.*?^\}}\n", script, re.M | re.S)
    return found.group(0) if found else ""


class WgetCases:
    script = ""

    def fetch(self, pages, url):
        """Returns the exit status, what was downloaded, the URLs asked for and stderr."""
        text = (HERE / self.script).read_text()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            for tool in ("awk", "tr", "cat"):
                (root / "bin" / tool).symlink_to(shutil.which(tool))
            wget = root / "bin" / "wget"
            wget.write_text(FAKE_WGET.format(python=sys.executable, root=str(root)))
            wget.chmod(0o755)
            (root / "pages.json").write_text(json.dumps(pages))
            program = "\n".join([
                "set -eu",
                'has() { command -v "$1" >/dev/null 2>&1; }',
                'warn() { printf "%s\\n" "$*" >&2; }',
                'die() { warn "$@"; exit 1; }',
                *(function(text, name) for name in ("check_url", "wget_https", "fetch")),
                f"fetch {shlex.quote(url)} {shlex.quote(str(root / 'out'))} || exit 1",
            ])
            result = subprocess.run(
                ["/bin/sh", "-c", program], env={"PATH": str(root / "bin")}, capture_output=True, text=True, timeout=30)
            out = root / "out"
            asked = (root / "requests").read_text().split() if (root / "requests").exists() else []
            return result.returncode, out.read_text() if out.exists() else "", asked, result.stderr

    def test_a_redirect_from_https_to_http_is_not_followed(self):
        for start in ({"https://cua.example/a": [302, "http://plain.example/a"]},
                      {"https://cua.example/a": [301, "/b"], "https://cua.example/b": [307, "http://plain.example/a"]},
                      {"https://cua.example/a": [302, "http://127.0.0.1/a"]}):
            pages = {**start, "http://plain.example/a": [200, "evil"], "http://127.0.0.1/a": [200, "evil"]}
            code, got, asked, err = self.fetch(pages, "https://cua.example/a")
            self.assertNotEqual(code, 0, asked)
            self.assertNotIn("evil", got)
            self.assertEqual([u for u in asked if not u.startswith("https://")], [])
            self.assertIn("refusing a redirect to a non-HTTPS URL", err)

    def test_redirects_that_stay_on_https_are_followed(self):
        pages = {
            "https://cua.example/a": [302, "https://cdn.example/x/b?u=http://c"],
            "https://cdn.example/x/b?u=http://c": [301, "/c"],
            "https://cdn.example/c": [308, "//files.example/d"],
            "https://files.example/d": [200, "good"],
        }
        code, got, asked, err = self.fetch(pages, "https://cua.example/a")
        self.assertEqual((code, got), (0, "good"), err)
        self.assertEqual(asked, list(pages))

    def test_a_local_test_server_may_redirect_to_itself(self):
        pages = {"http://127.0.0.1:8/a": [302, "/b"], "http://127.0.0.1:8/b": [200, "good"]}
        self.assertEqual(self.fetch(pages, "http://127.0.0.1:8/a")[:2], (0, "good"))

    def test_a_loop_a_missing_file_and_another_scheme_fail(self):
        for page in ([302, "https://cua.example/a"], [302, "ftp://cua.example/a"], [404, ""]):
            code, got, asked, _ = self.fetch({"https://cua.example/a": page}, "https://cua.example/a")
            self.assertNotEqual(code, 0, page)
            self.assertEqual(got, "")
            self.assertLess(len(asked), 25)


class InstallTest(WgetCases, unittest.TestCase):
    script = "install.sh"


class UninstallTest(WgetCases, unittest.TestCase):
    script = "uninstall.sh"


if __name__ == "__main__":
    unittest.main()

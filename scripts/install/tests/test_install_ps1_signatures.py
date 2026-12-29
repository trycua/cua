"""install.ps1: signatures, Authenticode, artifact names, versions and URLs.

Runs with `python3 -m unittest discover -s scripts/install/tests`. The behavior
tests load install.ps1 in PowerShell 7 on any OS, with fake signature tools and
Authenticode results, and are skipped without `pwsh`. The source checks at the
end always run.
"""

import hashlib
import http.server
import json
import os
import re
import shutil
import subprocess
import tempfile
import threading
import unittest
import zipfile
from pathlib import Path

INSTALLER = Path(__file__).resolve().parents[1] / "install.ps1"
PWSH = shutil.which("pwsh")
ZIP = "cua-cli-1.2.3-windows-x64.zip"

# Reads cases ({name, code}) and prints {name: {out, error}}; each case runs
# with install.ps1's functions loaded and its own copy of the variables.
HARNESS = r"""
param([string]$Script, [string]$Cases)
$env:CUA_INSTALL_NO_RUN = '1'
. $Script
Set-StrictMode -Version 3
$ErrorActionPreference = 'Stop'
$results = @{}
foreach ($case in (Get-Content -Raw -LiteralPath $Cases | ConvertFrom-Json)) {
    $result = @{ out = ''; error = '' }
    try { $result.out = (& ([scriptblock]::Create($case.code)) 6>&1 | Out-String).Trim() }
    catch { $result.error = $_.Exception.Message }
    $results[$case.name] = $result
}
'RESULTS ' + ($results | ConvertTo-Json -Depth 4 -Compress)
"""


def quote(value) -> str:
    return "'" + str(value).replace("'", "''") + "'"


@unittest.skipUnless(PWSH, "needs PowerShell 7")
class Pwsh(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.harness = self.root / "harness.ps1"
        self.harness.write_text(HARNESS)

    def run_cases(self, cases: dict) -> dict:
        path = self.root / "cases.json"
        path.write_text(json.dumps([{"name": n, "code": c} for n, c in cases.items()]))
        proc = subprocess.run(
            [PWSH, "-NoProfile", "-File", str(self.harness), "-Script", str(INSTALLER), "-Cases", str(path)],
            capture_output=True, text=True, timeout=180,
        )
        line = next((x for x in proc.stdout.splitlines() if x.startswith("RESULTS ")), None)
        self.assertIsNotNone(line, proc.stdout + proc.stderr)
        return json.loads(line[len("RESULTS "):])

    def check(self, cases: dict):
        """cases: name -> (code, expected text in the error, or None and the output)."""
        results = self.run_cases({name: code for name, (code, _, _) in cases.items()})
        for name, (_, error, out) in cases.items():
            with self.subTest(case=name):
                got = results[name]
                if error is None:
                    self.assertEqual(got["error"], "")
                    self.assertEqual(got["out"], out)
                else:
                    self.assertIn(error, got["error"])


class SignatureTests(Pwsh):
    def test_a_computer_that_can_check_signatures_must_see_one_verify(self):
        artifact = self.root / ZIP
        artifact.write_text("zip")
        for name in ("a.sigstore.json", "a.minisig"):
            (self.root / name).write_text("{}")

        def case(entry="", tools="", key="", require=False):
            """entry: signature fields listed; tools: 'name=exit code' of each installed tool."""
            fields = {"cosign_bundle": "a.sigstore.json", "minisig": "a.minisig"}
            listed = "".join(f"; {f} = '{fields[f]}'" for f in entry.split())
            codes = "; ".join(f"{t.split('=')[0]} = {t.split('=')[1]}" for t in tools.split())
            # A new directory per case: downloads never overwrite a file.
            return f"""
                $codes = @{{ {codes} }}
                function Find-Verifier([string]$Name) {{ if ($codes.ContainsKey($Name)) {{ return $Name }}; return '' }}
                function Test-VerifierExit([string]$Tool, [string[]]$ToolArgs) {{ return ($codes[$Tool] -eq 0) }}
                $MinisignPubkey = {quote(key)}; $RequireSignature = ${str(require).lower()}
                $dir = New-StagingDir
                try {{
                    $file = Join-Path $dir {quote(ZIP)}
                    [IO.File]::Copy({quote(artifact)}, $file)
                    $entry = [pscustomobject]@{{ component = 'cli'; version = '1.2.3'{listed} }}
                    Test-Signature $file $entry {quote((self.root / 'release-artifacts.json').as_uri())}
                }} finally {{ [IO.Directory]::Delete($dir, $true) }}
            """

        both = "cosign_bundle minisig"
        self.check({
            "cosign verifies": (case("cosign_bundle", "cosign=0"), None, "True"),
            "cosign rejects": (case("cosign_bundle", "cosign=1"), "cosign signature check failed", None),
            "cosign, stripped manifest": (case("", "cosign=0"), "lists no cosign signature", None),
            "cosign, only minisig listed": (case("minisig", "cosign=0"), "lists no cosign signature", None),
            "minisign verifies": (case("minisig", "minisign=0", "K"), None, "True"),
            "minisign rejects, cosign would pass": (case(both, "minisign=1 cosign=0", "K"), "minisign signature check failed", None),
            "key, stripped manifest": (case("", "minisign=0", "K"), "lists no minisign signature", None),
            "key, stripped manifest, no tool": (case("", "", "K"), "lists no minisign signature", None),
            "key, no tool": (case("minisig", "", "K"), "minisign is not installed", None),
            "key, no minisig, cosign verifies": (case("cosign_bundle", "cosign=0", "K"), None, "True"),
            "minisign without a key": (case("minisig", "minisign=0"), "no minisign key", None),
            "nothing to check with": (case(both), None, "False"),
            "nothing to check with, stripped": (case(""), None, "False"),
            "required, nothing to check with": (case(both, require=True), "no verifiable signature", None),
            "required, stripped": (case("", require=True), "no verifiable signature", None),
            "required, cosign verifies": (case("cosign_bundle", "cosign=0", require=True), None, "True"),
        })

    def test_the_summary_claims_only_what_was_checked(self):
        def case(cli, app):
            state = {None: ("$null", "$false"), False: ("'x'", "$false"), True: ("'x'", "$true")}
            return (f"$script:DidCli = {state[cli][0]}; $script:CliSigned = {state[cli][1]}; "
                    f"$script:DidApp = ${str(app is not None).lower()}; $script:AppSigned = {state[app][1]}; Get-CheckedNote")

        self.check({
            "neither installed": (case(None, None), None, ""),
            "cli unsigned": (case(False, None), None, "(checksums verified, signatures not checked)"),
            "cli signed": (case(True, None), None, "(signatures verified)"),
            "both signed": (case(True, True), None, "(signatures verified)"),
            "app only signed": (case(False, True), None, "(checksums verified, signature verified only for the app)"),
        })

    @unittest.skipIf(os.name == "nt", "uses shell scripts as signature tools")
    def test_a_tool_that_fails_or_cannot_start_never_verifies(self):
        for name, body in (("good", "#!/bin/sh\necho 'Verified OK' >&2\n"), ("bad", "#!/bin/sh\nexit 1\n"), ("broken", "#!/no/such/interpreter\n")):
            (self.root / name).write_text(body)
            (self.root / name).chmod(0o755)
        self.check({
            "good": (f"Test-VerifierExit {quote(self.root / 'good')} @('x')", None, "True"),
            "bad": (f"Test-VerifierExit {quote(self.root / 'bad')} @('x')", None, "False"),
            # A 0 left by an earlier program is not a pass.
            "broken": (f"$null = Test-VerifierExit {quote(self.root / 'good')} @('x'); Test-VerifierExit {quote(self.root / 'broken')} @('x')", None, "False"),
        })


class ManifestTests(Pwsh):
    def entry(self, name=ZIP, version="1.2.3", sha="a" * 64, url="a.zip", kind="zip", component="cli", pinned=""):
        return (f"$Version = {quote(pinned)}; Assert-ManifestEntry ([pscustomobject]@{{ name = {quote(name)}; version = {quote(version)}; "
                f"sha256 = {quote(sha)}; url = {quote(url)} }}) {quote(component)} {quote(kind)}")

    def test_artifact_names_are_plain_file_names_of_the_right_type(self):
        good = {"zip": ZIP, "msi": "cua-spaces-1.2.3-windows-x64.msi", "nsis": "cua-spaces-1.2.3-rc.1+b2-windows-arm64-setup.exe"}
        cases = {f"good {kind}": (self.entry(name, kind=kind), None, "") for kind, name in good.items()}
        for name in ("", "../a.zip", "..\\a.zip", "a/b.zip", "a\\b.zip", "C:a.zip", "C:\\a.zip", "a.txt:b.zip", "-a.zip", ".a.zip",
                     "a..zip", "a.zip.", "a.zip ", "a b.zip", "a.zip\n", "a.exe", "NUL.zip", "com1.zip", 'a".zip', "a;b.zip", "a$b.zip"):
            cases[f"bad {name!r}"] = (self.entry(name), "bad artifact name", None)
        cases["wrong type for the app"] = (self.entry("setup.bat", kind="nsis", component="app"), "bad artifact name", None)
        cases["no url"] = (self.entry(url=""), "no download URL", None)
        cases["no sha256"] = (self.entry(sha=""), "no valid sha256", None)
        cases["short sha256"] = (self.entry(sha="abc"), "no valid sha256", None)
        self.check(cases)

    def test_a_pinned_version_must_be_the_manifests(self):
        self.check({
            "same": (self.entry(pinned="1.2.3"), None, ""),
            "same with v": (self.entry(pinned="v1.2.3"), None, ""),
            "older": (self.entry(version="1.0.0", pinned="1.2.3"), "not the requested -Version 1.2.3", None),
            "newer": (self.entry(version="1.2.4", pinned="1.2.3"), "not the requested -Version 1.2.3", None),
            "missing": (self.entry(version="", pinned="1.2.3"), "not the requested -Version 1.2.3", None),
            # -Version names a CLI release; the app has its own versions.
            "app": (self.entry("cua-spaces-9.0.0-windows-x64.msi", version="9.0.0", kind="msi", component="app", pinned="1.2.3"), None, ""),
        })


class AuthenticodeTests(Pwsh):
    def test_only_a_valid_signature_by_cua_passes(self):
        def case(subject="CN=\"Cua AI, Inc.\", O=\"Cua AI, Inc.\", L=San Francisco, S=California, C=US", status="Valid"):
            return f"""
                function Get-AuthenticodeSignature {{
                    [CmdletBinding()] param([string]$LiteralPath)
                    $name = [Security.Cryptography.X509Certificates.X500DistinguishedName]::new({quote(subject)})
                    [pscustomobject]@{{ Status = {quote(status)}; StatusMessage = 'test'; SignerCertificate = [pscustomobject]@{{ SubjectName = $name }} }}
                }}
                Assert-Authenticode 'x.msi' 'test'
            """

        signer = "signer is not Cua AI, Inc."
        self.check({
            "cua": (case(), None, ""),
            **{status: (case(status=status), "signature is not valid", None)
               for status in ("NotSigned", "HashMismatch", "NotTrusted", "UnknownError", "Incompatible", "NotSupportedFileFormat")},
            "other name": (case('CN=Other, O="Cua AI, Inc."'), signer, None),
            "other organization": (case('CN="Cua AI, Inc.", O=Other'), signer, None),
            "no organization": (case('CN="Cua AI, Inc."'), signer, None),
            "longer name": (case('CN="Cua AI, Inc. Ltd", O="Cua AI, Inc."'), signer, None),
            "other case": (case('CN="CUA AI, Inc.", O="Cua AI, Inc."'), signer, None),
            "name inside another attribute": (case('CN="x CN=Cua AI, Inc.", OU="CN=Cua AI, Inc.", O="Cua AI, Inc."'), signer, None),
            "two names": (case('CN="Cua AI, Inc.", CN=Other, O="Cua AI, Inc."'), signer, None),
        })

    def test_cli_programs_are_checked_before_they_are_installed(self):
        """A remote trycua/cua release must be signed; a local manifest is the user's own build."""
        for name, body in (("cua.exe", "new"), ("cua-netgw.exe", "gw")):
            (self.root / name).write_text(body)
        archive = self.root / ZIP
        with zipfile.ZipFile(archive, "w") as z:
            for name in ("cua.exe", "cua-netgw.exe"):
                z.write(self.root / name, name)

        def case(url, repo="trycua/cua", unsigned=""):
            return f"""
                $Repo = {quote(repo)}; $Yes = $true; $CliOnly = $true; $NoModifyPath = $true
                $script:CliSigned = $false
                $dir = New-StagingDir; $Prefix = Join-Path $dir 'prefix'
                $script:seen = @()
                function Get-Artifact {{ return @{{ Path = {quote(archive)}; Signed = $false }} }}
                # The cmdlet's module takes seconds to load; what is tested is what follows it.
                function Expand-Archive([string]$LiteralPath, [string]$DestinationPath, [switch]$Force) {{ [IO.Compression.ZipFile]::ExtractToDirectory($LiteralPath, $DestinationPath) }}
                function Assert-Authenticode([string]$File, [string]$What) {{
                    $leaf = Split-Path -Leaf $File
                    $script:seen += $leaf
                    if ($leaf -eq {quote(unsigned)}) {{ throw "refused $leaf; installed: $(Test-Path $Prefix)" }}
                }}
                try {{
                    $null = Install-Cli ([pscustomobject]@{{ artifacts = @() }}) {quote(url)} 'windows-x64' $dir 6>$null
                    "$(($script:seen | Sort-Object) -join ',') signed=$script:CliSigned installed=$(Test-Path (Join-Path $Prefix 'bin/cua.exe'))"
                }} finally {{ [IO.Directory]::Delete($dir, $true) }}
            """

        remote = "https://github.com/trycua/cua/releases/download/cua-install-latest/release-artifacts.json"
        self.check({
            "release": (case(remote), None, "cua-netgw.exe,cua.exe signed=True installed=True"),
            "unsigned cua": (case(remote, unsigned="cua.exe"), "refused cua.exe; installed: False", None),
            "unsigned gateway": (case(remote, unsigned="cua-netgw.exe"), "refused cua-netgw.exe; installed: False", None),
            "local manifest": (case("file:///tmp/release-artifacts.json"), None, "signed=False installed=True"),
            "staging": (case(remote, repo="trycua/cua-staging"), None, "signed=False installed=True"),
        })


class Handler(http.server.BaseHTTPRequestHandler):
    hits: list = []

    def do_GET(self):
        self.hits.append(self.path)
        targets = {
            "/ok": "/file", "/to-http": "http://example.invalid/file", "/to-file": "file:///etc/hosts",
            "/to-ftp": "ftp://example.invalid/file", "/loop": "/loop",
        }
        if self.path in targets:
            self.send_response(302)
            self.send_header("Location", targets[self.path])
            self.send_header("Content-Length", "0")
            self.end_headers()
        elif self.path == "/file":
            self.send_response(200)
            self.send_header("Content-Length", "4")
            self.end_headers()
            self.wfile.write(b"data")
        elif self.path == "/short":
            self.send_response(200)
            self.send_header("Content-Length", "100")
            self.end_headers()
            self.wfile.write(b"data")
        else:
            self.send_error(404)

    def log_message(self, *args):
        pass


class DownloadTests(Pwsh):
    def setUp(self):
        super().setUp()
        Handler.hits.clear()
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.base = f"http://127.0.0.1:{server.server_address[1]}"

    def test_every_redirect_is_checked_before_it_is_followed(self):
        def case(path):
            dest = self.root / f"dl-{path.strip('/')}"
            return f"Get-Remote {quote(self.base + path)} {quote(dest)}; Get-Content -Raw -LiteralPath {quote(dest)}"

        self.check({
            "file": (case("/file"), None, "data"),
            "redirect on this computer": (case("/ok"), None, "data"),
            "to plain http": (case("/to-http"), "refusing a redirect to a non-HTTPS URL: http://example.invalid", None),
            "to a file": (case("/to-file"), "refusing a redirect to a non-HTTPS URL: file:", None),
            "to ftp": (case("/to-ftp"), "refusing a redirect to a non-HTTPS URL: ftp:", None),
            "loop": (case("/loop"), "too many redirects", None),
            "missing": (case("/missing"), "404", None),
            "cut short": (case("/short"), "download failed", None),
        })

    def test_a_remote_url_never_leads_back_to_http_or_this_computer(self):
        # Each redirect hop is checked with the URL it came from as the origin.
        remote = "https://github.com/r.json"
        self.check({
            "https": (f"Assert-DownloadUrl 'https://x.example/a' '{remote}'", None, ""),
            "http": (f"Assert-DownloadUrl 'http://x.example/a' '{remote}'", "non-HTTPS", None),
            "loopback": (f"Assert-DownloadUrl '{self.base}/a' '{remote}'", "loopback http:// URL from a remote manifest", None),
            "localhost": (f"Assert-DownloadUrl 'http://localhost/a' '{remote}'", "loopback http:// URL from a remote manifest", None),
            "file": (f"Assert-DownloadUrl 'file:///a' '{remote}'", "file:// URL from a remote manifest", None),
            "loopback from loopback": (f"Assert-DownloadUrl '{self.base}/a' '{self.base}/r.json'", None, ""),
            "file from loopback": (f"Assert-DownloadUrl 'file:///a' '{self.base}/r.json'", "file:// URL from a remote manifest", None),
        })

    def test_a_download_never_writes_through_an_existing_file_or_link(self):
        victim = self.root / "victim"
        victim.write_text("keep")
        source = self.root / "source"
        source.write_text("new")
        cases = {
            "http to a file": (f"Get-Remote '{self.base}/file' {quote(victim)}", "exists", None),
            "copy to a file": (f"Get-Remote {quote(source.as_uri())} {quote(victim)}", "exists", None),
        }
        if os.name != "nt":
            link = self.root / "link"
            link.symlink_to(self.root / "planted")
            cases["http to a dangling link"] = (f"Get-Remote '{self.base}/file' {quote(link)}", "download failed", None)
        self.check(cases)
        self.assertEqual(victim.read_text(), "keep")
        self.assertFalse((self.root / "planted").exists())

    def test_tls_and_staging_directories(self):
        self.check({
            "tls": ("$t = [int](Get-DownloadTlsProtocol); \"$(($t -band 3072) -ne 0) $($t -band 1008)\"", None, "True 0"),
            "staging": ("$a = New-StagingDir; $b = New-StagingDir; \"$($a -ne $b) $(@(Get-ChildItem $a).Count)\"; Remove-Item $a; Remove-Item $b", None, "True 0"),
        })


class EndToEndTests(Pwsh):
    """The whole script against a local release, as a user would run it."""

    @unittest.skipIf(os.name == "nt", "uses a shell script as cosign")
    def test_a_stripped_manifest_is_refused_only_where_it_can_be_checked(self):
        release = self.root / "release"
        release.mkdir()
        with zipfile.ZipFile(release / ZIP, "w") as z:
            z.writestr("cua.exe", "fake cua")
        digest = hashlib.sha256((release / ZIP).read_bytes()).hexdigest()
        manifest = release / "release-artifacts.json"
        manifest.write_text(json.dumps({"schema": 1, "artifacts": [
            {"component": "cli", "platform": "windows-x64", "kind": "zip", "version": "1.2.3", "name": ZIP, "url": ZIP, "sha256": digest}]}))
        tools = self.root / "tools"
        tools.mkdir()
        (tools / "cosign").write_text("#!/bin/sh\nexit 0\n")
        (tools / "cosign").chmod(0o755)

        def run(name, path, *args):
            prefix = self.root / name
            env = {"HOME": str(self.root), "PATH": path, "DO_NOT_TRACK": "1", "CUA_INSTALL_ARCH": "AMD64",
                   "CUA_INSTALL_MANIFEST_URL": manifest.as_uri(), "TMPDIR": str(self.root)}
            proc = subprocess.run([PWSH, "-NoProfile", "-File", str(INSTALLER), "-CliOnly", "-Yes", "-NoModifyPath", "-Prefix", str(prefix), *args],
                                  capture_output=True, text=True, timeout=180, env=env)
            return proc, (prefix / "bin/cua.exe").exists()

        with tempfile.TemporaryDirectory() as empty:
            proc, installed = run("plain", empty)
            self.assertTrue(installed, proc.stdout + proc.stderr)
            self.assertIn("(checksums verified, signatures not checked).", proc.stdout)
            self.assertNotIn("downloads checked", proc.stdout)
            for name, path, args, message in (
                ("cosign", str(tools), (), "lists no cosign signature"),
                ("required", empty, ("-RequireSignature",), "no verifiable signature"),
                ("pinned", empty, ("-Version", "1.2.2"), "not the requested -Version 1.2.2"),
                ("path", empty, ("-Version", "1.2.3/../../x"), "must look like 1.2.3"),
            ):
                with self.subTest(case=name):
                    proc, installed = run(name, path, *args)
                    self.assertNotEqual(proc.returncode, 0)
                    # PowerShell wraps long error lines.
                    said = re.sub(r"\x1b\[[0-9;]*m|[\s|]+", " ", proc.stdout + proc.stderr)
                    self.assertIn(message, re.sub(" +", " ", said))
                    self.assertFalse(installed)


class SourceTests(unittest.TestCase):
    """What must hold in the source, also where PowerShell is not installed."""

    @classmethod
    def setUpClass(cls):
        cls.source = INSTALLER.read_text(encoding="utf-8")

    def function(self, name: str) -> str:
        match = re.search(rf"^function {re.escape(name)}\b.*?^}}", self.source, re.S | re.M)
        self.assertIsNotNone(match, name)
        return match.group(0)

    @unittest.skipUnless(PWSH, "needs PowerShell 7")
    def test_it_parses(self):
        code = (f"$e = $null; [void][Management.Automation.Language.Parser]::ParseFile({quote(INSTALLER)}, [ref]$null, [ref]$e); "
                "$e | ForEach-Object { \"$_\" }; exit $e.Count")
        proc = subprocess.run([PWSH, "-NoProfile", "-Command", code], capture_output=True, text=True, timeout=180)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_installers_are_checked_right_before_they_run(self):
        app = self.function("Install-App")
        self.assertEqual(app.count("Start-Process"), 1)
        self.assertLess(app.index("Assert-Authenticode $file"), app.index("Start-Process"))
        # setup.exe and .msi alike: the check is not inside a branch.
        self.assertRegex(app, r"(?m)^    Assert-Authenticode \$file")
        cli = self.function("Install-Cli")
        self.assertLess(cli.index("Assert-Authenticode"), cli.index("Install-CuaFile"))
        self.assertNotIn("Copy-Item", cli)

    def test_the_publisher_is_fixed(self):
        self.assertEqual(re.findall(r"^\$AuthenticodePublisher = (.*)$", self.source, re.M), ["'Cua AI, Inc.'"])

    def test_there_is_one_checked_way_to_download(self):
        self.assertNotIn("Invoke-WebRequest", self.source)
        self.assertEqual(self.source.count("[Net.WebRequest]::Create"), 1)
        self.assertIn("AllowAutoRedirect = $false", self.function("Get-Remote"))
        self.assertIn("CreateNew", self.function("Get-Remote"))
        artifact = self.function("Get-Artifact")
        order = [artifact.index(x) for x in ("Assert-ManifestEntry", "Get-Remote", "Get-Sha256Hex", "Test-Signature")]
        self.assertEqual(order, sorted(order))

    def test_the_summary_no_longer_says_downloads_checked(self):
        self.assertNotIn("downloads checked", self.source)


if __name__ == "__main__":
    unittest.main()

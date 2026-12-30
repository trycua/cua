"""CI pushes with the token it was given, and never shows that token.

actions/checkout stores the job's GITHUB_TOKEN in .git/config as an
Authorization header. Git sends it even when the push URL carries another
token, so push-generated reached GitHub as github-actions[bot]: "Permission to
trycua/cua.git denied to github-actions[bot]". These tests run the real step
against a local git server that accepts only the app token.
"""

import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
from threading import Thread

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
ACTION = ROOT / ".github/actions/push-generated"
HELPER = "git-app-auth.sh"
APP, JOB = "app-token-for-tests", "job-token-for-tests"


def basic(token: str) -> str:
    return "basic " + base64.b64encode(f"x-access-token:{token}".encode()).decode()


@pytest.fixture(autouse=True)
def clean_git(monkeypatch, tmp_path):
    """No git configuration or hooks from the machine that runs the tests."""
    for name in [n for n in os.environ if n.startswith("GIT_")]:
        monkeypatch.delenv(name)
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", os.devnull)
    monkeypatch.setenv("GIT_CONFIG_NOSYSTEM", "1")
    monkeypatch.setenv("HOME", str(tmp_path))


def git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
        cwd=cwd, check=True, capture_output=True, text=True,
    ).stdout.strip()


@pytest.fixture
def server(tmp_path):
    """`git http-backend` over HTTP: anyone reads, only the app token pushes."""
    root = tmp_path / "server"
    root.mkdir()
    backend = str(Path(git(root, "--exec-path")) / "git-http-backend")
    push_auth = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def serve(self):
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            path, _, query = self.path.partition("?")
            auth = self.headers.get_all("Authorization") or []
            if "git-receive-pack" in self.path:
                push_auth.append(auth)
                if auth != [basic(APP)]:
                    # GitHub: 401 asks for credentials, 403 refuses the ones sent.
                    self.send_response(403 if auth else 401)
                    if not auth:
                        self.send_header("WWW-Authenticate", 'Basic realm="git"')
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
            env = {
                **os.environ, "GIT_PROJECT_ROOT": str(root), "GIT_HTTP_EXPORT_ALL": "1",
                "REQUEST_METHOD": self.command, "PATH_INFO": path, "QUERY_STRING": query,
                "CONTENT_TYPE": self.headers.get("Content-Type", ""), "CONTENT_LENGTH": str(len(body)),
                "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
                "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""), "REMOTE_USER": "app",
            }
            out = subprocess.run([backend], input=body, env=env, capture_output=True, check=True).stdout
            head, _, payload = out.partition(b"\r\n\r\n")
            headers = dict(line.split(": ", 1) for line in head.decode().split("\r\n"))
            self.send_response(int(headers.pop("Status", "200").split()[0]))
            for name, value in headers.items():
                self.send_header(name, value)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST = serve

    httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    Thread(target=httpd.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{httpd.server_port}", root, push_auth
    finally:
        httpd.shutdown()
        httpd.server_close()


def run_push_generated(tmp_path: Path, server) -> tuple[subprocess.CompletedProcess, Path, str]:
    url, root, _ = server
    bare = root / "o/r.git"
    bare.mkdir(parents=True)
    git(bare, "init", "-q", "--bare")
    git(bare, "config", "uploadpack.allowAnySHA1InWant", "true")
    git(bare, "config", "http.receivepack", "true")
    work = tmp_path / "work"
    git(tmp_path, "init", "-q", "-b", "feature", str(work))
    (work / "gen.txt").write_text("stale\n")
    git(work, "add", "-A")
    git(work, "commit", "-q", "-m", "base")
    git(work, "push", "-q", str(bare), "feature")
    head = git(work, "rev-parse", "HEAD")
    git(work, "remote", "add", "origin", f"{url}/o/r.git")
    # What actions/checkout leaves behind.
    git(work, "config", f"http.{url}/.extraheader", f"AUTHORIZATION: {basic(JOB)}")
    (work / "gen.txt").write_text("regenerated\n")

    # Record the arguments of every git process.
    tools = tmp_path / "bin"
    tools.mkdir()
    argv_log = tmp_path / "argv.log"
    real = shutil.which("git")
    (tools / "git").write_text(f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{argv_log}"\nexec "{real}" "$@"\n')
    (tools / "git").chmod(0o755)

    step = yaml.safe_load((ACTION / "action.yml").read_text())["runs"]["steps"][0]
    values = {
        "inputs.paths": "gen.txt", "inputs.token": APP, "inputs.message": "regenerate",
        "github.event.pull_request.head.ref": "feature",
        "github.event.pull_request.head.sha": head, "github.repository": "o/r",
    }
    env = {k: re.sub(r"\$\{\{ (.*?) \}\}", lambda m: values[m[1]], v) for k, v in step["env"].items()}
    # Sends a github.com URL to the local server too, credentials kept, so a
    # step that names github.com itself is tested and never leaves the machine.
    rewrite = [
        (f"https://x-access-token:{APP}@github.com/", url.replace("://", f"://x-access-token:{APP}@") + "/"),
        ("https://github.com/", f"{url}/"),
    ]
    (tmp_path / "gitconfig").write_text(
        "".join(f'[url "{new}"]\n\tinsteadOf = {old}\n' for old, new in rewrite)
    )
    result = subprocess.run(
        ["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", step["run"]],
        cwd=work, capture_output=True, text=True, timeout=60,
        env={
            **os.environ, **env, "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}",
            "GITHUB_SERVER_URL": url, "GITHUB_ACTION_PATH": str(ACTION),
            "GITHUB_OUTPUT": str(tmp_path / "output"), "GIT_TERMINAL_PROMPT": "0",
            "GIT_CONFIG_GLOBAL": str(tmp_path / "gitconfig"),
        },
    )
    return result, bare, argv_log.read_text()


def test_generated_files_are_pushed_as_the_app(tmp_path, server) -> None:
    result, bare, argv = run_push_generated(tmp_path, server)
    assert result.returncode == 0, result.stderr
    assert git(bare, "show", "feature:gen.txt") == "regenerated"
    assert (tmp_path / "output").read_text() == "pushed=true\n"
    assert server[2] and all(auth == [basic(APP)] for auth in server[2])
    encoded = basic(APP).split()[1]
    assert APP not in argv and encoded not in argv
    # The only mention in the log is the line that masks the encoded token.
    log = result.stdout.replace(f"::add-mask::{encoded}\n", "") + result.stderr
    assert APP not in log and encoded not in log


def workflow_steps():
    for path in sorted((ROOT / ".github").glob("workflows/*.y*ml")) + sorted(
        (ROOT / ".github/actions").glob("*/action.yml")
    ):
        data = yaml.safe_load(path.read_text())
        for job_id, job in (data.get("jobs") or {"action": data.get("runs")}).items():
            yield path, job_id, job.get("steps") or []


TOKEN_IN_URL = re.compile(r"https?://[^\s\"'/@]*\$[^\s\"'/@]*@")
PUSH = re.compile(r"^\s*(?:if )?git (?:-C \S+ )?push\b", re.M)


def test_no_script_puts_a_token_in_a_url() -> None:
    assert TOKEN_IN_URL.search('"https://x-access-token:${GH_TOKEN}@github.com/o/r.git"')
    paths = [p for d in ("workflows", "actions", "scripts") for p in (ROOT / ".github" / d).rglob("*")
             if p.is_file() and "tests" not in p.parts and p.suffix in {".yml", ".yaml", ".sh", ".py"}]
    offenders = [str(p.relative_to(ROOT)) for p in paths if TOKEN_IN_URL.search(p.read_text(encoding="utf-8"))]
    assert offenders == []


def test_every_push_with_another_token_replaces_the_one_checkout_stored() -> None:
    offenders, checked = [], 0
    for path, job_id, steps in workflow_steps():
        stored = None
        for step in steps:
            if str(step.get("uses", "")).startswith("actions/checkout@"):
                options = step.get("with") or {}
                stored = None if options.get("persist-credentials") is False else options.get("token", "")
            run = step.get("run", "")
            if not PUSH.search(run):
                continue
            token = (step.get("env") or {}).get("GH_TOKEN", "")
            if re.fullmatch(r"\$\{\{ (github\.token|secrets\.GITHUB_TOKEN) \}\}", token):
                continue
            checked += 1
            if HELPER not in run and stored != token:
                offenders.append(f"{path.name}:{job_id}:{step.get('name')}")
    assert checked >= 8, "the scan no longer finds the pushes"
    assert offenders == [], json.dumps(offenders, indent=2)

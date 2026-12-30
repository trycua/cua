"""Secrets stay off the command line and out of `.git/config`: real `git`, run
on this host as the guest would run it, against an HTTP server that wants a
password. Each on both API surfaces."""

from __future__ import annotations

import asyncio
import base64
import http.server
import inspect
import json
import os
import subprocess
import threading
import types

import pytest
from e2b import (
    AsyncSandbox,
    CommandExitException,
    GitUpstreamException,
    InvalidArgumentException,
    Sandbox,
    SandboxException,
)
from e2b._backend import ProcEvent, set_backend
from e2b.sandbox_sync._loop import Loop
from fake_backend import FakeBackend, FakeMachine, FakeProcess, NotFound

USER, PASSWORD = "bot@corp", 's3cr\'et/%p "q" $x'
QUOTED = "s3cr%27et%2F%25p%20%22q%22%20%24x"


def do(x):
    return Loop.run(x) if inspect.isawaitable(x) else x


class HostProcess(FakeProcess):
    """A process of this host."""

    def __init__(self, proc):
        super().__init__("reply", None)
        self.queue = asyncio.Queue()
        self._p = proc
        self._task = asyncio.ensure_future(self._collect())

    async def _collect(self):
        out, err = await asyncio.gather(self._p.stdout.read(), self._p.stderr.read())
        self._put("stdout", out)
        self._put("stderr", err)
        self._exit(await self._p.wait())

    async def write_stdin(self, data):
        self._p.stdin.write(data)
        await self._p.stdin.drain()


class HostMachine(FakeMachine):
    """Runs commands on this host, with `home` as the user's home."""

    home = None

    async def spawn(self, argv, *, env, cwd, user, timeout_ms, stdin, pty=None):
        self.spawned.append(dict(argv=argv, env=env, user=user, stdin=stdin))
        base = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        proc = await asyncio.create_subprocess_exec(
            *argv,
            env={
                **base,
                "HOME": str(self.home),
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_TRACE": str(self.home / "trace"),  # git logs what it executes here
                **env,
            },
            cwd=cwd or self.home,
            stdin=asyncio.subprocess.PIPE if stdin else asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        return HostProcess(proc)


@pytest.fixture(params=["async", "sync"])
def guest(request, tmp_path):
    """`.sb` on either surface, `.m` its machine, `.home` its home."""
    home = tmp_path / "home"
    home.mkdir()
    (home / ".gitconfig").write_text(
        "[user]\n\tname = T\n\temail = t@example.com\n[init]\n\tdefaultBranch = main\n"
        # what a helper configured earlier would keep if git told it the password
        f"[credential]\n\thelper = store --file={home}/stored\n"
    )
    b = FakeBackend()
    set_backend(b)
    m = HostMachine("e2b-host", "w")
    m.home = home
    m.dirs.add(str(home))
    b.machines[m.sandbox_id] = m
    sb = AsyncSandbox(m)
    yield types.SimpleNamespace(
        sb=Sandbox(sb) if request.param == "sync" else sb, m=m, home=home, backend=b
    )
    set_backend(None)


@pytest.fixture
def remote(tmp_path):
    """`repo.git` with one commit, served by git's own CGI for USER only."""
    root = tmp_path / "srv"
    work = tmp_path / "work"
    env = {**os.environ, "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}

    def git(*args):
        subprocess.run(
            ["git", "-c", "user.name=T", "-c", "user.email=t@example.com", *args],
            check=True,
            capture_output=True,
            env=env,
        )

    git("init", "-b", "main", str(work))
    (work / "a.txt").write_text("a\n")
    git("-C", str(work), "add", "-A")
    git("-C", str(work), "-c", "core.hooksPath=/dev/null", "commit", "-m", "one")
    git("clone", "--bare", str(work), str(root / "repo.git"))
    git("-C", str(root / "repo.git"), "config", "http.receivepack", "true")
    want = "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_POST(self):
            n = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(n)
            if self.headers.get("Authorization") != want:
                self.send_response(401)
                self.send_header("WWW-Authenticate", 'Basic realm="r"')
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            path, _, query = self.path.partition("?")
            out = subprocess.run(
                ["git", "http-backend"],
                input=body,
                capture_output=True,
                env={
                    **env,
                    "GIT_PROJECT_ROOT": str(root),
                    "GIT_HTTP_EXPORT_ALL": "1",
                    "REMOTE_USER": "bot",
                    "REQUEST_METHOD": self.command,
                    "PATH_INFO": path,
                    "QUERY_STRING": query,
                    "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                    "CONTENT_LENGTH": str(n),
                    "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
                },
            ).stdout
            head, _, data = out.partition(b"\r\n\r\n")
            headers = [h.split(": ", 1) for h in head.decode().split("\r\n")]
            status = next((v for k, v in headers if k == "Status"), "200 OK")
            self.send_response(int(status.split()[0]))
            for k, v in headers:
                if k != "Status":
                    self.send_header(k, v)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        do_GET = do_POST

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield types.SimpleNamespace(
        url=f"http://127.0.0.1:{server.server_port}/repo.git",
        host=f"127.0.0.1:{server.server_port}",
        path=root / "repo.git",
    )
    server.shutdown()
    server.server_close()


def leaks(text: str) -> bool:
    return any(s in text for s in (PASSWORD, QUOTED, "s3cr"))


def check_nothing_leaked(guest, *repos):
    """No command line (ours, or one git executed), environment handed to the
    guest agent, repository or credential store has the password."""
    for s in guest.m.spawned:
        assert not leaks(json.dumps(s, default=str)), s
    trace = (guest.home / "trace").read_text()
    assert "git" in trace and not leaks(trace)
    assert not (guest.home / "stored").exists()
    for repo in repos:
        for d, _, files in os.walk(repo / ".git"):
            for f in files:
                with open(os.path.join(d, f), "rb") as fh:
                    assert b"s3cr" not in fh.read(), f


def origin(repo) -> str:
    r = subprocess.run(
        ["git", "config", "--file", str(repo / ".git" / "config"), "remote.origin.url"],
        capture_output=True,
        text=True,
        check=True,
    )
    return r.stdout.strip()


def test_a_commit_author_needs_no_configured_identity(guest):
    """As in e2b, the author given is the committer too, and the half that is
    not given comes from the sandbox's configuration."""
    git, repo = guest.sb.git, guest.home / "r"
    do(git.init(str(repo)))

    def last():
        r = subprocess.run(
            ["git", "-C", str(repo), "log", "-1", "--format=%an <%ae>|%cn <%ce>"],
            capture_output=True,
            text=True,
            check=True,
        )
        return r.stdout.strip()

    do(git.commit(str(repo), "one", author_name="Ada", allow_empty=True))
    assert last() == "Ada <t@example.com>|Ada <t@example.com>"
    (guest.home / ".gitconfig").write_text("[user]\n\tuseConfigOnly = true\n")
    do(git.commit(str(repo), "two", "Ada", "ada@example.com", allow_empty=True))
    assert last() == "Ada <ada@example.com>|Ada <ada@example.com>"


def test_clone_pull_and_push_with_a_password(guest, remote):
    git, repo = guest.sb.git, guest.home / "r"
    do(git.clone(remote.url, str(repo), branch="main", depth=1, username=USER, password=PASSWORD))
    assert (repo / "a.txt").read_text() == "a\n" and origin(repo) == remote.url
    (repo / "b.txt").write_text("b\n")
    do(git.add(str(repo)))
    do(git.commit(str(repo), "two"))
    do(git.push(str(repo), branch="main", username=USER, password=PASSWORD))
    log = subprocess.run(
        ["git", "-C", str(remote.path), "log", "--format=%s", "main"],
        capture_output=True,
        text=True,
    )
    assert log.stdout.split() == ["two", "one"]
    do(git.pull(str(repo), branch="main", username=USER, password=PASSWORD))
    check_nothing_leaked(guest, repo)


@pytest.mark.parametrize("stored", [False, True])
def test_a_push_with_a_password_sets_the_upstream(guest, remote, stored):
    git, repo = guest.sb.git, guest.home / "r"
    do(git.clone(remote.url, str(repo), username=USER, password=PASSWORD))
    if stored:  # credentials that no longer work: the given ones are used
        config = ["git", "-C", str(repo), "config", "remote.origin.url"]
        subprocess.run([*config, remote.url.replace("://", "://old:gone@")], check=True)
    do(git.create_branch(str(repo), "topic"))
    do(git.push(str(repo), branch="topic", username=USER, password=PASSWORD))
    status = do(git.status(str(repo)))
    assert (status.current_branch, status.upstream) == ("topic", "origin/topic")
    check_nothing_leaked(guest, repo)


def test_a_push_with_a_password_goes_to_the_push_url_only(guest, remote):
    git, repo = guest.sb.git, guest.home / "r"
    do(git.clone(remote.url, str(repo), username=USER, password=PASSWORD))
    for key, url in (("url", "http://127.0.0.1:9/fetch.git"), ("pushurl", remote.url)):
        subprocess.run(["git", "-C", str(repo), "config", f"remote.origin.{key}", url], check=True)
    do(git.create_branch(str(repo), "topic"))
    do(git.push(str(repo), branch="topic", username=USER, password=PASSWORD))
    assert (remote.path / "refs" / "heads" / "topic").exists()


def git_out(repo, *args) -> str:
    r = subprocess.run(["git", "-C", str(repo), *args], capture_output=True, text=True, check=True)
    return r.stdout.strip()


@pytest.mark.parametrize("options", [{}, {"branch": "topic", "set_upstream": False}])
def test_every_push_with_a_password_goes_to_the_push_url(guest, remote, options):
    git, repo = guest.sb.git, guest.home / "r"
    do(git.clone(remote.url, str(repo), username=USER, password=PASSWORD))
    git_out(repo, "config", "remote.origin.url", "http://127.0.0.1:9/fetch.git")
    git_out(repo, "config", "remote.origin.pushurl", remote.url)
    do(git.create_branch(str(repo), "topic"))
    do(git.push(str(repo), username=USER, password=PASSWORD, **options))
    assert (remote.path / "refs" / "heads" / "topic").exists()
    check_nothing_leaked(guest, repo)


@pytest.mark.parametrize("stored", [False, True])
def test_a_pull_with_a_password_merges_the_upstream_of_the_branch(guest, remote, stored):
    git, repo = guest.sb.git, guest.home / "r"
    do(git.clone(remote.url, str(repo), username=USER, password=PASSWORD))
    do(git.create_branch(str(repo), "topic"))
    do(git.push(str(repo), branch="topic", username=USER, password=PASSWORD))
    # Both branches move on at the remote; only the change of topic may arrive.
    for branch in ("main", "topic"):
        tree = git_out(remote.path, "rev-parse", f"{branch}^{{tree}}")
        who = ["-c", "user.name=T", "-c", "user.email=t@example.com"]
        new = git_out(remote.path, *who, "commit-tree", tree, "-p", branch, "-m", f"on-{branch}")
        git_out(remote.path, "update-ref", f"refs/heads/{branch}", new)
    if stored:  # credentials that no longer work: the given ones are used
        git_out(repo, "config", "remote.origin.url", remote.url.replace("://", "://old:gone@"))
    do(git.pull(str(repo), username=USER, password=PASSWORD))
    assert git_out(repo, "log", "--format=%s").split() == ["on-topic", "one"]
    check_nothing_leaked(guest, repo)


def test_a_pull_with_a_password_needs_an_upstream(guest, remote):
    git, repo = guest.sb.git, guest.home / "r"
    do(git.clone(remote.url, str(repo), username=USER, password=PASSWORD))
    do(git.create_branch(str(repo), "topic"))
    with pytest.raises(GitUpstreamException, match="topic"):
        do(git.pull(str(repo), username=USER, password=PASSWORD))


def test_status_reports_file_names_as_they_are(guest):
    git, repo = guest.sb.git, guest.home / "n"
    do(git.init(str(repo)))
    names = ["\u65e5\u672c.txt", "a -> b.txt", 'q"uote.txt', "sp ace.txt"]
    for name in names:
        (repo / name).write_text(name)
    assert sorted(f.name for f in do(git.status(str(repo))).file_status) == sorted(names)
    do(git.add(str(repo)))
    do(git.commit(str(repo), "one"))
    (repo / names[0]).rename(repo / "\u672c.txt")
    do(git.add(str(repo)))
    [renamed] = do(git.status(str(repo))).file_status
    assert (renamed.name, renamed.renamed_from) == ("\u672c.txt", names[0])
    assert renamed.status == "renamed" and renamed.staged


def test_checking_out_a_missing_branch_keeps_the_file_of_that_name(guest):
    """`git checkout notes` restores the file `notes` when there is no such branch."""
    git, repo = guest.sb.git, guest.home / "c"
    do(git.init(str(repo)))
    (repo / "notes").write_text("committed")
    do(git.add(str(repo)))
    do(git.commit(str(repo), "one"))
    (repo / "notes").write_text("not committed yet")
    with pytest.raises(CommandExitException):
        do(git.checkout_branch(str(repo), "notes"))
    assert (repo / "notes").read_text() == "not committed yet"
    do(git.create_branch(str(repo), "topic"))
    do(git.checkout_branch(str(repo), "main"))
    assert do(git.status(str(repo))).current_branch == "main"


def test_a_clone_url_is_not_read_as_an_option(guest, tmp_path):
    """git runs the program that `--upload-pack` names."""
    git, source, ran = guest.sb.git, tmp_path / "source", tmp_path / "ran"
    do(git.init(str(source)))
    with pytest.raises(CommandExitException):
        do(git.clone(f"--upload-pack=touch {ran};", str(source), cwd=str(guest.home)))
    assert not ran.exists()


def test_credentials_in_the_clone_url_are_taken_out_of_it(guest, remote):
    url = remote.url.replace("://", f"://bot%40corp:{QUOTED}@")
    do(guest.sb.git.clone(url, cwd=str(guest.home)))
    repo = guest.home / "repo"
    assert (repo / "a.txt").exists() and origin(repo) == remote.url
    check_nothing_leaked(guest, repo)


def test_a_failed_clone_or_push_leaves_nothing_behind(guest, remote):
    git, repo = guest.sb.git, guest.home / "r"
    with pytest.raises(CommandExitException) as info:
        do(git.clone(remote.url, str(repo), username=USER, password="s3cr-wrong"))
    assert "Authentication failed" in info.value.stderr and not leaks(str(info.value))
    assert not repo.exists()
    do(git.clone(remote.url, str(repo), username=USER, password=PASSWORD))
    with pytest.raises(CommandExitException):
        do(git.push(str(repo), branch="main", username=USER, password="s3cr-wrong"))
    assert origin(repo) == remote.url
    check_nothing_leaked(guest, repo)


def test_the_password_is_only_offered_to_the_host_it_is_for(guest, remote):
    git = guest.sb.git
    async_git = getattr(git, "_g", git)
    with pytest.raises(CommandExitException, match="[Cc]ould not read Username|terminal prompts"):
        do(
            async_git._git_with_auth(
                ["ls-remote", remote.url], "https://other.example/x.git", USER, PASSWORD
            )
        )


def test_storing_credentials_is_only_done_when_asked_and_off_the_command_line(guest, remote):
    git, repo = guest.sb.git, guest.home / "r"
    do(
        git.clone(
            remote.url,
            str(repo),
            username=USER,
            password=PASSWORD,
            dangerously_store_credentials=True,
        )
    )
    stored = remote.url.replace("://", f"://bot%40corp:{QUOTED}@")
    assert origin(repo) == stored
    assert not (repo / ".git" / "config.lock").exists()
    assert (repo / ".git" / "config").stat().st_mode & 0o077 == 0
    for s in guest.m.spawned:
        assert not leaks(json.dumps(s, default=str))
    assert not leaks((guest.home / "trace").read_text())
    do(git.pull(str(repo)))  # the stored URL works by itself
    # the same for a remote whose URL carries them, added or replaced
    guest.m.spawned.clear()
    do(git.remote_add(str(repo), "up", stored))
    do(git.remote_add(str(repo), "origin", stored, overwrite=True))
    assert do(git.remote_get(str(repo), "up")) == stored == origin(repo)
    for s in guest.m.spawned:
        assert not leaks(json.dumps(s, default=str))


def test_authenticate_hands_the_password_to_git_on_stdin(guest):
    # `credential.helper store` with git's default file in the guest's home
    (guest.home / ".gitconfig").write_text("")
    do(guest.sb.git.dangerously_authenticate(USER, PASSWORD, host="git.example"))
    assert "s3cr" in (guest.home / ".git-credentials").read_text()
    for s in guest.m.spawned:
        assert not leaks(json.dumps(s, default=str))
    assert not leaks((guest.home / "trace").read_text())


def test_credentials_that_cannot_be_sent_are_refused(guest, remote):
    git = guest.sb.git
    with pytest.raises(ValueError, match="http"):
        do(git.clone("git@host:x.git", username="u", password="p"))
    with pytest.raises(ValueError, match="line breaks"):
        do(git.clone(remote.url, username="u", password="p\nhost=evil"))
    with pytest.raises(ValueError, match="line breaks"):
        do(git.dangerously_authenticate("u", "p\nhost=evil"))
    assert guest.m.spawned == []


def test_the_gateway_gets_its_json_and_token_but_our_command_has_neither(guest, monkeypatch):
    bin_dir = guest.home / "bin"
    bin_dir.mkdir()
    gateway = bin_dir / "mcp-gateway"
    gateway.write_text(
        "#!/bin/sh\n"
        'printf "%s\\0" "$@" > "$HOME/args"\n'
        'printf %s "$GATEWAY_ACCESS_TOKEN" > "$HOME/token"\n'
        'cat > "$HOME/stdin"\n'
    )
    gateway.chmod(0o755)
    (guest.home / ".bash_profile").write_text(f'PATH="{bin_dir}:$PATH"\n')

    async def create(template, **kw):
        return guest.m

    monkeypatch.setattr(guest.backend, "create", create)
    mcp = {"github": {"token": 's3cr\'et \\n "q" \u00e9'}}
    sb = do(type(guest.sb).create(mcp=mcp))
    # what e2b's mcp-gateway takes: the JSON itself, and the token in the environment
    assert (guest.home / "args").read_text().split("\0") == ["--config", json.dumps(mcp), ""]
    assert (guest.home / "token").read_text() == sb._mcp_token
    assert (guest.home / "stdin").read_text() == ""  # the secrets' pipe is not passed on
    # what the guest agent is sent, and may log or put on a sudo command line
    started = [s for s in guest.m.spawned if "mcp-gateway" in s["argv"][-1]]
    assert len(started) == 1 and started[0]["user"] == "root"
    for s in guest.m.spawned:
        for text in [*s["argv"], *s["env"], *s["env"].values()]:
            assert not leaks(text) and "github" not in text
            assert sb._mcp_token not in text


def test_a_gateway_that_fails_is_reported_with_its_error(guest, monkeypatch):
    async def create(template, **kw):
        return guest.m

    monkeypatch.setattr(guest.backend, "create", create)
    with pytest.raises(SandboxException, match="Failed to start MCP gateway.*not found"):
        do(type(guest.sb).create(mcp={"a": {}}))
    assert guest.m.deleted


@pytest.mark.parametrize("running", [True, False])
def test_a_command_whose_input_cannot_be_written(running):
    """Still running: it is stopped. Ended already: its own error is raised."""
    b = FakeBackend()
    set_backend(b)
    try:
        sb = do(AsyncSandbox.create("w"))
        m = b.machines[sb.sandbox_id]
        real, procs = m.spawn, []

        async def spawn(*a, **k):
            p = await real(*a, **k)

            async def refuse(data):
                raise NotFound("stdin is closed")

            p.write_stdin = refuse
            procs.append(p)
            return p

        m.spawn = spawn
        expected = Exception if running else CommandExitException
        with pytest.raises(expected) as info:
            do(sb.commands._run_with_input("forever" if running else "fail 3", "x\n"))
        assert isinstance(info.value, CommandExitException) is not running
        assert procs[0].done
    finally:
        set_backend(None)


# ── names that look like git options ──────────────────────────────────────────


@pytest.fixture
def cloned(guest, remote):
    """A clone (from a path) with one change that is not committed."""
    repo = guest.home / "r"
    do(guest.sb.git.clone(str(remote.path), str(repo)))
    (repo / "a.txt").write_text("changed\n")
    return repo


@pytest.mark.parametrize(
    "call",
    [
        lambda git, repo, run: git.pull(repo, f"--upload-pack={run}"),
        lambda git, repo, run: git.pull(repo, branch=f"--upload-pack={run}"),
        lambda git, repo, run: git.push(repo, f"--receive-pack={run}"),
        lambda git, repo, run: git.push(repo, branch=f"--receive-pack={run}"),
        lambda git, repo, run: git.push(repo, branch=f"--receive-pack={run}", set_upstream=False),
    ],
    ids=["pull-remote", "pull-branch", "push-remote", "push-branch", "push-branch-only"],
)
def test_a_remote_or_branch_name_runs_no_program(guest, cloned, call):
    ran = guest.home / "ran"
    try:
        do(call(guest.sb.git, str(cloned), f"touch {ran};"))
    except (InvalidArgumentException, CommandExitException) as e:
        error = e
    assert not ran.exists()
    assert isinstance(error, InvalidArgumentException) and "start with '-'" in str(error)


@pytest.mark.parametrize(
    "call",
    [
        lambda git, repo: git.checkout_branch(repo, "--force"),
        lambda git, repo: git.reset(repo, target="--hard"),
        lambda git, repo: git.delete_branch(repo, "--list"),
        lambda git, repo: git.remote_get(repo, "--all"),
        lambda git, repo: git.remote_add(repo, "--mirror=fetch", "https://example.com/r.git"),
    ],
    ids=["checkout", "reset", "delete", "remote-get", "remote-add"],
)
def test_a_name_is_no_option_of_a_local_command(guest, cloned, call):
    try:
        do(call(guest.sb.git, str(cloned)))
        error = None
    except (InvalidArgumentException, CommandExitException) as e:
        error = e
    assert (cloned / "a.txt").read_text() == "changed\n"  # `--force` and `--hard` discard it
    assert isinstance(error, InvalidArgumentException) and "start with '-'" in str(error)


def test_the_previous_branch_can_be_checked_out(guest, cloned):
    git, repo = guest.sb.git, str(cloned)
    do(git.create_branch(repo, "topic"))
    do(git.checkout_branch(repo, "main"))
    do(git.checkout_branch(repo, "-"))
    assert do(git.status(repo)).current_branch == "topic"


def test_a_path_or_value_that_starts_with_a_dash_is_taken_as_it_is(guest):
    git = guest.sb.git
    do(git.init("--bare"))
    assert (guest.home / "--bare" / ".git").is_dir()
    do(git.set_config("core.pager", "-R"))
    assert do(git.get_config("core.pager")) == "-R"

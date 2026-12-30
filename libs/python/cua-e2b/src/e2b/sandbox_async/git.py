"""`sandbox.git`: e2b's git helper, as `git` commands in the sandbox (run
with `commands.run`, so failures raise `CommandExitException`).

A username and password never go on a command line, where every process of the
sandbox could read them: the shell reads them from its stdin and git asks a
credential helper for them, which exists for that one command and that one
host. They are written to a git config or credential store only where the
caller asks for that."""

from __future__ import annotations

import secrets
import shlex
from dataclasses import dataclass, field
from typing import Dict, Iterable, List, Literal, Optional, Tuple
from urllib.parse import quote, unquote, urlsplit, urlunsplit

from e2b.exceptions import GitUpstreamException, InvalidArgumentException

GitResetMode = Literal["soft", "mixed", "hard", "merge", "keep"]

_STATUS = {
    "M": "modified",
    "A": "added",
    "D": "deleted",
    "R": "renamed",
    "C": "copied",
    "T": "typechange",
    "U": "conflict",
    "?": "untracked",
}


@dataclass
class GitFileStatus:
    name: str
    status: str
    index_status: str
    working_tree_status: str
    staged: bool
    renamed_from: Optional[str] = None


@dataclass
class GitStatus:
    current_branch: Optional[str]
    upstream: Optional[str]
    ahead: int
    behind: int
    detached: bool
    file_status: List[GitFileStatus] = field(default_factory=list)

    @property
    def is_clean(self) -> bool:
        return not self.file_status

    @property
    def has_changes(self) -> bool:
        return bool(self.file_status)

    @property
    def has_staged(self) -> bool:
        return any(f.staged for f in self.file_status)

    @property
    def has_untracked(self) -> bool:
        return any(f.status == "untracked" for f in self.file_status)

    @property
    def has_conflicts(self) -> bool:
        return any(f.status == "conflict" for f in self.file_status)

    @property
    def total_count(self) -> int:
        return len(self.file_status)

    @property
    def staged_count(self) -> int:
        return sum(1 for f in self.file_status if f.staged)

    @property
    def unstaged_count(self) -> int:
        return sum(1 for f in self.file_status if f.working_tree_status not in (" ", "?", ""))

    @property
    def untracked_count(self) -> int:
        return sum(1 for f in self.file_status if f.status == "untracked")

    @property
    def conflict_count(self) -> int:
        return sum(1 for f in self.file_status if f.status == "conflict")


@dataclass
class GitBranches:
    branches: List[str]
    current_branch: Optional[str]


def parse_status(porcelain: str) -> GitStatus:
    """`git status --porcelain=v1 --branch -z` output: NUL-terminated entries
    with the names as they are (without `-z` git quotes and escapes them)."""
    st = GitStatus(None, None, 0, 0, False, [])
    entries = iter(porcelain.split("\0"))
    for entry in entries:
        if entry.startswith("## "):
            head = entry[3:]
            if head.startswith("HEAD (no branch)"):
                st.detached = True
                continue
            if head.startswith("No commits yet on "):
                st.current_branch = head[len("No commits yet on ") :].strip()
                continue
            track = ""
            if " [" in head:
                head, track = head.split(" [", 1)
            branch, _, upstream = head.partition("...")
            st.current_branch = branch or None
            st.upstream = upstream or None
            for part in track.rstrip("]").split(","):
                part = part.strip()
                if part.startswith("ahead "):
                    st.ahead = int(part[6:])
                elif part.startswith("behind "):
                    st.behind = int(part[7:])
            continue
        if len(entry) < 4:
            continue
        x, y, name = entry[0], entry[1], entry[3:]
        # The old name of a rename or copy is the next entry.
        renamed_from = next(entries, None) if x in "RC" or y in "RC" else None
        if "U" in (x, y) or (x, y) in (("A", "A"), ("D", "D")):
            status = "conflict"
        elif x == "?":
            status = "untracked"
        else:
            status = _STATUS.get(x if x != " " else y, "modified")
        st.file_status.append(
            GitFileStatus(
                name=name,
                status=status,
                index_status=x,
                working_tree_status=y,
                staged=x not in (" ", "?"),
                renamed_from=renamed_from,
            )
        )
    return st


def _split_credentials(url: str) -> Tuple[str, Optional[str], Optional[str]]:
    """An http(s) URL without the user and password in it, and those."""
    parts = urlsplit(url)
    userinfo, at, host = parts.netloc.rpartition("@")
    if parts.scheme not in ("http", "https") or not at:
        return url, None, None
    username, _, password = userinfo.partition(":")
    clean = urlunsplit((parts.scheme, host, parts.path, parts.query, parts.fragment))
    return clean, unquote(username) or None, unquote(password) or None


def _join_credentials(url: str, username: Optional[str], password: Optional[str]) -> str:
    parts = urlsplit(url)
    auth = quote(username or "", safe="") + (":" + quote(password, safe="") if password else "")
    return urlunsplit(
        (parts.scheme, f"{auth}@{parts.netloc}", parts.path, parts.query, parts.fragment)
    )


def _lines(*values: Optional[str]) -> str:
    """`values` as the lines a command reads from its stdin."""
    for v in values:
        if v and any(c in v for c in "\n\r\0"):
            raise ValueError("git credentials cannot contain line breaks or NUL")
    return "".join(f"{v or ''}\n" for v in values)


def _name(what: str, value: str) -> str:
    """The name of a remote, branch or commit for a git command line. git would
    take one that starts with a dash as an option, and some of those run a
    program (`--upload-pack=<command>`). `--` is no guard: `git pull` hands the
    name on without it. No remote, branch or commit has such a name."""
    if value.startswith("-") and value != "-":  # `-` is the previous branch
        raise InvalidArgumentException(f"a git {what} cannot start with '-': {value!r}")
    return value


# A credential helper that answers from its environment.
_HELPER = (
    '!f() { test "$1" = get || exit 0; '
    """printf 'username=%s\\npassword=%s\\n' "$CUA_GIT_USERNAME" "$CUA_GIT_PASSWORD"; }; f"""
)


class Git:
    """Git operations in the sandbox."""

    def __init__(self, commands):
        self._commands = commands

    async def _git(
        self,
        args: List[str],
        path=None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        cmd = shlex.join(["git", *(["-C", path] if path else []), *args])
        env = {"GIT_TERMINAL_PROMPT": "0", **(envs or {})}
        return await self._commands.run(
            cmd,
            envs=env,
            user=user,
            cwd=cwd,
            timeout=timeout if timeout is not None else 60,
            request_timeout=request_timeout,
        )

    async def _git_with_auth(
        self,
        args: List[str],
        url: str,
        username: Optional[str],
        password: Optional[str],
        path=None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
        config: Iterable[str] = (),
    ):
        """`_git`, logging in to the host of `url` as `username`."""
        parts = urlsplit(url)
        if parts.scheme not in ("http", "https"):
            raise ValueError("git credentials need an http(s) URL")
        helper = f"credential.{parts.scheme}://{parts.netloc}.helper"
        # The empty value drops the configured helpers, which would answer
        # first and would store what this one says.
        argv = ["git", "-c", f"{helper}=", "-c", f"{helper}={_HELPER}"]
        for setting in config:
            argv += ["-c", setting]
        argv += [*(["-C", path] if path else []), *args]
        return await self._commands._run_with_input(
            "IFS= read -r CUA_GIT_USERNAME && IFS= read -r CUA_GIT_PASSWORD || exit 1\n"
            "export CUA_GIT_USERNAME CUA_GIT_PASSWORD\n"
            f"exec {shlex.join(argv)} </dev/null",
            _lines(username, password),
            envs={"GIT_TERMINAL_PROMPT": "0", **(envs or {})},
            user=user,
            cwd=cwd,
            timeout=timeout if timeout is not None else 60,
            request_timeout=request_timeout,
        )

    async def _store_url(
        self, path, name, url, envs=None, user=None, cwd=None, timeout=None, request_timeout=None
    ):
        """`git remote set-url` for a URL with a password in it. git takes the
        value on its command line only, so it writes a placeholder to a copy
        of the config (under git's own lock) and the shell fills in the URL."""
        mark = f"cua-url-{secrets.token_hex(8)}"
        value = '"' + url.replace("\\", "\\\\").replace('"', '\\"') + '"'
        key = shlex.quote(f"remote.{name}.url")
        return await self._commands._run_with_input(
            "umask 077\n"
            "IFS= read -r url || exit 1\n"
            f"cd -- {shlex.quote(path)} && cfg=$(git rev-parse --git-common-dir)/config || exit 1\n"
            '(set -C; : > "$cfg.lock") || exit 1\n'
            """trap 'rm -f -- "$cfg.lock"' EXIT\n"""
            'cat -- "$cfg" > "$cfg.lock" || exit 1\n'
            f'git config --file "$cfg.lock" {key} {mark} || exit 1\n'
            'text=$(cat -- "$cfg.lock") || exit 1\n'
            f"""printf '%s%s%s\\n' "${{text%%{mark}*}}" "$url" "${{text#*{mark}}}" > "$cfg.lock" """
            '&& mv -f -- "$cfg.lock" "$cfg"',
            _lines(value),
            envs=envs,
            user=user,
            cwd=cwd,
            timeout=timeout if timeout is not None else 60,
            request_timeout=request_timeout,
        )

    async def clone(
        self,
        url: str,
        path: Optional[str] = None,
        branch: Optional[str] = None,
        depth: Optional[int] = None,
        username: Optional[str] = None,
        password: Optional[str] = None,
        envs: Optional[Dict[str, str]] = None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
        dangerously_store_credentials: bool = False,
    ):
        clean, url_username, url_password = _split_credentials(url)
        if not (username or password):
            username, password = url_username, url_password
        args = ["clone"]
        if branch:
            args += ["--branch", branch, "--single-branch"]
        if depth:
            args += ["--depth", str(depth)]
        args += ["--", clean]  # a URL like `--upload-pack=<program>` is no option
        if path:
            args.append(path)
        if not (username or password):
            return await self._git(args, None, envs, user, cwd, timeout, request_timeout)
        r = await self._git_with_auth(
            args, clean, username, password, None, envs, user, cwd, timeout, request_timeout
        )
        if dangerously_store_credentials:
            await self._store_url(
                path or clean.rstrip("/").rsplit("/", 1)[-1].removesuffix(".git"),
                "origin",
                _join_credentials(clean, username, password),
                envs,
                user,
                cwd,
                timeout,
                request_timeout,
            )
        return r

    async def init(
        self,
        path: str,
        bare: bool = False,
        initial_branch: Optional[str] = None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        args = [
            "init",
            *(["--bare"] if bare else []),
            *(["--initial-branch", initial_branch] if initial_branch else []),
            "--",
            path,
        ]
        return await self._git(args, None, envs, user, cwd, timeout, request_timeout)

    async def remote_add(
        self,
        path: str,
        name: str,
        url: str,
        fetch: bool = False,
        overwrite: bool = False,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        _name("remote", name)
        clean, username, password = _split_credentials(url)
        if (
            overwrite
            and await self.remote_get(path, name, envs, user, cwd, timeout, request_timeout)
            is not None
        ):
            r = await self._git(
                ["remote", "set-url", "--", name, clean],
                path,
                envs,
                user,
                cwd,
                timeout,
                request_timeout,
            )
        else:
            r = await self._git(
                ["remote", "add", "--", name, clean],
                path,
                envs,
                user,
                cwd,
                timeout,
                request_timeout,
            )
        if username or password:
            await self._store_url(path, name, url, envs, user, cwd, timeout, request_timeout)
        if fetch:
            r = await self._git(["fetch", name], path, envs, user, cwd, timeout, request_timeout)
        return r

    async def remote_get(
        self,
        path: str,
        name: str,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ) -> Optional[str]:
        r = await self._commands.run(
            shlex.join(["git", "-C", path, "remote", "get-url", _name("remote", name)])
            + " 2>/dev/null || true",
            envs=envs,
            user=user,
            cwd=cwd,
            timeout=timeout if timeout is not None else 60,
            request_timeout=request_timeout,
        )
        return r.stdout.strip() or None

    async def status(
        self, path: str, envs=None, user=None, cwd=None, timeout=None, request_timeout=None
    ) -> GitStatus:
        r = await self._git(
            ["status", "--porcelain=v1", "--branch", "-z"],
            path,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
        )
        return parse_status(r.stdout)

    async def branches(
        self, path: str, envs=None, user=None, cwd=None, timeout=None, request_timeout=None
    ) -> GitBranches:
        r = await self._git(
            ["branch", "--format=%(HEAD) %(refname:short)"],
            path,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
        )
        names, current = [], None
        for line in r.stdout.splitlines():
            if not line.strip():
                continue
            name = line[2:].strip()
            if name.startswith("("):  # detached HEAD
                continue
            names.append(name)
            if line.startswith("*"):
                current = name
        return GitBranches(branches=names, current_branch=current)

    async def create_branch(
        self,
        path: str,
        branch: str,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        return await self._git(
            ["checkout", "-b", branch], path, envs, user, cwd, timeout, request_timeout
        )

    async def checkout_branch(
        self,
        path: str,
        branch: str,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        # Without `--`, a name that is no branch but a file discards its changes.
        return await self._git(
            ["checkout", _name("branch", branch), "--"],
            path,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
        )

    async def delete_branch(
        self,
        path: str,
        branch: str,
        force: bool = False,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        return await self._git(
            ["branch", "-D" if force else "-d", _name("branch", branch)],
            path,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
        )

    async def add(
        self,
        path: str,
        files: Optional[List[str]] = None,
        all: bool = True,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        args = ["add", *(["--", *files] if files else (["-A"] if all else ["."]))]
        return await self._git(args, path, envs, user, cwd, timeout, request_timeout)

    async def commit(
        self,
        path: str,
        message: str,
        author_name: Optional[str] = None,
        author_email: Optional[str] = None,
        allow_empty: bool = False,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        # Settings, not `--author`: git also needs a committer, and takes the half
        # that is not given from the sandbox's own configuration.
        args = [
            *(["-c", f"user.name={author_name}"] if author_name else []),
            *(["-c", f"user.email={author_email}"] if author_email else []),
            *["commit", "-m", message],
            *(["--allow-empty"] if allow_empty else []),
        ]
        return await self._git(args, path, envs, user, cwd, timeout, request_timeout)

    async def reset(
        self,
        path: str,
        mode: Optional[GitResetMode] = None,
        target: Optional[str] = None,
        paths: Optional[List[str]] = None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        args = [
            "reset",
            *([f"--{mode}"] if mode else []),
            *([_name("target", target)] if target else []),
            *(["--", *paths] if paths else []),
        ]
        return await self._git(args, path, envs, user, cwd, timeout, request_timeout)

    async def restore(
        self,
        path: str,
        paths: List[str],
        staged: Optional[bool] = None,
        worktree: Optional[bool] = None,
        source: Optional[str] = None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        args = [
            "restore",
            *(["--staged"] if staged else []),
            *(["--worktree"] if worktree else []),
            *([f"--source={source}"] if source else []),
            "--",
            *paths,
        ]
        return await self._git(args, path, envs, user, cwd, timeout, request_timeout)

    async def _push_url(self, path, remote, *rest) -> str:
        """Where git pushes to for `remote`: its `pushurl`, or else its `url`."""
        if not await self.remote_get(path, remote, *rest):
            raise ValueError(f"remote {remote!r} not found")
        r = await self._git(["remote", "get-url", "--push", remote], path, *rest)
        return r.stdout.strip()

    async def _tracked(self, path, remote, *rest) -> Tuple[str, str]:
        """The remote and the ref there that `git pull [remote]` merges."""
        r = await self._git(["branch", "--show-current"], path, *rest)
        branch = r.stdout.strip()
        if not branch:
            raise GitUpstreamException("no branch is checked out: pass `branch` to pull")
        name = await self.get_config(f"branch.{branch}.remote", "local", path, *rest)
        ref = await self.get_config(f"branch.{branch}.merge", "local", path, *rest)
        if not name or not ref or remote not in (None, name):
            where = f" on remote {remote!r}" if remote else ""
            raise GitUpstreamException(
                f"branch {branch!r} has no upstream{where}: pass `branch` to pull"
            )
        return name, ref

    async def _with_remote_auth(
        self, op, path, remote, username, password, envs, user, cwd, timeout, request_timeout, extra
    ):
        remote = _name("remote", remote or "origin")
        if not (username or password):
            return await self._git(
                [op, remote, *extra], path, envs, user, cwd, timeout, request_timeout
            )
        rest = (envs, user, cwd, timeout, request_timeout)
        if op == "push":
            url = await self._push_url(path, remote, *rest)
        else:
            url = await self.remote_get(path, remote, *rest)
        if not url:
            raise ValueError(f"remote {remote!r} not found")
        clean, _, _ = _split_credentials(url)
        return await self._git_with_auth(
            [op, clean, *extra],
            clean,
            username,
            password,
            path,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
        )

    async def push(
        self,
        path: str,
        remote: Optional[str] = None,
        branch: Optional[str] = None,
        set_upstream: bool = True,
        username=None,
        password=None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        extra = [*([_name("branch", branch)] if branch else [])]
        if set_upstream and branch:
            name = _name("remote", remote or "origin")
            rest = (envs, user, cwd, timeout, request_timeout)
            if not (username or password):
                return await self._git(["push", "-u", name, branch], path, *rest)
            # By the name of the remote: git tracks no branch of a bare URL.
            url = await self._push_url(path, name, *rest)
            clean, _, _ = _split_credentials(url)
            return await self._git_with_auth(
                ["push", "-u", name, branch],
                clean,
                username,
                password,
                path,
                *rest,
                # Credentials stored in the URL would be used instead of the given ones.
                config=[f"remote.{name}.pushurl={clean}"] if clean != url else [],
            )
        return await self._with_remote_auth(
            "push",
            path,
            remote,
            username,
            password,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
            extra,
        )

    async def pull(
        self,
        path: str,
        remote: Optional[str] = None,
        branch: Optional[str] = None,
        username=None,
        password=None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        extra = [*([_name("branch", branch)] if branch else [])]
        if not remote and not branch and not (username or password):
            return await self._git(["pull"], path, envs, user, cwd, timeout, request_timeout)
        if not branch and (username or password):
            # Pulled by its URL, a remote gives its default branch if none is named.
            remote, ref = await self._tracked(
                path, remote, envs, user, cwd, timeout, request_timeout
            )
            extra = [ref]
        return await self._with_remote_auth(
            "pull",
            path,
            remote,
            username,
            password,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
            extra,
        )

    def _scope(self, scope: str, path: Optional[str]):
        return (
            ["--local"] if scope == "local" else ["--system"] if scope == "system" else ["--global"]
        )

    async def set_config(
        self,
        key: str,
        value: str,
        scope: str = "global",
        path: Optional[str] = None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        return await self._git(
            ["config", *self._scope(scope, path), "--", key, value],
            path if scope == "local" else None,
            envs,
            user,
            cwd,
            timeout,
            request_timeout,
        )

    async def get_config(
        self,
        key: str,
        scope: str = "global",
        path: Optional[str] = None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ) -> Optional[str]:
        loc = ["-C", path] if (path and scope == "local") else []
        r = await self._commands.run(
            shlex.join(["git", *loc, "config", *self._scope(scope, path), "--get", key])
            + " || true",
            envs=envs,
            user=user,
            cwd=cwd,
            timeout=timeout if timeout is not None else 60,
            request_timeout=request_timeout,
        )
        return r.stdout.strip() or None

    async def dangerously_authenticate(
        self,
        username: str,
        password: str,
        host: str = "github.com",
        protocol: str = "https",
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        _lines(protocol, host, username, password)  # refused before anything is configured
        await self.set_config(
            "credential.helper", "store", "global", None, envs, user, cwd, timeout, request_timeout
        )
        line = f"protocol={protocol}\nhost={host}\nusername={username}\npassword={password}\n\n"
        return await self._commands._run_with_input(
            "git credential approve",  # reads up to the empty line
            line,
            envs=envs,
            user=user,
            cwd=cwd,
            timeout=timeout if timeout is not None else 60,
            request_timeout=request_timeout,
        )

    async def configure_user(
        self,
        name: str,
        email: str,
        scope: str = "global",
        path: Optional[str] = None,
        envs=None,
        user=None,
        cwd=None,
        timeout=None,
        request_timeout=None,
    ):
        await self.set_config(
            "user.name", name, scope, path, envs, user, cwd, timeout, request_timeout
        )
        await self.set_config(
            "user.email", email, scope, path, envs, user, cwd, timeout, request_timeout
        )

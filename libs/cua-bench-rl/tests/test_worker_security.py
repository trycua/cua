"""Who may use a worker, and which task folders it may load."""

import hmac
import os
import stat
import subprocess
import sys
from unittest.mock import MagicMock

import aiohttp
import pytest
from cua_bench_rl.workers import worker_manager, worker_security, worker_server
from cua_bench_rl.workers.worker_client import CBEnvWorkerClient
from cua_bench_rl.workers.worker_manager import cleanup_workers, create_workers
from worker_helpers import TOKEN, create_test_task, make_client

ENDPOINTS = [
    ("POST", "/reset", {"env_path": "x"}),
    ("POST", "/step", {"action": {"type": "DoneAction"}, "env_id": 0}),
    ("GET", "/screenshot?env_id=0", None),
    ("POST", "/shutdown", {}),
    ("GET", "/openapi.json", None),
    ("GET", "/no-such-page", None),
]


@pytest.fixture
def tasks(tmp_path, monkeypatch, server_token):
    """A task root, with make() recording the folders it is asked to run."""
    root = tmp_path / "tasks"
    root.mkdir()
    monkeypatch.setenv("OSGYM_TASK_ROOTS", str(root))
    made = []

    def make(path, split):
        made.append(path)
        raise RuntimeError("stop here")

    monkeypatch.setattr(worker_server, "make", make)
    return root, made


def add_task(path):
    path.mkdir(parents=True)
    (path / "main.py").touch()
    return path


class TestToken:
    @pytest.mark.parametrize("method,path,body", ENDPOINTS)
    @pytest.mark.parametrize("token", [None, "", "wrong", TOKEN + "x", TOKEN[:-1], "t\u00f6ken"])
    def test_rejected_without_the_token(self, server_token, method, path, body, token):
        headers = {} if token is None else {"Authorization": f"Bearer {token}".encode()}
        response = make_client(token=None).request(method, path, json=body, headers=headers)
        assert response.status_code == 401
        assert response.headers["www-authenticate"] == "Bearer"

    def test_other_scheme_is_rejected(self, server_token):
        client = make_client(token=None)
        response = client.post("/shutdown", json={}, headers={"Authorization": f"Basic {TOKEN}"})
        assert response.status_code == 401

    def test_accepted_with_the_token(self, server_token):
        assert make_client().post("/shutdown", json={}).status_code == 200

    @pytest.mark.parametrize("sent", [None, "", "None", TOKEN])
    def test_server_without_a_token_refuses_everyone(self, sent):
        assert make_client(token=sent).post("/shutdown", json={}).status_code == 401

    def test_health_needs_no_token(self, server_token):
        assert make_client(token=None).get("/health").status_code == 200

    def test_comparison_is_constant_time(self, monkeypatch):
        compare = MagicMock(side_effect=hmac.compare_digest)
        monkeypatch.setattr(worker_security.hmac, "compare_digest", compare)
        assert not worker_security.is_authorized("Bearer wrong", TOKEN)
        assert worker_security.is_authorized(f"Bearer {TOKEN}", TOKEN)
        assert compare.call_count == 2

    def test_token_file_is_private(self, tmp_path, monkeypatch):
        monkeypatch.setenv("OSGYM_RUNTIME_DIR", str(tmp_path / "run"))
        path = worker_security.store_token(8001, TOKEN)
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700
        assert os.listdir(path.parent) == [path.name]

    def test_only_the_own_token_file_is_removed(self):
        path = worker_security.store_token(8001, "a-newer-worker-token")
        worker_security.remove_token(8001, TOKEN)
        assert path.exists()
        worker_security.remove_token(8001, "a-newer-worker-token")
        assert not path.exists()

    def test_find_token(self, monkeypatch):
        worker_security.store_token(8001, TOKEN)
        assert worker_security.find_token("http://localhost:8001") == TOKEN
        assert worker_security.find_token("http://localhost:8002") is None
        # A local token is never sent to another machine.
        assert worker_security.find_token("http://trainer.example:8001") is None
        monkeypatch.setenv("OSGYM_WORKER_TOKEN", "from-the-environment")
        assert worker_security.find_token("http://trainer.example:8001") == "from-the-environment"


class TestBrowserRequests:
    @pytest.mark.parametrize(
        "host",
        [
            "evil.example",
            "evil.example:8001",
            "127.0.0.1.evil.example",
            "localhost.evil.example",
            "127.0.0.1@evil.example",
            "evil.example/health?",
            "127.0.0.1/health?",
            "192.168.1.5:8001",
            "0.0.0.0:8001",
            "127.0.0.1:port",
            "",
        ],
    )
    @pytest.mark.parametrize("path", ["/health", "/screenshot?env_id=0"])
    def test_foreign_host_is_rejected(self, server_token, host, path):
        response = make_client().get(path, headers={"Host": host})
        assert response.status_code == 403

    @pytest.mark.parametrize("host", ["127.0.0.1:8001", "localhost", "LOCALHOST:1", "[::1]:8001"])
    def test_loopback_host_is_accepted(self, server_token, host):
        assert make_client().get("/health", headers={"Host": host}).status_code == 200

    def test_two_host_headers_are_rejected(self, server_token):
        headers = [("Host", "127.0.0.1"), ("Host", "evil.example")]
        assert make_client().get("/health", headers=headers).status_code == 403

    def test_configured_host_is_accepted(self, server_token, monkeypatch):
        monkeypatch.setenv("OSGYM_ALLOWED_HOSTS", "a.example, Trainer.Example")
        response = make_client().get("/health", headers={"Host": "trainer.example:8001"})
        assert response.status_code == 200

    @pytest.mark.parametrize("origin", ["https://evil.example", "http://127.0.0.1:8001", "null"])
    def test_cross_origin_request_is_rejected(self, server_token, origin):
        client = make_client()
        preflight = client.options(
            "/reset", headers={"Origin": origin, "Access-Control-Request-Method": "POST"}
        )
        simple = client.post("/shutdown", json={}, headers={"Origin": origin})
        for response in (preflight, simple):
            assert response.status_code == 403
            assert not [h for h in response.headers if h.startswith("access-control-")]

    def test_no_cors_headers(self, server_token):
        response = make_client().get("/health")
        assert not [h for h in response.headers if h.startswith("access-control-")]

    def test_unlisted_ip_is_rejected(self, server_token, monkeypatch):
        assert make_client(peer="10.0.0.5").get("/health").status_code == 403
        monkeypatch.setenv("OSGYM_ALLOWED_IPS", "127.0.0.1,10.0.0.5")
        assert make_client(peer="10.0.0.5").get("/health").status_code == 200

    @pytest.mark.parametrize("value", ["", " , "])
    def test_empty_ip_list_does_not_allow_every_ip(self, server_token, monkeypatch, value):
        monkeypatch.setenv("OSGYM_ALLOWED_IPS", value)
        assert make_client(peer="10.0.0.5").get("/health").status_code == 403
        assert make_client().get("/health").status_code == 200

    @pytest.mark.parametrize(
        ("allowed", "peer"),
        [
            ("10.0.0.5", "::ffff:10.0.0.5"),  # IPv4 client of a worker bound to "::"
            ("2001:DB8::0:5", "2001:db8::5"),
            ("::1", "::1"),
        ],
    )
    def test_listed_ip_is_accepted_in_any_spelling(self, server_token, monkeypatch, allowed, peer):
        monkeypatch.setenv("OSGYM_ALLOWED_IPS", allowed)
        assert make_client(peer=peer).get("/health").status_code == 200
        assert make_client(peer="::ffff:10.0.0.6").get("/health").status_code == 403


class TestTaskRoots:
    def reset(self, env_path):
        return make_client().post("/reset", json={"env_path": str(env_path)})

    def test_task_in_root_is_loaded(self, tasks):
        root, made = tasks
        task = add_task(root / "nested" / "task")
        assert self.reset(task).json()["detail"] == "stop here"
        assert made == [str(task.resolve())]

    def test_relative_path_and_default_root_are_the_working_directory(self, tasks, monkeypatch):
        root, made = tasks
        task = add_task(root / "task")
        monkeypatch.delenv("OSGYM_TASK_ROOTS")
        monkeypatch.chdir(root)
        self.reset("./task")
        assert made == [str(task.resolve())]

    def test_paths_outside_the_root_are_rejected(self, tasks):
        root, made = tasks
        outside = add_task(root.parent / "outside")
        add_task(root.parent / "tasks-evil")
        (root / "link").symlink_to(outside)
        (root / "task").mkdir()
        (root / "task" / "main.py").symlink_to(outside / "main.py")
        for path in (
            outside,
            root / ".." / "outside",
            root.parent / "tasks-evil",
            root / "link",
            root / "task",
            "/",
            "bad\0path",
        ):
            assert self.reset(path).status_code == 403, path
        assert made == []

    def test_missing_task_is_a_client_error(self, tasks):
        root, made = tasks
        assert self.reset(root / "missing").status_code == 400
        assert made == []

    def test_rejected_reset_keeps_running_envs(self, tasks, monkeypatch):
        release = MagicMock()
        monkeypatch.setattr(worker_server, "_release_env", release)
        assert self.reset(tasks[0].parent).status_code == 403
        release.assert_not_called()

    def test_filesystem_root_is_no_task_root(self, tmp_path):
        with pytest.raises(ValueError, match="filesystem root"):
            worker_security.resolve_task_roots(["/"])
        with pytest.raises(ValueError, match="not a directory"):
            worker_security.resolve_task_roots([tmp_path / "missing"])
        (tmp_path / f"a{os.pathsep}b").mkdir()
        with pytest.raises(ValueError, match="must not contain"):
            worker_security.resolve_task_roots([tmp_path / f"a{os.pathsep}b"])


class TestMain:
    @pytest.fixture
    def run_main(self, monkeypatch, tmp_path):
        """Run main() up to the bind; return the uvicorn config."""
        import uvicorn

        # main() sets these: have monkeypatch restore them.
        for name in ("WORKER_TOKEN", "WORKER_PORT", "ALLOWED_HOSTS", "TASK_ROOTS"):
            monkeypatch.setenv(f"OSGYM_{name}", "")
        monkeypatch.chdir(tmp_path)
        configs = []
        monkeypatch.setattr(uvicorn.Config, "bind_socket", lambda self: MagicMock())
        monkeypatch.setattr(
            uvicorn.Server, "run", lambda self, sockets: configs.append(self.config)
        )

        def run(*argv):
            worker_server.main(list(argv))
            return configs[-1]

        return run

    def test_defaults(self, run_main, tmp_path):
        assert run_main().host == "127.0.0.1"
        first = os.environ["OSGYM_WORKER_TOKEN"]
        assert len(first) >= 43
        assert os.environ["OSGYM_TASK_ROOTS"] == str(tmp_path.resolve())
        os.environ["OSGYM_WORKER_TOKEN"] = ""
        run_main()
        assert os.environ["OSGYM_WORKER_TOKEN"] != first

    @pytest.mark.parametrize("host", ["0.0.0.0", "::", "192.168.1.5", "trainer.example", ""])
    def test_remote_bind_needs_opt_in(self, run_main, host, capsys):
        with pytest.raises(SystemExit):
            run_main("--host", host)
        assert "--allow-remote" in capsys.readouterr().err
        assert run_main("--host", host, "--allow-remote").host == host
        assert os.environ["OSGYM_WORKER_TOKEN"]

    def test_token_file(self, run_main, tmp_path):
        (tmp_path / "token").write_text(TOKEN + "\n")
        run_main("--token-file", str(tmp_path / "token"))
        assert os.environ["OSGYM_WORKER_TOKEN"] == TOKEN

    @pytest.mark.parametrize("token", ["short", "", "has a space in the middle"])
    def test_unusable_token_is_refused(self, run_main, tmp_path, token):
        (tmp_path / "token").write_text(token)
        with pytest.raises(SystemExit):
            run_main("--token-file", str(tmp_path / "token"))


class TestCreateWorkers:
    async def test_remote_bind_needs_opt_in(self, monkeypatch):
        monkeypatch.setattr(
            worker_manager.subprocess, "Popen", MagicMock(side_effect=AssertionError)
        )
        with pytest.raises(ValueError, match="allow_remote"):
            await create_workers(n_workers=1, allowed_ips=["127.0.0.1"], host="0.0.0.0")

    async def test_local_client_works_without_token_setup(self, tmp_path):
        task = create_test_task(tmp_path)
        broken = create_test_task(tmp_path, "broken", evaluate="raise KeyError('no answer file')")
        workers = await create_workers(
            n_workers=2, allowed_ips=["127.0.0.1"], task_roots=[tmp_path]
        )
        try:
            assert workers[0].token != workers[1].token
            assert workers[0].token not in repr(workers[0])
            async with aiohttp.ClientSession() as session:
                async with session.post(f"{workers[0].api_url}/shutdown", json={}) as response:
                    assert response.status == 401

            results = []
            for worker, path in zip(workers, (task, broken)):
                client = CBEnvWorkerClient(
                    {
                        "server_url": worker.api_url,
                        "task_configs": [{"env_path": str(path)}],
                        "max_step": 5,
                        "max_hist": 2,
                        "timeout": 60,
                    }
                )
                client.reset()
                client.step("<|action_start|>click(500,500)<|action_end|>")
                results.append(client.step("<|action_start|>done()<|action_end|>")[0])
            assert (results[0]["reward"], results[0]["error"]) == (1.0, None)
            assert results[1]["reward"] is None
            assert "no answer file" in results[1]["error"]
            assert results[1]["done"] is True
        finally:
            await cleanup_workers(workers)
        assert worker_security.find_token(workers[0].api_url) is None

    async def test_taken_port_keeps_the_running_workers_token(self, tmp_path):
        workers = await create_workers(
            n_workers=1, allowed_ips=["127.0.0.1"], task_roots=[tmp_path]
        )
        try:
            command = [sys.executable, "-m", "cua_bench_rl.workers.worker_server", "--port"]
            second = subprocess.run(
                [*command, str(workers[0].port)], capture_output=True, timeout=60, cwd=tmp_path
            )
            assert second.returncode != 0
            assert worker_security.find_token(workers[0].api_url) == workers[0].token
        finally:
            await cleanup_workers(workers)

    async def test_another_server_on_the_port_is_not_our_worker(self, tmp_path, monkeypatch):
        """Another process can take the port between choosing it and binding it."""
        first = await create_workers(n_workers=1, allowed_ips=["127.0.0.1"], task_roots=[tmp_path])
        try:
            monkeypatch.setattr(worker_manager, "_find_free_ports", lambda n: [first[0].port])
            with pytest.raises(RuntimeError, match="failed to start"):
                await cleanup_workers(
                    await create_workers(
                        n_workers=1, allowed_ips=["127.0.0.1"], task_roots=[tmp_path]
                    )
                )
            assert await first[0].health_check()
        finally:
            await cleanup_workers(first)

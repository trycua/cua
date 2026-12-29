"""Catalog files shared by processes, search credentials and Bedrock batch results."""

from __future__ import annotations

import asyncio
import io
import json
import subprocess
import sys
import textwrap
import time
from types import SimpleNamespace

import pytest
from cua_sandbox_apps.discovery import batch_enrich, onet

# -- the catalog file ----------------------------------------------------------


def _submit(catalog, *names):
    pytest.importorskip("claude_agent_sdk")
    from cua_sandbox_apps.discovery import discover

    apps = [{"name": name, "website": "", "category": ""} for name in names]
    tool = discover._make_ingress_tool(catalog)
    return asyncio.run(tool.handler({"apps": apps}))["content"][0]["text"]


def test_a_lock_file_of_a_crashed_run_does_not_block(tmp_path):
    (tmp_path / "raw.lock").touch()
    begin = time.monotonic()
    assert "1 new" in _submit(tmp_path / "raw.jsonl", "App")
    assert time.monotonic() - begin < 5


def test_an_app_added_by_another_process_during_the_wait_is_a_duplicate(tmp_path):
    pytest.importorskip("claude_agent_sdk")
    catalog = tmp_path / "raw.jsonl"
    code = """
        import sys, time
        from pathlib import Path
        from cua_sandbox_apps.discovery.file_lock import file_lock
        path = Path(sys.argv[1])
        with file_lock(path):
            print("locked", flush=True)
            time.sleep(1)
            path.write_text('{"name": "App"}\\n')
    """
    other = subprocess.Popen(
        [sys.executable, "-c", textwrap.dedent(code), str(catalog)],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert other.stdout.readline() == "locked\n"
        assert "1 new, 1 duplicates" in _submit(catalog, "App", "Other")
    finally:
        other.wait(10)
        other.stdout.close()
    assert [entry["name"] for entry in onet.read_jsonl(catalog)] == ["App", "Other"]


def test_nothing_is_written_without_the_lock(tmp_path):
    from cua_sandbox_apps.discovery.file_lock import file_lock

    path = tmp_path / "raw.jsonl"
    with file_lock(path):
        with pytest.raises(TimeoutError):
            with file_lock(path, timeout=0.1):
                pytest.fail("locked twice")
    with file_lock(path, timeout=0.1):
        pass


def test_a_half_written_line_does_not_stop_the_next_step(tmp_path):
    path = tmp_path / "raw.jsonl"
    path.write_text('{"name": "a"}\n{"name": "b", "desc\n{"name": "c"}\n', encoding="utf-8")
    assert onet.read_jsonl(path) == [{"name": "a"}, {"name": "c"}]


# -- search --------------------------------------------------------------------


def test_the_search_key_does_not_follow_a_redirect(monkeypatch):
    aiohttp = pytest.importorskip("aiohttp")
    from aiohttp import web

    keys = []

    async def target(request):
        keys.append(request.headers.get("X-Subscription-Token"))
        return web.json_response({})

    async def run():
        async def serve(handler):
            app = web.Application()
            app.router.add_get("/{path:.*}", handler)
            runner = web.AppRunner(app)
            await runner.setup()
            await web.TCPSite(runner, "127.0.0.1", 0).start()
            return runner, f"http://127.0.0.1:{runner.addresses[0][1]}/"

        other, other_url = await serve(target)

        async def redirect(request):
            raise web.HTTPFound(other_url)

        api, api_url = await serve(redirect)
        async with aiohttp.ClientSession() as session:

            class Session:
                def get(self, url, **kwargs):
                    assert url.startswith("https://api.search.brave.com/")
                    return session.get(api_url, **kwargs)

            results = await batch_enrich._brave_search("q", "secret", Session())
        await api.cleanup()
        await other.cleanup()
        return results

    assert asyncio.run(run()) == []
    assert keys == []


# -- batch results -------------------------------------------------------------


def _line(text):
    return json.dumps({"modelOutput": {"content": [{"type": "text", "text": text}]}})


@pytest.fixture
def fetch(monkeypatch, tmp_path):
    """``fetch_results`` of a job with these statuses and S3 objects."""
    pytest.importorskip("boto3")
    import boto3

    def run(objects, statuses=("Completed",)):
        statuses = list(statuses)
        uri = {"s3OutputDataConfig": {"s3Uri": "s3://bucket/out/"}}
        bedrock = SimpleNamespace(
            get_model_invocation_job=lambda jobIdentifier: {
                "status": statuses.pop(0),
                "outputDataConfig": uri,
            }
        )
        page = {"Contents": [{"Key": f"out/job/{name}"} for name in objects]}
        s3 = SimpleNamespace(
            get_paginator=lambda name: SimpleNamespace(paginate=lambda **kwargs: [page]),
            get_object=lambda Bucket, Key: {
                "Body": io.BytesIO(objects[Key.rsplit("/", 1)[1]].encode())
            },
        )
        monkeypatch.setattr(
            boto3, "client", lambda name, **kwargs: {"bedrock": bedrock, "s3": s3}[name]
        )
        monkeypatch.setattr(batch_enrich.time, "sleep", lambda seconds: None)
        output = tmp_path / "enriched.jsonl"
        count = batch_enrich.fetch_results("arn", output)
        names = [entry["name"] for entry in onet.read_jsonl(output)]
        assert count == len(names)
        return names

    return run


def test_the_output_files_of_bedrock_are_read(fetch):
    objects = {"records.jsonl.out": _line('{"name": "App"}'), "manifest.json.out": "{}"}
    assert fetch(objects) == ["App"]


def test_a_partially_completed_job_ends_the_wait(fetch):
    # A status that is waited out would pop from the empty list.
    objects = {"records.jsonl": _line('{"name": "App"}')}
    assert fetch(objects, ["InProgress", "PartiallyCompleted"]) == ["App"]


def test_unusable_answers_do_not_stop_the_fetch(fetch):
    lines = [
        _line('["a list"]'),
        _line('{"name": null}'),
        _line("null"),
        _line("no json"),
        _line("```json"),
        '{"modelOutput": null, "error": {"errorCode": 400}}',
        "[]",
        _line('```json\n{"name": "App"}\n```'),
    ]
    assert fetch({"records.jsonl": "\n".join(lines)}) == ["App"]


# -- verify --------------------------------------------------------------------


@pytest.mark.parametrize(
    "test, exit_code",
    [("def test(): pass", 0), ("def test(): assert False", 1), (None, 1)],
    ids=["passes", "fails", "no-test"],
)
def test_verify_exits_with_the_result(tmp_path, test, exit_code):
    from click.testing import CliRunner
    from cua_sandbox_apps.cli import cli

    (tmp_path / "app/linux").mkdir(parents=True)
    if test:
        (tmp_path / "app/linux/test_install.py").write_text(test, encoding="utf-8")
    result = CliRunner().invoke(cli, ["verify", "app", "--apps-dir", str(tmp_path)])
    assert result.exit_code == exit_code, result.output

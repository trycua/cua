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


def _half_written(path):
    path.write_text('{"name": "Old"}\n{"name": "Bro', encoding="utf-8")
    return path


def _names(path):
    return [entry["name"] for entry in onet.read_jsonl(path)]


def test_a_record_after_a_half_written_line_is_kept(tmp_path):
    path = _half_written(tmp_path / "records.jsonl")
    onet.write_jsonl([{"name": "New"}], path)
    onet.write_jsonl([{"name": "Newer"}], path)
    assert _names(path) == ["Old", "New", "Newer"]
    assert len(path.read_text(encoding="utf-8").splitlines()) == 4  # no blank lines


def test_an_app_submitted_after_a_half_written_line_is_kept(tmp_path):
    catalog = _half_written(tmp_path / "catalog.jsonl")
    _submit(catalog, "New")
    assert _names(catalog) == ["Old", "New"]


def test_an_enriched_app_after_a_half_written_line_is_kept(tmp_path):
    pytest.importorskip("claude_agent_sdk")
    from cua_sandbox_apps.discovery import enrich

    path = _half_written(tmp_path / "enriched.jsonl")
    submit = enrich._make_submit_tool(path, [])
    asyncio.run(submit.handler({"entry": {"name": "New"}}))
    assert _names(path) == ["Old", "New"]


@pytest.mark.parametrize("searxng_url", [None, "http://127.0.0.1:9"])
def test_a_search_after_a_half_written_line_is_kept(monkeypatch, tmp_path, searxng_url):
    if searxng_url:
        pytest.importorskip("aiohttp")

    async def search(entry, *args, **kwargs):
        return {**entry, "_search_results": {"q": [{}]}}

    monkeypatch.setattr(batch_enrich, "_search_one", search)
    apps, path = tmp_path / "apps.jsonl", _half_written(tmp_path / "searched.jsonl")
    onet.write_jsonl([{"name": "New"}], apps)
    asyncio.run(batch_enrich.run_search(apps, path, searxng_url=searxng_url))
    assert _names(path) == ["Old", "New"]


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
        before = len(onet.read_jsonl(output))
        count = batch_enrich.fetch_results("arn", output)
        names = [entry["name"] for entry in onet.read_jsonl(output)][before:]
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


def test_a_unicode_line_separator_does_not_split_a_record(fetch):
    raw = _line('{"name": "App"}').replace("{", '{"note": "a\u2028b\x85c", ', 1)
    assert fetch({"records.jsonl": raw + "\r\n" + _line('{"name": "Two"}')}) == ["App", "Two"]


def test_results_after_a_half_written_line_are_kept(fetch, tmp_path):
    _half_written(tmp_path / "enriched.jsonl")
    assert fetch({"records.jsonl": _line('{"name": "App"}')}) == ["App"]
    assert _names(tmp_path / "enriched.jsonl") == ["Old", "App"]


@pytest.mark.parametrize("status", ["Failed", "Stopped", "Expired"])
def test_a_job_without_results_is_an_error(fetch, status):
    with pytest.raises(RuntimeError, match=status):
        fetch({}, ["InProgress", status])


def test_the_fetch_command_fails_with_its_job(monkeypatch, tmp_path):
    boto3 = pytest.importorskip("boto3")
    from click.testing import CliRunner
    from cua_sandbox_apps.cli import cli

    job = {"status": "InProgress"}
    client = SimpleNamespace(get_model_invocation_job=lambda jobIdentifier: job)
    monkeypatch.setattr(boto3, "client", lambda name, **kwargs: client)
    args = ["--job-arn", "arn", "--no-poll", "--output", str(tmp_path / "out.jsonl")]
    result = CliRunner().invoke(cli, ["discover", "batch-fetch", *args])
    assert result.exit_code == 1 and "not finished yet" in result.output
    assert "Done" not in result.output


def test_each_app_is_submitted_once_with_its_best_search(monkeypatch, tmp_path):
    boto3 = pytest.importorskip("boto3")
    sent = []
    client = SimpleNamespace(
        put_object=lambda Bucket, Key, Body: sent.extend(Body.decode().splitlines()),
        create_model_invocation_job=lambda **kwargs: {"jobArn": "arn"},
    )
    monkeypatch.setattr(boto3, "client", lambda name, **kwargs: client)
    found = {"q": [{"title": "the evidence", "body": "", "href": ""}]}
    # A search without results is repeated, and an interrupted one leaves half a line.
    entries = [
        {"name": "App", "_search_results": {"q": []}},
        {"name": "app ", "_search_results": found},
        {"name": None},
        {"name": "Done", "_search_results": found},
    ]
    searches, enriched = tmp_path / "searches.jsonl", tmp_path / "enriched.jsonl"
    lines = [json.dumps(entry) for entry in entries]
    searches.write_text("\n".join([*lines, '{"name": "Ha']), encoding="utf-8")
    enriched.write_text('{"name": null}\n{"name": "Done"}\n', encoding="utf-8")

    batch_enrich.submit_batch(searches, s3_bucket="bucket", enriched_path=enriched)
    [record] = sent
    assert "the evidence" in record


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


# -- clean-up of the catalog -----------------------------------------------------


def _deduplicated(tmp_path, *names):
    pytest.importorskip("thefuzz")
    from cua_sandbox_apps.discovery.dedup import deduplicate

    source, target = tmp_path / "in.jsonl", tmp_path / "out.jsonl"
    source.write_text("".join(json.dumps({"name": name}) + "\n" for name in names))
    count = deduplicate(source, target)
    kept = [json.loads(line)["name"] for line in target.read_text().splitlines()]
    assert count == len(kept)
    return kept


@pytest.mark.parametrize(
    "names",
    [("Notepad", "Notepad++"), ("C", "C++", "C#"), ("2048", "360", "1942")],
    ids=["plus", "languages", "numbers"],
)
def test_different_apps_are_not_merged(tmp_path, names):
    assert _deduplicated(tmp_path, *names) == list(names)


def test_versions_and_suffixes_of_one_app_are_merged(tmp_path):
    assert _deduplicated(tmp_path, "Blender", "blender 4.2", "Blender App") == ["Blender"]
    assert _deduplicated(tmp_path, "Notepad++", "notepad++ 8.6") == ["Notepad++"]


@pytest.mark.parametrize("order", [1, -1])
def test_a_hallucinated_duplicate_does_not_replace_the_app(tmp_path, order):
    pytest.importorskip("thefuzz")
    from cua_sandbox_apps.discovery.dedup import deduplicate

    real = {"name": "Blender", "website": "https://blender.org", "hallucinated": False}
    ghost = {"name": "Blender 9", "id": "b", "hallucinated": True, "hallucination_reason": "none"}
    source, target = tmp_path / "in.jsonl", tmp_path / "out.jsonl"
    source.write_text("".join(json.dumps(entry) + "\n" for entry in [real, ghost][::order]))
    assert deduplicate(source, target) == 1
    assert json.loads(target.read_text()) == real


def test_a_search_result_without_a_text_does_not_stop_the_batch():
    results = [{"title": None, "body": None}, {"title": "Site", "body": "About"}]
    record = batch_enrich._make_batch_record(
        {"name": "App", "_search_results": {"q": results}}, "m"
    )
    prompt = record["modelInput"]["messages"][0]["content"]
    assert "Site: About" in prompt and "None" not in prompt


def test_an_entry_without_a_name_does_not_stop_the_next_step(tmp_path, monkeypatch):
    from cua_sandbox_apps.discovery import enrich

    raw = tmp_path / "raw.jsonl"
    raw.write_text('{"name": null}\n{"website": "x"}\n{"name": "App"}\n', encoding="utf-8")
    enriched = []

    async def enrich_app(entry, output_path, model):
        enriched.append(entry)

    monkeypatch.setattr(enrich, "enrich_app", enrich_app)
    asyncio.run(enrich.run_enrichment(raw, tmp_path / "enriched.jsonl"))
    assert enriched == [{"name": "App"}]


def test_a_catalog_entry_without_a_name_does_not_stop_a_submission(tmp_path):
    catalog = tmp_path / "raw.jsonl"
    catalog.write_text('{"name": null}\n{"name": "App"}\n', encoding="utf-8")
    assert "1 new, 1 duplicates, 1 invalid" in _submit(catalog, "app", "Other", None)

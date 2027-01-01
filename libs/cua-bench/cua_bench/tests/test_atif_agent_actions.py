"""``trajectory.json`` credits an agent's ``agent_action`` events to the agent (hermetic)."""

from __future__ import annotations

import io
import json
import types
from unittest.mock import MagicMock

from cua_bench.agents.gemini import GeminiAgent
from cua_bench.results import build_atif
from cua_bench.tracing import Tracing
from PIL import Image


def _png() -> bytes:
    out = io.BytesIO()
    Image.new("RGB", (8, 8)).save(out, format="PNG")
    return out.getvalue()


def _call(name: str, **args) -> types.SimpleNamespace:
    call = types.SimpleNamespace(name=name, args=args)
    return types.SimpleNamespace(text=None, function_call=call)


def _atif(rows, output_dir) -> dict:
    return build_atif(
        rows,
        output_dir,
        session_id="s",
        agent_name="gemini",
        model_name="default-model",
        description="do it",
    )


async def test_gemini_run_exports_its_actions_as_agent_tool_calls(tmp_path, monkeypatch):
    turns = [[_call("click", x=3, y=4), _call("type_text", text="hi")], [_call("done")]]

    async def generate_content(**_):
        content = types.SimpleNamespace(parts=turns.pop(0))
        return types.SimpleNamespace(
            candidates=[types.SimpleNamespace(content=content)], usage_metadata=None
        )

    models = types.SimpleNamespace(generate_content=generate_content)
    client = types.SimpleNamespace(aio=types.SimpleNamespace(models=models))
    genai = types.SimpleNamespace(Client=lambda **_: client)
    agent = GeminiAgent(api_key="k", model="gemini-test", max_steps=2)
    monkeypatch.setattr(agent, "_lazy_import_genai", lambda: (genai, MagicMock()))

    class Desktop:
        async def screenshot(self):
            return _png()

        async def execute_action(self, action):
            pass

    tracer = Tracing(None)
    tracer.start("t")
    await agent.perform_task("do it", Desktop(), tracer=tracer)
    doc = _atif(tracer._rows, tmp_path)

    steps = doc["steps"]
    assert [step["source"] for step in steps] == ["agent", "agent"]
    assert doc["final_metrics"]["total_steps"] == 2
    calls = [call for step in steps for call in step["tool_calls"]]
    assert [(call["function_name"], call["arguments"]) for call in calls] == [
        ("click", {"x": 3, "y": 4}),
        ("type_text", {"text": "hi"}),
    ]
    assert len({call["tool_call_id"] for call in calls}) == 2
    for step in steps:
        assert step["model_name"] == "gemini-test"
        (image,) = step["observation"]["results"][0]["content"]
        assert (tmp_path / image["source"]["path"]).read_bytes() == _png()


def test_an_action_event_without_an_action_name_keeps_its_data(tmp_path):
    row = {"event_name": "agent_action", "data_json": json.dumps({"note": "custom"})}
    (step,) = _atif([row], tmp_path)["steps"]
    assert step["source"] == "system"
    assert "custom" in step["message"][0]["text"]

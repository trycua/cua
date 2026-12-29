from __future__ import annotations

import importlib.util
import io
import json
import sys
import types
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "ci" / "warm_chooser.py"


def _load(monkeypatch):
    """The script, without the jev-use example it takes its validation from."""
    stubs = {
        "choose_action": ["validate_request"],
        "choose_decision": ["_resolve_s1_adapter"],
        "decision_models": ["DecisionRequest", "S1DecisionModel", "choose", "s1_model_identity"],
    }
    for name, attributes in stubs.items():
        module = types.ModuleType(name)
        vars(module).update(dict.fromkeys(attributes), MAX_INPUT_BYTES=1, S1_MODALITIES=())
        monkeypatch.setitem(sys.modules, name, module)
    monkeypatch.setattr(sys, "path", list(sys.path))
    spec = importlib.util.spec_from_file_location("warm_chooser", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_a_failing_decision_is_reported_and_the_next_one_is_answered(monkeypatch):
    failures = {
        "corrupt image": OSError("cannot identify image file"),
        "out of memory": RuntimeError("out of memory"),
        "no message": RuntimeError(),
    }

    class Chooser:
        def describe(self):
            return {}

        def decide(self, request, screenshot):
            if request in failures:
                raise failures[request]
            return {"kind": "selected"}, 1

    lines = [json.dumps({"request": r}) for r in (*failures, "good")]
    monkeypatch.setattr(sys, "stdin", io.StringIO("not json\n" + "\n".join(lines) + "\n"))
    out = io.StringIO()

    assert _load(monkeypatch).serve(Chooser(), out) == 0

    ready, not_json, corrupt, memory, silent, good = map(json.loads, out.getvalue().splitlines())
    assert ready["ready"] and "error" in not_json
    assert corrupt == {"error": "cannot identify image file"}
    assert memory == {"error": "out of memory"}
    assert silent == {"error": "RuntimeError"}
    assert good["decision"] == {"kind": "selected"}

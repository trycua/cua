from __future__ import annotations

import pytest
from cua_s1 import server
from cua_s1.driver import BaseDriver, DriverError
from cua_s1.pdf import PdfError
from cua_s1.server import structured_errors


def test_structured_errors_redact_paths_and_accessibility_values():
    @structured_errors
    def fail():
        raise PdfError(
            "failed",
            "Failure",
            path="/private/records/person.pdf",
            allowed_roots=["/private/records"],
            response={
                "tree_markdown": '[1] AXTextField "Secret" [value="private"]',
                "element": {"label": "Secret", "value": "private"},
            },
            host_location=r"C:\Users\person\record.pdf",
            safe_count=2,
        )

    error = fail()["error"]

    assert error["details"] == {
        "path": "<redacted>",
        "allowed_roots": "<redacted>",
        "response": "<redacted>",
        "host_location": "<redacted-path>",
        "safe_count": 2,
    }
    assert "/private" not in repr(error)
    assert "Secret" not in repr(error)


class RecordingDriver(BaseDriver):
    def __init__(self, failing=()):
        super().__init__()
        self.events = []
        self.failing = failing

    def call(self, tool, **args):
        self.events.append(tool)
        if tool in self.failing:
            raise DriverError("driver_tool_refused", f"{tool} refused", tool=tool)
        return {}

    def close(self):
        self.events.append("close")


@pytest.mark.parametrize(
    "failing, served, error, events",
    [
        ((), None, None, ["start_session", "end_session", "close"]),
        ((), KeyboardInterrupt, KeyboardInterrupt, ["start_session", "end_session", "close"]),
        (("end_session",), None, None, ["start_session", "end_session", "close"]),
        (("start_session",), None, DriverError, ["start_session", "close"]),
    ],
)
def test_the_server_releases_its_driver(monkeypatch, tmp_path, failing, served, error, events):
    driver = RecordingDriver(failing)

    class Server:
        def run(self, transport):
            if served:
                raise served

    monkeypatch.setenv("CUA_S1_PLANNER_FACTORY", "host:planner")
    monkeypatch.setenv("CUA_S1_ALLOWED_PDF_ROOTS", str(tmp_path))
    monkeypatch.setattr(server, "_load_planner", lambda spec: object())
    monkeypatch.setattr(server, "CuaDriver", lambda **kwargs: driver)
    monkeypatch.setattr(server, "create_mcp_server", lambda service: Server())

    if error is None:
        server.main()
    else:
        with pytest.raises(error):
            server.main()

    assert driver.events == events

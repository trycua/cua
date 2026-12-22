import asyncio
import unittest

from task_tools import TaskGrant, TaskRequest, TaskToolGate, normalize_origin

ORIGIN = "https://shop.example"
READ = TaskGrant(ORIGIN, "order_status", "pomerado_order_status", "read")
WRITE = TaskGrant(ORIGIN, "add_note", "pomerado_add_note", "write")


def receipt(**overrides):
    value = {"origin": ORIGIN + "/orders/7", "task": "order_status", "status": "ok", "effects": []}
    value.update(overrides)
    return value


class FakeTool:
    def __init__(self, result=None, error=None, delay=0.0):
        self.result, self.error, self.delay = result, error, delay
        self.calls = []

    async def __call__(self, name, arguments):
        self.calls.append((name, arguments))
        if self.delay:
            await asyncio.sleep(self.delay)
        if self.error:
            raise self.error
        return self.result


class OriginTest(unittest.TestCase):
    def test_normalizes_case_and_default_port(self):
        self.assertEqual(normalize_origin("HTTPS://Shop.Example:443/a?b"), ORIGIN)
        self.assertEqual(normalize_origin("http://127.0.0.1:8080/x"), "http://127.0.0.1:8080")

    def test_rejects_non_web_urls(self):
        for url in ("file:///etc/hosts", "javascript:alert(1)", "https:///nohost"):
            with self.assertRaises(ValueError):
                normalize_origin(url)


class GateTest(unittest.IsolatedAsyncioTestCase):
    async def dispatch(self, grants, request, tool, **kwargs):
        return await TaskToolGate(grants).dispatch(request, tool, **kwargs)

    async def test_disabled_by_default_never_calls_tool(self):
        tool = FakeTool(receipt())
        out = await self.dispatch((), TaskRequest(ORIGIN, "order_status", "read"), tool)
        self.assertEqual((out.kind, out.code, out.route), ("fallback", "not_granted", "cua-driver"))
        self.assertEqual(tool.calls, [])

    async def test_grant_is_exact_origin_only(self):
        for url in (
            "https://sub.shop.example/",
            "http://shop.example/",
            "https://shop.example:8443/",
            "https://shop.example.evil/",
            "about:blank",
        ):
            tool = FakeTool(receipt())
            out = await self.dispatch([READ], TaskRequest(url, "order_status", "read"), tool)
            self.assertEqual((out.kind, out.code), ("fallback", "not_granted"), url)
            self.assertEqual(tool.calls, [], url)

    async def test_other_task_is_not_granted(self):
        tool = FakeTool(receipt())
        out = await self.dispatch([READ], TaskRequest(ORIGIN, "cancel_order", "read"), tool)
        self.assertEqual(out.code, "not_granted")
        self.assertEqual(tool.calls, [])

    async def test_read_grant_does_not_authorize_write(self):
        tool = FakeTool(receipt())
        out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "write"), tool)
        self.assertEqual((out.kind, out.code), ("fallback", "authority_not_granted"))
        self.assertEqual(tool.calls, [])

    async def test_granted_read_completes_with_route_receipt(self):
        tool = FakeTool(receipt())
        out = await self.dispatch(
            [READ], TaskRequest(ORIGIN + "/orders", "order_status", "read", {"order": "7"}), tool
        )
        self.assertEqual((out.kind, out.code, out.route), ("completed", "ok", "external:pomerado_order_status"))
        self.assertEqual(out.grant, READ)
        self.assertEqual(out.receipt["status"], "ok")
        self.assertEqual(tool.calls, [("pomerado_order_status", {"order": "7"})])

    async def test_redirected_read_falls_back(self):
        tool = FakeTool(receipt(origin="https://login.other.example/"))
        out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), tool)
        self.assertEqual((out.kind, out.code, out.route), ("fallback", "unexpected_origin", "cua-driver"))
        self.assertEqual(len(tool.calls), 1)

    async def test_read_refusals_fall_back_without_retry(self):
        for status in ("site_changed", "ambiguous_target", "invalid_parameters", "auth_required", "stale_procedure"):
            tool = FakeTool(receipt(status=status))
            out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), tool)
            self.assertEqual((out.kind, out.code), ("fallback", status))
            self.assertEqual(len(tool.calls), 1)

    async def test_read_that_reports_effects_needs_reconciliation(self):
        tool = FakeTool(receipt(effects=[{"kind": "form_submit"}]))
        out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), tool)
        self.assertEqual((out.kind, out.code), ("reconcile", "unknown_write_effect"))

    async def test_missing_effect_list_needs_reconciliation(self):
        value = receipt()
        del value["effects"]
        out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), FakeTool(value))
        self.assertEqual((out.kind, out.code), ("reconcile", "unknown_write_effect"))

    async def test_malformed_read_receipts_fall_back(self):
        for value in (None, "ok", receipt(status="done"), receipt(task="other"), receipt(origin="nope")):
            out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), FakeTool(value))
            self.assertEqual((out.kind, out.code), ("fallback", "invalid_receipt"), value)

    async def test_read_timeout_falls_back(self):
        tool = FakeTool(receipt(), delay=1)
        out = await self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), tool, timeout_s=0.01)
        self.assertEqual((out.kind, out.code), ("fallback", "timeout"))
        self.assertEqual(len(tool.calls), 1)

    async def test_write_timeout_is_possibly_committed(self):
        tool = FakeTool(receipt(task="add_note"), delay=1)
        out = await self.dispatch([WRITE], TaskRequest(ORIGIN, "add_note", "write"), tool, timeout_s=0.01)
        self.assertEqual((out.kind, out.code, out.route), ("reconcile", "possibly_committed", "external:pomerado_add_note"))
        self.assertEqual(len(tool.calls), 1)

    async def test_write_error_is_possibly_committed(self):
        tool = FakeTool(error=ConnectionResetError("mcp host went away"))
        out = await self.dispatch([WRITE], TaskRequest(ORIGIN, "add_note", "write"), tool)
        self.assertEqual((out.kind, out.code), ("reconcile", "possibly_committed"))
        self.assertIsInstance(out.error, ConnectionResetError)

    async def test_write_refusals_never_fall_back_blindly(self):
        for value in (
            receipt(task="add_note", status="site_changed"),
            receipt(task="add_note", origin="https://other.example/"),
            receipt(task="add_note", status="mystery"),
            None,
        ):
            tool = FakeTool(value)
            out = await self.dispatch([WRITE], TaskRequest(ORIGIN, "add_note", "write"), tool)
            self.assertEqual(out.kind, "reconcile", value)
            self.assertEqual(len(tool.calls), 1)

    async def test_granted_write_completes(self):
        tool = FakeTool(receipt(task="add_note", effects=[{"kind": "note_created", "id": "n1"}]))
        out = await self.dispatch([READ, WRITE], TaskRequest(ORIGIN, "add_note", "write"), tool)
        self.assertEqual((out.kind, out.code), ("completed", "ok"))
        self.assertEqual(out.receipt["effects"][0]["id"], "n1")

    async def test_cancellation_propagates(self):
        tool = FakeTool(receipt(), delay=1)
        task = asyncio.ensure_future(
            self.dispatch([READ], TaskRequest(ORIGIN, "order_status", "read"), tool)
        )
        await asyncio.sleep(0.01)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task


if __name__ == "__main__":
    unittest.main()

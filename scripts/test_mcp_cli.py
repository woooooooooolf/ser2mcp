"""无串口、无子进程的 MCP 轻量客户端测试。"""
import io
import json
import unittest
from unittest.mock import Mock, patch

from mcp_cli import McpCli, main


class McpCliTest(unittest.TestCase):
    def setUp(self):
        with patch("mcp_cli.subprocess.Popen"):
            self.client = McpCli("unused")

    def send(self, request):
        if "id" in request:
            self.client._receive({
                "id": request["id"],
                "result": {"structuredContent": {"id": request["id"]}},
            })

    def test_immediate_replies_and_notification(self):
        self.client._send = Mock(side_effect=self.send)
        self.assertEqual(self.client.initialize()["id"], 1)
        self.assertEqual(
            self.client._send.call_args.args[0]["method"], "notifications/initialized"
        )
        for request_id in range(2, 12):
            result = self.client.call("uart_available", {}, timeout=0.01)
            self.assertEqual(result, {"ok": True, "result": {"id": request_id}})
        self.assertFalse(self.client.pending)

    def test_timeout_discards_late_reply(self):
        self.client._send = Mock()
        with self.assertRaises(TimeoutError):
            self.client.call("uart_read", {}, timeout=0)
        self.assertFalse(self.client.pending)
        self.client._receive({"id": 1, "result": {"late": True}})
        self.client._send = self.send
        self.assertEqual(self.client.call("uart_read", {})["result"], {"id": 2})

    def test_send_failure_removes_pending(self):
        self.client._send = Mock(side_effect=BrokenPipeError)
        with self.assertRaises(BrokenPipeError):
            self.client.initialize()
        self.assertFalse(self.client.pending)

    @patch("mcp_cli.sys.argv", ["mcp_cli.py", "missing", "[]"])
    @patch("mcp_cli.sys.stdout")
    @patch("mcp_cli.subprocess.Popen", side_effect=FileNotFoundError("missing"))
    def test_launch_failure_returns_json(self, _popen, output):
        with self.assertRaises(SystemExit) as failure:
            main()
        self.assertEqual(failure.exception.code, 1)
        msg = json.loads(output.write.call_args_list[0].args[0])
        self.assertEqual(msg, {"tool": "initialize", "ok": False, "error": "missing"})

    def test_initialize_error_suppresses_notification(self):
        self.client._send = Mock(side_effect=lambda req: self.client._receive(
            {"id": req["id"], "error": {"code": -32602, "message": "rejected"}}
        ))
        with self.assertRaisesRegex(RuntimeError, "rejected"):
            self.client.initialize()
        self.client._send.assert_called_once()
        self.assertFalse(self.client.pending)

    def test_eof_releases_waiter_and_prevents_subsequent_writes(self):
        self.client.proc.stdout = io.StringIO("")
        self.client._send = Mock(side_effect=lambda _: self.client._reader())
        with self.assertRaises(ConnectionError):
            self.client.call("uart_available", {}, timeout=0.01)
        with self.assertRaises(ConnectionError):
            self.client.call("uart_write", {}, timeout=0.01)
        self.client._send.assert_called_once()
        self.assertFalse(self.client.pending)

    def test_server_request_cannot_complete_a_client_request(self):
        def send(request):
            self.client._receive({"id": request["id"], "method": "ping"})
            self.client._receive({"id": True, "result": {"unexpected": True}})
            self.send(request)

        self.client._send = send
        result = self.client.call("uart_available", {}, timeout=0.01)
        self.assertEqual(result, {"ok": True, "result": {"id": 1}})

    def test_rpc_error_and_malformed_result(self):
        for message in ({"error": {"code": -32602}}, {"result": None}):
            self.client._send = lambda req: self.client._receive(
                {"id": req["id"], **message}
            )
            result = self.client.call("uart_available", {}, timeout=0.01)
            self.assertFalse(result["ok"])
            self.assertTrue(result["error"])
            self.assertFalse(self.client.pending)

    def test_reply_before_eof_survives(self):
        response = {"id": 1, "result": {"isError": True, "structuredContent": {"error": "busy"}}}
        self.client.proc.stdout = io.StringIO(
            "invalid JSON\n" + json.dumps({"method": "log"}) + "\n"
            + json.dumps(response) + "\n"
        )
        self.client._send = lambda _: self.client._reader()
        self.assertEqual(
            self.client.call("uart_open", {}, timeout=0.01),
            {"ok": False, "error": {"error": "busy"}},
        )
        self.assertFalse(self.client.pending)


if __name__ == "__main__":
    unittest.main()

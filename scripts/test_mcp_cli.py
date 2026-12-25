"""无串口、无子进程的 MCP 轻量客户端测试。"""
import io
import json
import unittest
from unittest.mock import Mock, call, patch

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
        self.assertEqual(self.client._send.call_args.args[0], {
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 1, "reason": "client timeout"},
        })
        self.client._receive({"id": 1, "result": {"late": True}})
        self.client._send = self.send
        self.assertEqual(self.client.call("uart_read", {})["result"], {"id": 2})

    def test_initialize_timeout_never_sends_cancellation(self):
        self.client._send = Mock()
        with self.assertRaises(TimeoutError):
            self.client._request("initialize", {}, timeout=0)
        self.client._send.assert_called_once()
        self.assertFalse(self.client.pending)

    def test_broken_pipe_during_cancellation_preserves_timeout(self):
        self.client._send = Mock(side_effect=[None, BrokenPipeError()])
        with self.assertRaisesRegex(TimeoutError, "执行结果未知"):
            self.client.call("uart_exchange", {}, timeout=0)
        self.assertFalse(self.client.pending)

    @patch("mcp_cli.sys.argv", ["mcp_cli.py", "mock",
        '[{"tool":"uart_expect"}, {"tool":"uart_write"}]'])
    @patch("mcp_cli.sys.stdout")
    @patch("mcp_cli.threading.Thread")
    @patch("mcp_cli.McpCli")
    def test_client_timeout_stops_later_actions(self, make_client, _thread, _output):
        client = make_client.return_value
        client.initialize.return_value = {"result": {}}
        client.call.side_effect = TimeoutError("outcome unknown")
        with self.assertRaises(SystemExit) as failure:
            main()
        self.assertEqual(failure.exception.code, 1)
        client.call.assert_called_once()
        client.close.assert_called_once()

    def run_sequence(self, action, replies, exit_code=0):
        client = Mock()
        client.initialize.return_value = {"result": {}}
        client.call.side_effect = replies
        output = Mock()
        actions = [action, {"tool": "uart_close", "args": {"port": "COM3"}}]
        with patch("mcp_cli.sys.argv", ["cli", "mock", json.dumps(actions)]), \
                patch("mcp_cli.sys.stdout", output), patch("mcp_cli.threading.Thread"), \
                patch("mcp_cli.McpCli", return_value=client):
            if exit_code:
                with self.assertRaises(SystemExit) as failure:
                    main()
                self.assertEqual(failure.exception.code, exit_code)
            else:
                main()
        client.close.assert_called_once()
        lines = [json.loads(c.args[0]) for c in output.write.call_args_list if c.args[0].strip()]
        return client.call.call_args_list, lines[1:]  # 省略 initialize

    @staticmethod
    def page(offset, count, sid="A", total=5):
        return {"ok": True, "result": {
            "offset": offset, "bytes": count, "data": "FF " * count,
            "snapshot": {"id": sid, "total_bytes": total, "next_offset": total,
                         "remaining_bytes": 0},
            "pending": True,
        }}

    def test_follow_uses_only_snapshot_and_raw_offsets(self):
        options = {"port": "COM3", "read_mode": "text-escaped", "limit_bytes": 2}
        for tool in ("uart_read", "uart_exchange", "uart_expect", "uart_expect_send"):
            with self.subTest(tool=tool):
                args = dict(options, timeout_ms=55, max_bytes=100)
                if tool != "uart_read":
                    args["data" if tool != "uart_expect_send" else "reply"] = "once"
                action = {"tool": tool, "args": args, "follow_pages": True, "timeout": 7}
                replies = [self.page(0, 2), self.page(2, 2), self.page(4, 1),
                           {"ok": True, "result": {}}]
                calls, lines = self.run_sequence(action, replies)
                self.assertEqual(calls, [
                    call(tool, args, timeout=7),
                    call("uart_read", dict(options, snapshot_id="A", offset=2), timeout=7),
                    call("uart_read", dict(options, snapshot_id="A", offset=4), timeout=7),
                    call("uart_close", {"port": "COM3"}, timeout=120),
                ])
                self.assertEqual([row["tool"] for row in lines],
                                 [tool, "uart_read", "uart_read", "uart_close"])
                self.assertEqual([row["result"] for row in lines], [r["result"] for r in replies])

    def test_follow_from_replayed_page(self):
        action = {"tool": "uart_read", "args": {"port": "COM3", "snapshot_id": "A", "offset": 1},
                  "follow_pages": True}
        calls, _ = self.run_sequence(action, [self.page(1, 2), self.page(3, 2), {"ok": True}])
        self.assertEqual(calls[1], call("uart_read", {"port": "COM3", "snapshot_id": "A",
                                                       "offset": 3}, timeout=120))

    def test_read_resumes_previous_capture_and_stops_on_initial_error(self):
        act = {"tool": "uart_read", "args": {"port": "COM3"}, "follow_pages": True}
        for reason in ("page", "device_error"):
            resumed = self.page(2, 1)
            resumed["result"]["reason"] = reason
            calls, _ = self.run_sequence(act, [resumed, self.page(3, 2), {"ok": True}])
            self.assertEqual(calls[1].args[1]["offset"], 3)
        for bad in (self.page(2, 1), {"ok": False, "error": "busy"}):
            calls, lines = self.run_sequence(act, [bad], exit_code=1)
            self.assertEqual(len(calls), 1)
            self.assertFalse(lines[0]["ok"])

    def test_no_implicit_follow_or_live_read(self):
        for act, reply in (
            ({"tool": "uart_read"}, self.page(0, 1)),
            ({"tool": "uart_available", "follow_pages": True}, {"ok": True, "result": {}}),
            ({"tool": "uart_expect", "follow_pages": True},
             {"ok": True, "result": {"bytes": 0, "snapshot": None, "offset": 0, "pending": True}}),
        ):
            calls, _ = self.run_sequence(act, [reply, {"ok": True}])
            self.assertEqual([c.args[0] for c in calls], [act["tool"], "uart_close"])

    def test_bad_continuation_stops_sequence(self):
        action = {"tool": "uart_exchange", "args": {"port": "COM3"}, "follow_pages": True}
        for bad in (self.page(2, 1, sid="B"), self.page(3, 1), self.page(2, 0),
                    self.page(2, 4), self.page(2, 1, total=6), self.page(2, True),
                    {"ok": True, "result": {"snapshot": None, "bytes": 0, "offset": 0}},
                    {"ok": False, "error": "expired"}, TimeoutError("timeout")):
            with self.subTest(reply=bad):
                calls, lines = self.run_sequence(action, [self.page(0, 2), bad], exit_code=1)
                self.assertEqual([c.args[0] for c in calls], ["uart_exchange", "uart_read"])
                self.assertEqual(len(lines), 2)
                self.assertFalse(lines[-1]["ok"])
                self.assertTrue(lines[-1]["error"])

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

"""无串口、无子进程的 MCP 轻量客户端测试。"""
import io
import json
import unittest
from unittest.mock import Mock, call, patch

from mcp_cli import McpCli, main, parse_plan, validate_actions


def output_schema():
    names = ["code", "stage", "message", "field", "written", "consumed_bytes",
             "chunks", "snapshot", "device_error"]
    fields = {name: {} for name in names}
    fields["device_error"] = {"type": ["string", "null"]}
    return {"title": "Ser2McpResponseV1", "properties": {"error": {"$ref": "#/$defs/IoError"}},
            "$defs": {"IoError": {"properties": fields, "required": names}}}


class McpCliTest(unittest.TestCase):
    def setUp(self):
        with patch("mcp_cli.subprocess.Popen"):
            self.client = McpCli("unused")

    def send(self, request):
        if "id" in request:
            self.client._receive({
                "id": request["id"],
                "result": {"isError": False, "structuredContent": {
                    "ok": True, "result": {"id": request["id"]},
                }},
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
        client.check_contract.side_effect = validate_actions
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
                if tool in ("uart_expect", "uart_expect_send"):
                    replies[0]["result"]["matched"] = True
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
             {"ok": True, "result": {"matched": True, "bytes": 0, "snapshot": None, "offset": 0, "pending": True}}),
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

    def test_contract_checked_before_first_write(self):
        actions = [{"tool": "uart_write"}, {"tool": "uart_exchange", "follow_pages": True}]
        self.client._request = Mock()
        tools = [{"name": name, "outputSchema": output_schema()}
                 for name in ("uart_write", "uart_exchange", "uart_read")]
        self.client._request.return_value = {"result": {"tools": tools}}
        self.client.check_contract(actions)
        self.client._request.assert_called_once_with("tools/list", {}, timeout=15)
        for reply in ({"error": {"code": -32601}}, {"result": {"tools": tools[:2]}},
                      {"result": {"tools": [{"name": "uart_write"}]}}):
            self.client._request.return_value = reply
            with self.assertRaisesRegex(RuntimeError, "tools/list"):
                self.client.check_contract(actions)

    @patch("mcp_cli.sys.argv", ["cli", "mock", '[{"tool":"uart_write"}]'])
    @patch("mcp_cli.sys.stdout")
    @patch("mcp_cli.threading.Thread")
    def test_old_service_stops_before_call(self, _thread, output):
        self.client._send = Mock(side_effect=lambda req: self.client._receive({
            "id": req["id"], "result": {"tools": [{"name": "uart_write"}]}
        }) if "id" in req else None)
        with patch("mcp_cli.McpCli", return_value=self.client), self.assertRaises(SystemExit) as failure:
            main()
        self.assertEqual(failure.exception.code, 1)
        self.assertEqual([c.args[0]["method"] for c in self.client._send.call_args_list],
                         ["initialize", "notifications/initialized", "tools/list"])
        self.assertIn("Ser2McpResponseV1", json.loads(output.write.call_args_list[0].args[0])["error"])

    def test_same_title_with_old_or_incomplete_errors_stops_before_any_action(self):
        actions = [{"tool": "uart_write"}, {"tool": "uart_exchange", "follow_pages": True}]
        for alter in (lambda e: e["required"].remove("device_error"),
                      lambda e: e["properties"].pop("device_error"),
                      lambda e: e["properties"].pop("chunks"),
                      lambda e: e["properties"]["device_error"].update(type="string"),
                      lambda e: e.update(required=[{}])):
            tools = [{"name": name, "outputSchema": output_schema()}
                     for name in ("uart_write", "uart_exchange", "uart_read")]
            alter(tools[-1]["outputSchema"]["$defs"]["IoError"])
            self.client._request = Mock(return_value={"result": {"tools": tools}})
            with self.assertRaisesRegex(RuntimeError, "device_error.*uart_read"):
                self.client.check_contract(actions)
            self.client._request.assert_called_once_with("tools/list", {}, timeout=15)

    def test_preflight_rejects_malformed_sequence(self):
        self.client._request = Mock()
        for actions in ({}, [{"tool": "uart_write"}, {"tool": []}], [{}]):
            with self.assertRaisesRegex(RuntimeError, "动作序列"):
                self.client.check_contract(actions)
        self.client._request.assert_not_called()

    def test_inconsistent_tool_results_fail_closed(self):
        for result in (
            {"isError": True, "structuredContent": {"ok": True, "result": {}}},
            {"isError": False, "structuredContent": {"ok": False, "error": {}}},
            {"isError": False, "structuredContent": {"ok": True, "result": {}, "error": {}}},
            {"isError": False, "structuredContent": {"ok": True, "result": None}},
            {"isError": False, "structuredContent": {"ok": 1, "result": {}}},
            {"isError": False, "structuredContent": {"ports": []}},
            {"structuredContent": {"ok": True, "result": {}}},
        ):
            with self.subTest(result=result):
                self.client._request = Mock(return_value={"result": result})
                reply = self.client.call("uart_read", {})
                self.assertFalse(reply["ok"])
                self.assertTrue(reply["error"])

    def test_nonpaged_errors_and_unmatched_expect_stop_the_sequence(self):
        act = {"tool": "uart_expect"}
        for error in ({"code": -32602}, {"code": "invalid_argument", "field": "port"}):
            calls, lines = self.run_sequence(act, [{"ok": False, "error": error}], exit_code=1)
            self.assertEqual(len(calls), 1)
            self.assertEqual(lines, [{"tool": "uart_expect", "ok": False, "error": error}])
        for reason in ("timeout", "device_error"):
            result = {"matched": False, "reason": reason}
            calls, lines = self.run_sequence(act, [{"ok": True, "result": result}], exit_code=1)
            self.assertEqual(len(calls), 1)
            self.assertEqual(lines[0]["error"]["code"], "require_failed")
            self.assertEqual(lines[0]["error"]["result"], result)

    def test_noncompleted_file_preserves_progress_and_stops(self):
        for reason in ("duration_limit", "device_error", "cancelled"):
            result = {"reason": reason, "raw_bytes": 20, "sent_bytes": 8, "chunks": 2}
            act = {"tool": "uart_send_file", "require": {"chunks": 2}}
            calls, rows = self.run_sequence(act, [{"ok": True, "result": result}], exit_code=1)
            self.assertEqual(len(calls), 1)
            self.assertFalse(rows[0]["ok"])
            self.assertEqual(rows[0]["error"]["result"], result)
            self.assertEqual(rows[0]["error"]["expected"], "completed")
            act["require"]["reason"] = reason
            calls, _ = self.run_sequence(act, [{"ok": True, "result": result}, {"ok": True}])
            self.assertEqual(len(calls), 2)

    def test_explicit_match_or_reason_can_expect_a_miss(self):
        result = {"matched": False, "reason": "timeout", "written": 5}
        args = {"port": "COM3", "pattern": "41"}
        for required in ({"matched": False}, {"reason": "timeout", "written": 5}):
            action = {"tool": "uart_expect", "args": args, "require": required}
            calls, _ = self.run_sequence(action, [{"ok": True, "result": result}, {"ok": True}])
            self.assertEqual(calls[0], call("uart_expect", args, timeout=120))
        act = {"tool": "uart_expect_send", "require": {"written": 5}}
        calls, rows = self.run_sequence(act, [{"ok": True, "result": result}], exit_code=1)
        self.assertEqual(len(calls), 1)
        self.assertEqual(rows[0]["error"]["field"], "matched")

    def test_missing_fields_differ_from_null_and_bool_differs_from_integer(self):
        for tool, conditions, actual, failed in (
            ("uart_open", {"read_error": None}, {}, "read_error"),
            ("uart_open", {"input_discarded": True}, {"input_discarded": 1}, "input_discarded"),
            ("uart_write", {"written": 0}, {"written": False}, "written"),
            ("uart_expect", {"overflow_delta": 0}, {"matched": True, "overflow_delta": 2}, "overflow_delta"),
        ):
            with self.subTest(tool=tool, conditions=conditions):
                act = {"tool": tool, "require": conditions}
                calls, rows = self.run_sequence(act, [{"ok": True, "result": actual}], exit_code=1)
                self.assertEqual(len(calls), 1)
                self.assertEqual(rows[0]["error"]["field"], failed)
                self.assertEqual(rows[0]["error"]["result"], actual)
        self.run_sequence({"tool": "uart_open", "require": {"input_discarded": True, "read_error": None}},
                          [{"ok": True, "result": {"input_discarded": True, "read_error": None}}, {"ok": True}])

    def test_plain_read_allows_timeout_and_device_error(self):
        for reason in ("timeout", "device_error"):
            result = {"reason": reason, "read_error": None if reason == "timeout" else "disconnected"}
            calls, rows = self.run_sequence({"tool": "uart_read"}, [{"ok": True, "result": result}, {"ok": True}])
            self.assertEqual(len(calls), 2)
            self.assertEqual(rows[0]["result"], result)

    def test_require_only_checks_the_original_page_before_any_followup(self):
        first = self.page(0, 2)
        first["result"].update(matched=True, written=3, overflow_delta=0)
        act = {"tool": "uart_expect_send", "args": {"port": "COM3"}, "follow_pages": True,
               "require": {"written": 3, "overflow_delta": 0}}
        calls, rows = self.run_sequence(act, [first, self.page(2, 3), {"ok": True}])
        self.assertEqual([c.args[0] for c in calls], ["uart_expect_send", "uart_read", "uart_close"])
        self.assertEqual(rows[1]["result"]["bytes"], 3)
        first["result"]["overflow_delta"] = 1
        calls, rows = self.run_sequence(act, [first], exit_code=1)
        self.assertEqual(len(calls), 1)
        self.assertEqual(rows[0]["error"]["result"], first["result"])

    def test_invalid_later_controls_are_rejected_before_the_first_write(self):
        for later in (
            {"require": {}}, {"require": None}, {"require": []}, {"require": {"typo": 0}},
            {"require": {"matched": 1}}, {"require": {"matched": None}}, {"require": {"written": False}},
            {"require": {"written": -1}}, {"require": {"written": 0.0}}, {"require": {"reason": "typo"}},
            {"require": {"matched": True, "reason": "timeout"}}, {"requires": {"matched": True}},
            {"require": {"mode": "base64"}}, {"require": {"newline": "LF"}},
            {"timeout": "1"}, {"timeout": True}, {"timeout": float("nan")}, {"timeout": 0},
            {"timeout": float("inf")}, {"timeout": -1}, {"timeout": 2**128},
            {"follow_pages": "false"}, {"args": []},
        ):
            with self.subTest(later=later):
                plan = [{"tool": "uart_write", "args": {"port": "mock", "data": "41"}},
                        {"tool": "uart_expect", **later}]
                self.client.initialize = Mock(return_value={"result": {}})
                self.client._request = Mock(return_value={"result": {"tools": self.sample_schemas()}})
                self.client.call = Mock()
                with patch("mcp_cli.sys.argv", ["cli", "mock", json.dumps(plan)]), \
                        patch("mcp_cli.sys.stdout"), patch("mcp_cli.threading.Thread"), \
                        patch("mcp_cli.McpCli", return_value=self.client), self.assertRaises(SystemExit) as fail:
                    main()
                self.assertEqual(fail.exception.code, 1)
                self.client.call.assert_not_called()
                for request in self.client._request.call_args_list:
                    self.assertEqual(request.args[0], "tools/list")

    @staticmethod
    def sample_schemas():
        fields = {"matched": {"type": "boolean"}, "written": {"type": "integer", "minimum": 0},
                  "read_error": {"type": ["string", "null"]}, "reason": {"$ref": "#/$defs/Reason"},
                  "mode": {"type": "string", "enum": ["text", "hex"]},
                  "newline": {"type": "string", "enum": ["none", "crlf", "lf"]},
                  "extra": {"type": "integer", "minimum": 2, "maximum": 5},
                  "label": {"type": "string", "maxLength": 3}, "snapshot": {"type": "object"}}
        schema = output_schema()
        schema["properties"]["result"] = {"$ref": "#/$defs/Result"}
        schema["$defs"].update({"Result": {"properties": fields},
                                "Reason": {"enum": ["matched", "timeout", "device_error"], "type": "string"}})
        return [{"name": "uart_expect", "outputSchema": schema},
                {"name": "uart_write", "outputSchema": output_schema()}]

    def test_condition_preflight_uses_the_announced_schema(self):
        tools = self.sample_schemas()
        self.client._request = Mock(return_value={"result": {"tools": tools}})
        def preflight(**require):
            self.client.check_contract([{"tool": "uart_expect", "require": require}])
        preflight(extra=2, label="测试", read_error=None, reason="matched")
        with self.assertRaisesRegex(RuntimeError, "不会返回 page"):
            self.client.check_contract([{"tool": "uart_exchange", "require": {"reason": "page"}}])
        for bad in ({"extra": 1}, {"extra": 6}, {"label": "test"}, {"snapshot": None},
                    {"matched": False, "reason": "matched"}, {"extra": True}):
            with self.assertRaises(RuntimeError):
                preflight(**bad)
        schema = tools[0]["outputSchema"]
        schema["$defs"]["Result"]["properties"]["snapshot"] = {
            "anyOf": [{"$ref": "#/$defs/SnapshotInfo"}, {"type": "null"}]}
        preflight(snapshot=None)
        with self.assertRaises(RuntimeError):
            preflight(snapshot={"id": "A"})
        for ref in ("#/$defs/missing", "other.json", "#/$defs/Result"):
            schema["$defs"]["Result"]["properties"]["reason"] = {"$ref": ref}
            with self.assertRaises(RuntimeError):
                preflight(reason="timeout")

    def test_ambiguous_or_nonfinite_json_never_starts_a_server(self):
        for entry in (
            '{"tool":"uart_expect","require":{"matched":true},"require":{"reason":"timeout"}}',
            '{"tool":"uart_expect","require":{"matched":true,"match\\u0065d":false}}',
            '{"tool":"uart_write","args":{"data":"YES","data":"NO"}}',
            '{"tool":"uart_open","tool":"uart_close"}',
            '{"tool":"uart_open","args":{"baudrate":1e999}}',
            '{"tool":"uart_read","timeout":NaN}',
        ):
            source = '[{"tool":"uart_write","args":{"port":"mock","data":"41"}},' + entry + ']'
            with self.subTest(entry=entry), patch("mcp_cli.sys.argv", ["cli", "mock", source]), \
                    patch("mcp_cli.sys.stdout") as output, patch("mcp_cli.McpCli") as make_client, \
                    self.assertRaises(SystemExit) as failure:
                main()
            self.assertEqual(failure.exception.code, 1)
            make_client.assert_not_called()
            self.assertFalse(json.loads(output.write.call_args_list[0].args[0])["ok"])

    def test_plan_preserves_exact_integer_arguments_without_float_rounding(self):
        def plan(literal):
            return parse_plan('[{"tool":"uart_send_file","args":{"max_duration_ms":'
                              + literal + '},"timeout":0.25}]')[0]
        for literal, expected in (("1e2", 100), ("1.0", 1), ("-0.0", 0),
                                  ("-0.00e9999999999999999999999", 0),
                                  ("9007199254740993.0", 2**53 + 1),
                                  ("18446744073709551615.0", 2**64 - 1)):
            action = plan(literal)
            self.assertEqual(action["timeout"], 0.25)
            self.assertEqual(action["args"]["max_duration_ms"], expected)
            self.assertIs(type(action["args"]["max_duration_ms"]), int)
        for literal in ("-1", "18446744073709551616", "1.00000000000000001", "1e-10000", "-1.0", "1e20000",
                        "18446744073709551616.0", '{"nested":1.0}'):
            with self.assertRaises(ValueError):
                plan(literal)

    def test_invalid_decimal_or_integer_is_rejected_before_earlier_actions(self):
        prefix = '[{"tool":"uart_write","args":{"port":"mock","data":"41"}},'
        suffix = '{"tool":"uart_send_file","args":{"max_duration_ms":'
        for literal in ("-1", "-1.0", "18446744073709551616", "18446744073709551616.0",
                        "1.00000000000000001"):
            plan = prefix + suffix + literal + '}}]'
            with self.subTest(literal=literal), patch("mcp_cli.sys.argv", ["cli", "mock", plan]), \
                    patch("mcp_cli.sys.stdout"), patch("mcp_cli.McpCli") as launch, \
                    self.assertRaises(SystemExit) as error:
                main()
            self.assertEqual(error.exception.code, 1)
            launch.assert_not_called()
        self.assertIs(parse_plan('[{"args":{"ignore_ansi":true}}]')[0]["args"]["ignore_ansi"], True)

    def test_reply_before_eof_survives(self):
        error = {"code": "port_busy", "stage": "open", "message": "busy", "field": "port",
                 "written": 0, "consumed_bytes": 0, "chunks": None, "snapshot": None, "device_error": None}
        response = {"id": 1, "result": {
            "isError": True, "structuredContent": {"ok": False, "error": error},
        }}
        self.client.proc.stdout = io.StringIO(
            "invalid JSON\n" + json.dumps({"method": "log"}) + "\n"
            + json.dumps(response) + "\n"
        )
        self.client._send = lambda _: self.client._reader()
        self.assertEqual(
            self.client.call("uart_open", {}, timeout=0.01),
            {"ok": False, "error": error},
        )
        self.assertFalse(self.client.pending)


if __name__ == "__main__":
    unittest.main()

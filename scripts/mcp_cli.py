#!/usr/bin/env python3
"""mcp_cli.py — 轻量 MCP stdio 客户端：对 ser2mcp 执行一串工具调用并打印 JSON 结果。

用途：命令行/脚本化验证（如板端实测、回环测试），替代每次手动拼 JSON-RPC。

用法:
  python mcp_cli.py <ser2mcp 二进制> '<动作序列 JSON>'

动作序列是 JSON 数组，每项 {"tool": "...", "args": {...}}：
  [
    {"tool": "uart_open",     "args": {"port": "COM27", "baudrate": 115200}},
    {"tool": "uart_exchange", "follow_pages": true, "args": {"port": "COM27", "data": "ls /", "mode": "text",
                                       "newline": "crlf", "read_mode": "text-escaped"}},
    {"tool": "uart_close",    "args": {"port": "COM27"}}
  ]

每个动作的完整 JSON 响应打印一行（{tool, ok, result|error}）。
uart_read、uart_exchange、uart_expect、uart_expect_send 可在动作顶层设 follow_pages=true。
默认只输出一次；开启后在同一进程中读到当前快照末尾，每页各一行，首行标原工具，
续页标 uart_read，沿用 read_mode、limit_bytes。按原始字节 offset + bytes 推进，
重读旧页也从该页末尾接续。不会追读实时数据。分页异常时保留本页结果供排查。
进程在整个动作序列内保持（串口状态不丢失）。
动作的 timeout 以秒计，原调用与每次续页分别计时，默认每次 120 秒。客户端等待超时时请求取消并终止序列，已提交的写入仍可能执行。
初始化后先检查 tools/list 的输出契约及必填的可空 error.device_error。旧版服务、协议或工具错误、分页异常和客户端超时均中止后续动作并退出 1。
两个 expect 默认要求 matched=true，send_file 默认要求 reason=completed。普通读取允许超时和断线排尾。
JSON 对象不允许重复键。args 的数字先按无符号 64 位整数精确检查，字段范围由服务逐项校验。
动作顶层 require 可对首个 result 的标量字段作严格相等断言，例如 {"matched":true,"read_error":null,"overflow_delta":0}。
显式 matched 或相应 reason 可覆盖默认预期，额外条件必须同时满足。失败时以 error.result 保留完整业务结果并停止。
follow_pages 的后续页只检查分页连续性，不再套用原动作条件。
"""
import json
from decimal import Decimal, InvalidOperation
import subprocess
import sys
import threading
from concurrent.futures import Future, TimeoutError as FutureTimeout


class McpCli:
    def __init__(self, binary: str):
        self.proc = subprocess.Popen(
            [binary],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            bufsize=1,  # 行缓冲
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        self.next_id = 1
        self.pending = {}  # request id -> Future
        self._lock = threading.Lock()
        self._disconnected = False

    def _send(self, obj: dict) -> None:
        line = json.dumps(obj, ensure_ascii=False)
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def _receive(self, msg: dict) -> None:
        # 服务端主动请求和客户端请求的 ID 可以相同。
        if not isinstance(msg, dict) or "method" in msg or type(msg.get("id")) is not int:
            return
        with self._lock:
            reply = self.pending.get(msg["id"])
            if reply is not None and not reply.done():
                reply.set_result(msg)

    def _reader(self):
        try:
            for line in self.proc.stdout:
                try:
                    self._receive(json.loads(line))
                except json.JSONDecodeError:
                    continue
        finally:
            with self._lock:
                self._disconnected = True
                for reply in self.pending.values():
                    if not reply.done():
                        reply.set_exception(ConnectionError("MCP 进程已断开"))

    def _request(self, method: str, params: dict, timeout: float) -> dict:
        # 写入 stdin 之前就登记请求，否则读线程可能先收到响应。
        reply = Future()
        with self._lock:
            if self._disconnected:
                raise ConnectionError("MCP 进程已断开")
            rid = self.next_id
            self.next_id += 1
            self.pending[rid] = reply
        try:
            self._send({
                "jsonrpc": "2.0", "id": rid, "method": method, "params": params,
            })
            try:
                return reply.result(timeout=timeout)
            except FutureTimeout:
                label = params.get("name", method)
                if method == "tools/call" and not reply.done():
                    # 等待超时与服务端停止执行是两件事。通知只针对本次调用，绝不取消 initialize。
                    try:
                        self._send({
                            "jsonrpc": "2.0",
                            "method": "notifications/cancelled",
                            "params": {"requestId": rid, "reason": "client timeout"},
                        })
                    except OSError:
                        pass  # 连接可能已关闭，保留最初的超时原因。
                raise TimeoutError(f"{label} 调用超时（{timeout}s），执行结果未知") from None
        finally:
            with self._lock:
                self.pending.pop(rid)

    def initialize(self) -> dict:
        msg = self._request("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "mcp-cli", "version": "0.1.0"},
        }, timeout=15)
        if "error" in msg or not isinstance(msg.get("result"), dict):
            raise RuntimeError(f"initialize 失败，{msg.get('error', msg)}")
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})
        return msg

    def check_contract(self, actions: list) -> None:
        validate_actions(actions)
        required = {action["tool"] for action in actions}
        if any(follows_pages(action) for action in actions):
            required.add("uart_read")
        reply = self._request("tools/list", {}, timeout=15)
        result = reply.get("result")
        if "error" in reply or not isinstance(result, dict) or not isinstance(result.get("tools"), list):
            raise RuntimeError(f"tools/list 失败，{reply.get('error', reply)}")
        schemas = {}
        for tool in result["tools"]:
            if not isinstance(tool, dict) or not isinstance(tool.get("name"), str):
                raise RuntimeError("tools/list 返回无效工具")
            schema = tool.get("outputSchema")
            if current_contract(schema):
                required.discard(tool["name"])
                schemas[tool["name"]] = schema
        if required:
            raise RuntimeError(
                "tools/list 缺少工具或 Ser2McpResponseV1 错误字段不匹配（含可空的 device_error），请核对工具名和配套构建："
                + ", ".join(sorted(required))
            )
        for index, act in enumerate(actions, 1):
            validate_conditions(act, schemas[act["tool"]], index)

    def call(self, tool: str, args: dict, timeout: float = 120.0) -> dict:
        msg = self._request("tools/call", {"name": tool, "arguments": args}, timeout)
        if "error" in msg:
            return {"ok": False, "error": msg["error"]}
        res = msg.get("result")
        if not isinstance(res, dict):
            return {"ok": False, "error": "MCP 响应缺少有效的工具结果"}
        body = res.get("structuredContent")
        if not isinstance(body, dict) or type(body.get("ok")) is not bool:
            return {"ok": False, "error": "MCP 工具缺少有效的 structuredContent.ok"}
        ok = body["ok"]
        if type(res.get("isError")) is not bool or res["isError"] == ok:
            return {"ok": False, "error": "MCP isError 缺失或与 ok 冲突"}
        key = "result" if ok else "error"
        payload = body.get(key)
        if not isinstance(payload, dict) or ("error" if ok else "result") in body:
            return {"ok": False, "error": "MCP 工具结果与 ok 不符"}
        return {"ok": ok, key: payload}

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()


def report_failure(tool: str, error: Exception) -> None:
    print(json.dumps({"tool": tool, "ok": False, "error": str(error)}, ensure_ascii=False))


RECEIVE_TOOLS = {"uart_read", "uart_exchange", "uart_expect", "uart_expect_send"}


# 这些是顺序执行时的默认停止条件，工具返回的 ok 只表示得到了业务结果。
def conditions(act: dict) -> dict:
    tool = act["tool"]
    required = dict(act.get("require", {}))
    if tool in ("uart_expect", "uart_expect_send"):
        required.setdefault("matched", required.get("reason", "matched") == "matched")
    elif tool == "uart_send_file":
        required.setdefault("reason", "completed")
    return required


def validate_actions(actions: list) -> None:
    if not isinstance(actions, list):
        raise RuntimeError("动作序列必须是数组")
    for index, act in enumerate(actions):
        label = f"动作序列第 {index + 1} 项"
        if not isinstance(act, dict) or not isinstance(act.get("tool"), str) or not act["tool"].strip():
            raise RuntimeError(f"{label} 缺少有效 tool")
        extra = act.keys() - {"tool", "args", "timeout", "follow_pages", "require"}
        if extra:
            raise RuntimeError(f"{label} 包含未知动作字段 {sorted(extra)}")
        if not isinstance(act.get("args", {}), dict):
            raise RuntimeError(f"{label} 的 args 必须是对象")
        timeout = act.get("timeout", 120)
        if type(timeout) not in (int, float) or not 0 < timeout <= threading.TIMEOUT_MAX:
            raise RuntimeError(f"{label} 的 timeout 必须是可等待的有限正数（秒）")
        if type(act.get("follow_pages", False)) is not bool:
            raise RuntimeError(f"{label} 的 follow_pages 必须是布尔值")
        if "require" not in act:
            continue
        required = act["require"]
        if not isinstance(required, dict) or not required:
            raise RuntimeError(f"{label} 的 require 必须是非空对象")
        tool = act["tool"]
        if any(type(value) not in (bool, int, str, type(None)) for value in required.values()):
            raise RuntimeError(f"{label} 的 require 仅支持字符串、整数、布尔值或 null")
        # exchange 共用 Read 的字段定义，但它写入前会检查快照，只能产生一次新捕获。
        if tool == "uart_exchange" and required.get("reason") == "page":
            raise RuntimeError(f"{label} 的 uart_exchange 不会返回 page，续页请使用 uart_read")
        if (tool in ("uart_expect", "uart_expect_send") and "matched" in required
                and "reason" in required and required["matched"] != (required["reason"] == "matched")):
            raise RuntimeError(f"{label} 的 require.matched 与 require.reason 冲突")


def definition(root: dict, node: dict) -> dict:
    """仅解析服务在本工具 outputSchema 内发布的直接引用，不访问外部定义。"""
    if not isinstance(node, dict):
        raise ValueError("缺少字段定义")
    if "$ref" in node:
        ref = node["$ref"]
        prefix = "#/$defs/"
        if not isinstance(ref, str) or not ref.startswith(prefix):
            raise ValueError("只支持工具内的 $defs 引用")
        node = root["$defs"][ref[len(prefix):]]
        if not isinstance(node, dict) or "$ref" in node:
            raise ValueError("无效的字段定义")
    return node


ERROR_FIELDS = {"code", "stage", "message", "field", "written", "consumed_bytes",
                "chunks", "snapshot", "device_error"}


def current_contract(schema) -> bool:
    """早期开发版共用相同 title，仍须在执行动作前确认完整的错误字段。"""
    if not isinstance(schema, dict) or schema.get("title") != "Ser2McpResponseV1":
        return False
    try:
        error = definition(schema, schema["properties"]["error"])
        fields = error["properties"]
        required = error["required"]
        if not isinstance(fields, dict) or not isinstance(required, list):
            return False
        types = fields["device_error"]["type"]
        return (ERROR_FIELDS.issubset(required)
                and all(isinstance(fields.get(name), dict) for name in ERROR_FIELDS)
                and types in (["string", "null"], ["null", "string"]))
    except (KeyError, ValueError, TypeError):
        return False


def accepts_value(spec: dict, value) -> bool:
    # 仅检查当前输出契约的顶层标量约束。布尔值不能充当 0 或 1。
    # snapshot 的定义为 anyOf [对象引用, null]。只接受显式 null，不遍历对象。
    if "anyOf" in spec:
        return value is None and {"type": "null"} in spec["anyOf"]
    kinds = spec["type"]
    if isinstance(kinds, str):
        kinds = [kinds]
    names = {bool: "boolean", int: "integer", str: "string", type(None): "null"}
    if not isinstance(kinds, list) or names.get(type(value)) not in kinds:
        return False
    if "const" in spec and spec["const"] != value:
        return False
    if "enum" in spec and value not in spec["enum"]:
        return False
    if type(value) is int:
        return 0 <= value < 2**64 and spec.get("minimum", 0) <= value <= spec.get("maximum", 2**64 - 1)
    if type(value) is str:
        return spec.get("minLength", 0) <= len(value) <= spec.get("maxLength", sys.maxsize)
    return True


def validate_conditions(act: dict, schema: dict, index: int) -> None:
    # 开始执行前核对整个序列，避免靠另一份手写的结果字段表猜测服务能力。
    for key, value in conditions(act).items():
        try:
            result = definition(schema, schema["properties"]["result"])
            field = definition(schema, result["properties"][key])
            valid = accepts_value(field, value)
        except (KeyError, ValueError, TypeError, IndexError):
            valid = False
        if not valid:
            raise RuntimeError(f"动作序列第 {index} 项的 {act['tool']} 不支持该 require.{key} 条件，请核对 outputSchema")


def check_result(required: dict, result: dict):
    for key, expected in required.items():
        if key not in result or type(result[key]) is not type(expected) or result[key] != expected:
            return {"code": "require_failed", "message": f"动作未满足 require.{key}",
                    "field": key, "expected": expected, "result": result}
    return None


def follows_pages(act: dict) -> bool:
    return act.get("follow_pages") is True and act["tool"] in RECEIVE_TOOLS


def next_page(tool: str, result: dict, args: dict, previous_total):
    if not isinstance(result, dict) or "snapshot" not in result:
        raise ValueError("接收结果缺少 snapshot")
    snapshot = result["snapshot"]
    count = result.get("bytes")
    offset = result.get("offset")
    if type(count) is not int or type(offset) is not int or offset < 0:
        raise ValueError("无效的页位置或字节数")
    if snapshot is None and not count and not offset and args.get("snapshot_id") is None:
        return None
    if not isinstance(snapshot, dict):
        raise ValueError("缺少有效快照")
    sid = snapshot.get("id")
    total = snapshot.get("total_bytes")
    expected_id = args.get("snapshot_id")
    if not isinstance(sid, str) or not sid.strip() or (expected_id is not None and sid != expected_id):
        raise ValueError("快照 ID 无效或已改变")
    if type(total) is not int or (previous_total is not None and total != previous_total):
        raise ValueError("快照总长度无效或已改变")
    # 无游标的 uart_read 可能直接返回上一批尚未交付的下一页。
    expected = args.get("offset")
    resumed = tool == "uart_read" and result.get("reason") in ("page", "device_error")
    if expected is None and not resumed:
        expected = 0
    if expected is not None and offset != expected:
        raise ValueError("快照页偏移不符")
    end = offset + count
    if count <= 0 or end > total:
        raise ValueError("快照页未推进或越界")
    if end == total:
        return None
    # 复读时 next_offset 可能已在更远处，不能据此跳过中间页。
    cursor = {key: args[key] for key in ("port", "read_mode", "limit_bytes") if key in args}
    cursor.update(snapshot_id=sid, offset=end)
    return cursor


def run_action(cli: McpCli, act: dict) -> bool:
    tool = act["tool"]
    args = act.get("args", {})
    timeout = act.get("timeout", 120.0)
    follow = follows_pages(act)
    total = None
    required = conditions(act)
    while True:
        try:
            out = cli.call(tool, args, timeout=timeout)
        except OSError as e:
            report_failure(tool, e)
            return False
        cursor = None
        if required and out["ok"]:
            error = check_result(required, out["result"])
            if error is not None:
                out = {"ok": False, "error": error}
        if follow and out["ok"]:
            try:
                cursor = next_page(tool, out["result"], args, total)
            except ValueError as e:
                out = {"ok": False, "error": {"message": str(e), "page": out["result"]}}
        print(json.dumps({"tool": tool, **out}, ensure_ascii=False), flush=follow)
        if cursor is None:
            return out["ok"]
        total = out["result"]["snapshot"]["total_bytes"]
        tool, args = "uart_read", cursor
        required = {}


def parse_plan(text: str):
    def unique_object(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f"动作序列中存在重复字段 {key!r}")
            result[key] = value
        return result

    def finite_number(token):
        # 零乘任何十进制幂仍是零，超出 Decimal 指数上限的合法零也应接受。
        if not token.lower().partition("e")[0].strip("-0."):
            return Decimal(0)
        try:
            value = Decimal(token)
        except InvalidOperation as error:
            raise ValueError("动作序列中存在无效数值") from error
        if not value.is_finite():
            raise ValueError("动作序列中存在非有限数值")
        return value

    # JSON 的小数和科学记数法先保留原始有效位。工具参数转换成精确整数，
    # 客户端等待时间仍可带小数。不要把大指数扩展成巨大的任意精度整数。
    plan = json.loads(text, object_pairs_hook=unique_object, parse_float=finite_number,
                      parse_constant=finite_number)
    if isinstance(plan, list):
        for item in plan:
            if not isinstance(item, dict):
                continue
            if isinstance(item.get("timeout"), Decimal):
                item["timeout"] = float(item["timeout"])
            args = item.get("args")
            if not isinstance(args, dict):
                continue
            for name, value in args.items():
                if isinstance(value, (list, dict)):
                    raise ValueError(f"工具参数 {name} 不能是数组或对象")
                if type(value) in (int, Decimal):
                    if not 0 <= value < 2**64 or (
                        isinstance(value, Decimal) and value != value.to_integral_value()
                    ):
                        raise ValueError(f"工具参数 {name} 必须是可精确表示的无符号整数")
                    args[name] = int(value)
    return plan


def main():
    # Windows 控制台默认 GBK，板端输出可能含任意 UTF-8 字符，统一 UTF-8 输出。
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    if len(sys.argv) != 3:
        print(__doc__)
        sys.exit(2)
    binary, seq_json = sys.argv[1], sys.argv[2]
    try:
        actions = parse_plan(seq_json)
    except ValueError as e:
        report_failure("initialize", e)
        sys.exit(1)
    try:
        cli = McpCli(binary)
    except OSError as e:
        report_failure("initialize", e)
        sys.exit(1)
    try:
        threading.Thread(target=cli._reader, daemon=True).start()
        try:
            init = cli.initialize()
            cli.check_contract(actions)
        except (OSError, RuntimeError) as e:
            report_failure("initialize", e)
            sys.exit(1)
        print(json.dumps({"tool": "initialize", "ok": True,
                          "server": init["result"].get("serverInfo", {})},
                         ensure_ascii=False))
        for act in actions:
            if not run_action(cli, act):
                sys.exit(1)
    finally:
        cli.close()


if __name__ == "__main__":
    main()

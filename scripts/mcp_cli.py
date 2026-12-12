#!/usr/bin/env python3
"""mcp_cli.py — 轻量 MCP stdio 客户端：对 ser2mcp 执行一串工具调用并打印 JSON 结果。

用途：命令行/脚本化验证（如板端实测、回环测试），替代每次手动拼 JSON-RPC。

用法:
  python mcp_cli.py <ser2mcp 二进制> '<动作序列 JSON>'

动作序列是 JSON 数组，每项 {"tool": "...", "args": {...}}：
  [
    {"tool": "uart_open",     "args": {"port": "COM27", "baudrate": 115200}},
    {"tool": "uart_exchange", "args": {"port": "COM27", "data": "ls /", "mode": "text",
                                       "newline": "crlf", "read_mode": "text-escaped"}},
    {"tool": "uart_close",    "args": {"port": "COM27"}}
  ]

每个动作的完整 JSON 响应打印一行（{tool, ok, result|error}）。
进程在整个动作序列内保持（串口状态不丢失）。
动作的 timeout 以秒计。等待超时后服务端操作仍可能执行，避免自动重发。
"""
import json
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
                raise TimeoutError(f"{label} 调用超时（{timeout}s）") from None
        finally:
            with self._lock:
                self.pending.pop(rid)

    def initialize(self) -> dict:
        msg = self._request("initialize", {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "mcp-cli", "version": "0.1.0"},
        }, timeout=15)
        if "error" in msg or not isinstance(msg.get("result"), dict):
            raise RuntimeError(f"initialize 失败，{msg.get('error', msg)}")
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})
        return msg

    def call(self, tool: str, args: dict, timeout: float = 120.0) -> dict:
        msg = self._request("tools/call", {"name": tool, "arguments": args}, timeout)
        if "error" in msg:
            return {"ok": False, "error": msg["error"]}
        res = msg.get("result")
        if not isinstance(res, dict):
            return {"ok": False, "error": "MCP 响应缺少有效的工具结果"}
        if res.get("isError"):
            return {"ok": False, "error": res.get("structuredContent", res.get("content"))}
        return {"ok": True, "result": res.get("structuredContent", res)}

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


def main():
    # Windows 控制台默认 GBK，板端输出可能含任意 UTF-8 字符，统一 UTF-8 输出。
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    if len(sys.argv) != 3:
        print(__doc__)
        sys.exit(2)
    binary, seq_json = sys.argv[1], sys.argv[2]
    actions = json.loads(seq_json)
    try:
        cli = McpCli(binary)
    except OSError as e:
        report_failure("initialize", e)
        sys.exit(1)
    try:
        threading.Thread(target=cli._reader, daemon=True).start()
        try:
            init = cli.initialize()
        except (OSError, RuntimeError) as e:
            report_failure("initialize", e)
            sys.exit(1)
        print(json.dumps({"tool": "initialize", "ok": True,
                          "server": init["result"].get("serverInfo", {})},
                         ensure_ascii=False))
        for act in actions:
            tool = act["tool"]
            args = act.get("args", {})
            timeout = act.get("timeout", 120.0)
            try:
                out = cli.call(tool, args, timeout=timeout)
            except TimeoutError as e:
                out = {"ok": False, "error": str(e)}
            except OSError as e:
                report_failure(tool, e)
                sys.exit(1)
            print(json.dumps({"tool": tool, **out}, ensure_ascii=False))
    finally:
        cli.close()


if __name__ == "__main__":
    main()

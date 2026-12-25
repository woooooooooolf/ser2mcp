"""Linux 内核 PTY + 真实 CLI + Cargo 调试构建。始终只使用本测试创建的伪终端。"""
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
TARGET_DIR = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
SERVER = TARGET_DIR / "debug" / "ser2mcp"
CLI = ROOT / "scripts" / "mcp_cli.py"


@unittest.skipUnless(sys.platform == "linux" and SERVER.is_file(),
                     "需要 Linux 和当前工作区的 cargo build 调试构建")
class CliPtyTest(unittest.TestCase):
    def setUp(self):
        import tty
        self.master, self.slave = os.openpty()
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, self.slave)
        tty.setraw(self.slave)
        self.name = os.ttyname(self.slave)
        self.assertTrue(self.name.startswith("/dev/pts/"))
        os.set_blocking(self.master, False)

    def action(self, tool, **args):
        return {"tool": tool, "follow_pages": True, "args": {"port": self.name, **args}}

    def exchange(self, command, data):
        deadline = time.monotonic() + 15
        received = bytearray()
        while len(received) < len(command):
            wait = max(0, deadline - time.monotonic())
            self.assertTrue(select.select([self.master], [], [], wait)[0], "没有收到命令")
            received.extend(os.read(self.master, len(command) - len(received)))
        self.assertEqual(received, command)
        remaining = memoryview(data)
        while remaining:
            wait = max(0, deadline - time.monotonic())
            self.assertTrue(select.select([], [self.master], [], wait)[1], "写入 PTY 超时")
            remaining = remaining[os.write(self.master, remaining):]

    def run_cli(self, actions, dialogue, exit_code):
        argv = [sys.executable, "-B", str(CLI), str(SERVER), json.dumps(actions)]
        # 每页打印一行，改用临时文件，避免未并发读取 stdout 时把测试本身堵住。
        with tempfile.TemporaryFile() as output, subprocess.Popen(argv, stdout=output) as child:
            try:
                for command, data in dialogue:
                    self.exchange(command, data)
                self.assertEqual(child.wait(timeout=20), exit_code)
            finally:
                if child.poll() is None:
                    child.kill()
            output.seek(0)
            rows = [json.loads(line) for line in output]
        self.assertEqual(rows[0]["tool"], "initialize")
        self.assertTrue(rows[0]["ok"])
        self.assertFalse(select.select([self.master], [], [], 0)[0], "多余的设备写入")
        return rows[1:]

    def test_follow_pages_stops_at_each_capture_and_never_repeats_io(self):
        binary = bytes((index * 5 + 9) % 256 for index in range(65539))
        # 跨过 16 KiB 边界。合法 UTF-8 中的 0x9c 不能提前结束 OSC，让隐藏的 OK 命中。
        prefix = b"P" * (16384 - 2) + b"\x1b]\xf0\x9c\x80\x80OK\x07O\x1b[32mK"
        ready = b"R\x1b[0mEADY"
        actions = [
            self.action("uart_open"),
            self.action("uart_exchange", mode="text", data="GO", max_bytes=len(binary),
                        idle_ms=10000, timeout_ms=30000, limit_bytes=3072),
            self.action("uart_expect", data="NEXT", mode="text", pattern="OK",
                        pattern_mode="text", match_scope="new", ignore_ansi=True, limit_bytes=1024),
            self.action("uart_expect_send", pattern="READY", pattern_mode="text",
                        reply="YES", reply_mode="text", ignore_ansi=True, limit_bytes=2),
            self.action("uart_read", max_bytes=3, limit_bytes=1),
            self.action("uart_close"),
        ]
        rows = self.run_cli(actions, [(b"GO", binary), (b"NEXT", prefix + ready),
                                      (b"YES", b"END")], 0)
        self.assertTrue(all(row["ok"] for row in rows))
        captures = {}
        for row in rows[1:-1]:
            page = row["result"]
            buf = captures.setdefault(page["snapshot"]["id"], bytearray())
            self.assertEqual(page["offset"], len(buf))
            self.assertEqual(page["overflow_total"], 0)
            if page["offset"]:
                self.assertEqual(row["tool"], "uart_read")
            buf.extend(bytes.fromhex(page["data"]))
        self.assertTrue(list(captures.values()) == [binary, prefix, ready, b"END"])

    def test_missing_ready_marker_prevents_later_device_write(self):
        actions = [
            self.action("uart_open"),
            self.action("uart_expect", data="ARM", mode="text", pattern="READY",
                        pattern_mode="text", match_scope="new", timeout_ms=500),
            self.action("uart_write", data="LATE", mode="text"),
        ]
        rows = self.run_cli(actions, [(b"ARM", b"BUSY")], 1)
        self.assertEqual([row["tool"] for row in rows], ["uart_open", "uart_expect"])
        error = rows[-1]["error"]
        self.assertEqual(error["code"], "require_failed")
        self.assertEqual(error["result"]["written"], 3)
        self.assertFalse(error["result"]["matched"])
        self.assertEqual(error["result"]["reason"], "timeout")

    def test_explicitly_expected_miss_permits_recovery_write(self):
        wait = self.action("uart_expect_send", pattern="READY", pattern_mode="text",
                           reply="ACK", reply_mode="text", timeout_ms=0)
        wait["require"] = {"reason": "timeout", "written": 0, "snapshot": None}
        actions = [self.action("uart_open"), wait,
                   self.action("uart_write", data="RECOVER", mode="text"), self.action("uart_close")]
        rows = self.run_cli(actions, [(b"RECOVER", b"")], 0)
        self.assertFalse(rows[1]["result"]["matched"])
        self.assertEqual(rows[2]["result"]["written"], 7)

    def test_invalid_hex_aborts_before_this_or_next_write(self):
        actions = [
            self.action("uart_open"),
            self.action("uart_write", data="0x1 0x2"),
            self.action("uart_write", mode="text", data="LATE"),
        ]
        rows = self.run_cli(actions, [], 1)
        self.assertEqual(len(rows), 2)
        self.assertFalse(rows[-1]["ok"])
        error = rows[-1]["error"]
        self.assertEqual((error["code"], error["field"], error["written"]),
                         ("invalid_argument", "data", 0))

    def test_invalid_later_requirement_is_checked_before_open_or_write(self):
        read = self.action("uart_read", timeout_ms=0)
        read["require"] = {"bytes": 1048577}  # 超过服务实际声明的最大页长
        plan = [self.action("uart_open"), self.action("uart_write", data="41"), read]
        run = subprocess.run(
            [sys.executable, "-B", str(CLI), str(SERVER), json.dumps(plan)],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=15)
        self.assertEqual(run.returncode, 1, run.stderr)
        failure = json.loads(run.stdout)
        self.assertEqual(failure["tool"], "initialize")
        self.assertIn("require.bytes", failure["error"])
        self.assertFalse(select.select([self.master], [], [], 0)[0])

    def test_failed_file_requirement_keeps_written_progress_and_stops_next_command(self):
        body = b"\x00\xffABC"
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "input.raw"
            source.write_bytes(body)
            transfer = self.action("uart_send_file", path=str(source), mode="text",
                                   chunk_size=2, expected_raw_bytes=len(body))
            transfer["require"] = {"sent_bytes": len(body) + 1, "device_error": None}
            rows = self.run_cli([self.action("uart_open"), transfer,
                                 self.action("uart_write", mode="text", data="STOP")],
                                [(body, b"")], 1)
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[-1]["error"]["code"], "require_failed")
        progress = rows[-1]["error"]["result"]
        self.assertEqual(progress["reason"], "completed")
        self.assertEqual((progress["sent_bytes"], progress["chunks"]), (len(body), 3))

    def test_published_action_sequence_never_sends_go_without_ready(self):
        def plan(readme):
            text = (ROOT / readme).read_text(encoding="utf-8")
            example = text.split("<!-- cli-guard-example -->\n```json\n", 1)[1].split("\n```", 1)[0]
            return json.loads(example)

        actions = plan("README.md")
        self.assertEqual(actions, plan("README.en.md"))
        for action in actions:
            self.assertEqual(action["args"]["port"], "COM3")
            action["args"]["port"] = self.name
        rows = self.run_cli(actions, [(b"ARM", b"\r\nREADY\r\n"), (b"GO", b"")], 0)
        self.assertTrue(rows[1]["result"]["matched"])
        self.assertEqual(rows[2]["result"]["written"], 2)
        rows = self.run_cli(actions, [(b"ARM", b"\r\nBUSY\r\nNOT_READY\r\nALREADY\r\n")], 1)
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[-1]["error"]["code"], "require_failed")
        self.assertFalse(rows[-1]["error"]["result"]["matched"])

"""以本测试独立创建的 Linux PTY 和临时目录验证交付给使用者的接收命令。"""
import base64
import os
from pathlib import Path
import select
import shutil
import subprocess
import sys
import tempfile
import time
import unittest


SKILL = Path(__file__).resolve().parents[1] / "skills" / "ser2mcp-file-transfer" / "SKILL.md"


@unittest.skipUnless(sys.platform == "linux" and all(shutil.which(tool)
                     for tool in ("stty", "mktemp", "timeout", "dd", "wc", "sh")),
                     "需要 Linux PTY、sh 和 GNU Coreutils")
class ReceiverPtyTest(unittest.TestCase):
    @staticmethod
    def read_marker(master, marker):
        deadline = time.monotonic() + 8
        data = bytearray()
        while marker not in data:
            wait = deadline - time.monotonic()
            if wait <= 0 or not select.select([master], [], [], wait)[0]:
                raise AssertionError(f"未等到 {marker!r}，收到 {bytes(data)!r}")
            data.extend(os.read(master, 4096))
        return bytes(data)

    def receive(self, payload, count, expected, fail_immediately=False):
        import termios
        section = SKILL.read_text(encoding="utf-8").split("### 按线上长度接收并恢复终端\n", 1)[1]
        command = section.split("```sh\n", 1)[1].split("\n```", 1)[0]
        self.assertNotIn("\n", command)
        self.assertNotIn("SER2MCP_RX_READY", command)
        self.assertNotIn("SER2MCP_RX_EXIT", command)
        self.assertTrue(command.startswith("(n=5; t=180s;"))
        budget = 1 if expected == b"ABORT" else 6
        command = command.replace("n=5; t=180s;", f"n={count}; t={budget}s;", 1)
        if fail_immediately:
            # 复现就绪标记已输出、接收器却立即失败的情况。此时不向 PTY 追加数据。
            self.assertIn("exec dd ", command)
            command = command.replace("exec dd ", "exec false ", 1)
        master, slave = os.openpty()
        self.addCleanup(os.close, master)
        self.addCleanup(os.close, slave)
        before = termios.tcgetattr(slave)
        with tempfile.TemporaryDirectory() as cwd, subprocess.Popen(
            ["sh", "-c", command], cwd=cwd, stdin=slave, stdout=slave, stderr=slave
        ) as child:
            try:
                if not fail_immediately:
                    self.read_marker(master, b"SER2MCP_RX_READY")
                    self.assertFalse(termios.tcgetattr(slave)[3] & (termios.ICANON | termios.ECHO))
                    self.assertEqual(os.write(master, payload), len(payload))
                terminal = self.read_marker(master, b"SER2MCP_RX_EXIT")
                if fail_immediately:
                    self.assertIn(b"SER2MCP_RX_READY", terminal)
                self.assertEqual(before, termios.tcgetattr(slave))
                self.assertEqual(child.wait(timeout=2), 0)
                files = list(Path(cwd).glob("ser2mcp-rx.*"))
                self.assertEqual(len(files), 1)
                self.assertIn(expected + b" ./" + files[0].name.encode() + b" SER2MCP_RX_EXIT", terminal)
                self.assertEqual(files[0].read_bytes(), payload)
            finally:
                if child.poll() is None:
                    child.kill()

    def test_exact_raw_includes_terminal_control_bytes(self):
        self.receive(b"\x00\xff\x03\r\n", 5, b"COMPLETE")

    def test_base64_counts_encoded_bytes_including_line_breaks(self):
        wire = base64.encodebytes(bytes(range(128)))
        self.receive(wire, len(wire), b"COMPLETE")

    def test_short_transfer_times_out_and_restores_terminal(self):
        self.receive(b"\x11\x13", 5, b"ABORT")

    def test_failure_after_ready_reports_abort_and_restores_terminal(self):
        self.receive(b"", 5, b"ABORT", fail_immediately=True)

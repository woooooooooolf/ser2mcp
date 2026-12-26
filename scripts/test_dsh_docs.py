"""检查用户实际复制的 DSH 提示词和校验命令。无需 DSH、网络或串口。"""
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
GUIDE = (ROOT / "docs/DSH_INTEGRATION.md").read_text(encoding="utf-8")
READMES = ("README.md", "README.en.md")
RELEASES = "https://github.com/woooooooooolf/ser2mcp/releases"
PROBE = "mcp__ser2mcp__uart_available"


class DshPrompts(unittest.TestCase):
    def prompt(self, doc, label):
        # 标记外的正文不会被代码块复制按钮带走。
        blocks = re.findall(rf"<!-- dsh-{label} -->\n```text\n(.*?)\n```", doc, re.DOTALL)
        self.assertEqual(len(blocks), 1, label)
        return blocks[0]

    def check_probe(self, text):
        self.assertEqual(re.findall(r"(?:mcp__ser2mcp__)?uart_\w+", text), [PROBE])
        args = re.search(r"\{[^{}]*\}", text.split(PROBE)[1])
        self.assertIsNotNone(args)
        self.assertEqual(json.loads(args[0]), {"port": "SER2MCP_TEST_UNOPENED"})
        for token in ("14", "ser2mcp-usage", "ser2mcp-file-transfer", "ok=true", "result.open=false"):
            self.assertIn(token, text)
        self.assertRegex(text, r"不要?操作真实串口|Do not operate real ports")

    def test_bilingual_install_prompts_are_self_contained(self):
        for name in READMES:
            doc = (ROOT / name).read_text(encoding="utf-8")
            release = self.prompt(doc, "install-release")
            local = self.prompt(doc, "install-local")
            manual = "#### 手工安装" if name == "README.md" else "#### Manual installation"
            self.assertLess(doc.index(release), doc.index(local))
            self.assertLess(doc.index(local), doc.index(manual))
            self.assertIn(RELEASES, release)
            self.assertIn(".sha256", release)
            self.assertIn("SHA-256", release)
            self.assertLess(release.index("list_bundles"), release.index(RELEASES))
            self.assertLess(release.index("SHA-256"), release.index("action=install_bundle"))
            self.assertRegex(release, r"目标目录已存在|existing destination")
            self.assertNotIn("https://", local)
            self.assertRegex(local, r"<绝对路径>|<absolute path>")
            self.assertRegex(local, r"不另下载|No downloads")
            self.assertRegex(local, r"直接验收|skip to verification")
            for block in (release, local):
                with self.subTest(name=name, source="release" if block == release else "local"):
                    self.assertEqual(block.count("action=install_bundle"), 1)
                    before, after = block.split("action=install_bundle")
                    for token in ("plugin_manager", "list_bundles", "mcp__ser2mcp__*", "package.json",
                                  "dsh-ser2mcp", "CPU", "engines.dsh", "cordis.patch.yml"):
                        self.assertIn(token, before)
                    for pattern in (r"分页|pages", r"停用|disabled", r"工作区|workspace",
                                    r"临时|temporary", r"不受信任|untrusted", r"停止|[Ss]top"):
                        self.assertRegex(before, pattern)
                    for token in ("target", "enabled=true", "application", "nextStep", "restart-required"):
                        self.assertIn(token, after)
                    self.assertRegex(before, r"单次授权|per-action approval")
                    self.assertRegex(after, r"绝对路径|absolute directory path")
                    self.assertRegex(after, r"不要另注册 MCP 或复制技能|No separate MCP registration or skill copies")
                    self.assertRegex(after.split("restart-required")[1].split(PROBE)[0], r"停止|stop")
                    self.assertNotRegex(block, r"set_version_exemption|remove_bundle|~/.dsh/|COM\d+")
                    self.check_probe(block)

    def test_skills_end_installation_before_device_examples(self):
        for skill in ("ser2mcp-usage", "ser2mcp-file-transfer"):
            with self.subTest(skill=skill):
                doc = (ROOT / "skills" / skill / "SKILL.md").read_text(encoding="utf-8")
                intro, heading, steps = doc.partition("## 5 步最小流程")
                self.assertTrue(heading)
                self.assertIn(PROBE, intro)
                self.assertIn('{"port":"SER2MCP_TEST_UNOPENED"}', intro)
                self.assertIn("到此停止", intro)
                self.assertIn("仅在用户已授权", steps.split("1. ", 1)[0])

    def test_guide_separates_inventory_restart_and_verification(self):
        for token in ("list_bundles", "nextOffset", "offset", "installed", "enabled", "source",
                      "availability", "applied", "restart-required", "cancelled", "overridden", "failed"):
            self.assertIn(f"`{token}`", GUIDE)
        self.assertIn("ser2mcp-skills", GUIDE)
        block = self.prompt(GUIDE, "verify-only")
        self.assertNotIn("install_bundle", block)
        self.assertIn("不安装或更改任何配置", block)
        self.check_probe(block)


class DshArchiveExamples(unittest.TestCase):
    """每个 CI 平台执行自己的文档片段。只在临时 HOME 中解压自造的标记文件。"""

    def test_checksum_and_destination(self):
        windows = sys.platform == "win32"
        platform = {"win32": "windows-x64", "linux": "linux-x64", "darwin": "macos-arm64"}.get(sys.platform)
        if not platform:
            self.skipTest("无此平台的发布示例")
        stem = f"ser2mcp-{platform}-V1.2.3"
        blocks = re.findall(r"```(?:powershell|bash)\n(.*?)\n```", GUIDE, re.DOTALL)
        examples = [s for s in blocks if f"ser2mcp-{platform}-VX.Y.Z" in s]
        self.assertEqual(len(examples), 1)
        script = examples[0].replace("X.Y.Z", "1.2.3")
        if windows:
            shell = shutil.which("pwsh") or shutil.which("powershell")
            self.assertIsNotNone(shell)
            guard = "if ($HOME -ne $env:SER2MCP_TEST_HOME) { throw 'HOME mismatch' }\n"
            command = [shell, "-NoProfile", "-NonInteractive", "-Command", guard + script]
        else:
            command = ["bash", "--noprofile", "--norc", "-c", script]

        for case in ("valid", "wrong_digest", "different_name", "missing_checksum", "existing_directory"):
            with self.subTest(case=case), tempfile.TemporaryDirectory(prefix="dsh test ") as temp:
                home = Path(temp).resolve()
                archive = home / (stem + (".zip" if windows else ".tar.gz"))
                marker = stem + "/marker.txt"
                if windows:
                    with zipfile.ZipFile(archive, "w") as bundle:
                        bundle.writestr(marker, b"new")
                else:
                    with tarfile.open(archive, "w:gz") as bundle:
                        info = tarfile.TarInfo(marker)
                        info.size = 3
                        bundle.addfile(info, io.BytesIO(b"new"))

                # 异名文件与目标逐字节相同，单凭摘要不能检出错配。
                name = archive.name
                if case == "different_name":
                    name = "other-" + name
                    shutil.copyfile(archive, home / name)
                digest = hashlib.sha256(archive.read_bytes()).hexdigest()
                if case == "wrong_digest":
                    digest = "0" * 64
                if case != "missing_checksum":
                    (home / (archive.name + ".sha256")).write_bytes(f"{digest}  {name}\n".encode("ascii"))
                dest = home / "ser2mcp" / stem
                if case == "existing_directory":
                    dest.mkdir(parents=True)
                    (dest / "old.txt").write_bytes(b"old")
                env = dict(os.environ, HOME=str(home), USERPROFILE=str(home), SER2MCP_TEST_HOME=str(home))
                env.pop("BASH_ENV", None)
                result = subprocess.run(command, cwd=home, env=env, capture_output=True, timeout=30)
                if case == "valid":
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual((dest / "marker.txt").read_bytes(), b"new")
                else:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertFalse((dest / "marker.txt").exists())
                    if case == "existing_directory":
                        self.assertEqual((dest / "old.txt").read_bytes(), b"old")
                    else:
                        self.assertFalse(dest.exists())


if __name__ == "__main__":
    unittest.main()

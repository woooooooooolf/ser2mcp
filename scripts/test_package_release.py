"""离线测试平台包、DSH 目录入口和六个发布资产。"""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from xml.etree import ElementTree

import package_release as package


VERSION = "2.7.11"
WINDOWS = "ser2mcp-windows-x64"
LINUX = "ser2mcp-linux-x64"
MACOS = "ser2mcp-macos-arm64"


class ReleasePackageTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="ser2mcp 目录 ")
        self.addCleanup(tmp.cleanup)
        self.work = Path(tmp.name)
        self.target = self.work / "target"
        (self.target / "release").mkdir(parents=True)
        (self.target / "doc/ser2mcp").mkdir(parents=True)
        (self.target / "doc/ser2mcp/index.html").write_text("rustdoc", encoding="utf-8")
        (self.target / "doc/.lock").touch()
        for name in ("ser2mcp.exe", "ser2mcp"):
            binary = self.target / "release" / name
            binary.write_bytes(name.encode())
            binary.chmod(0o755)

    def test_three_platform_packages_expose_exactly_one_native_binary(self):
        for artifact, platform, native in [
            (WINDOWS, "win32", "ser2mcp.exe"),
            (LINUX, "linux", "ser2mcp"),
            (MACOS, "darwin", "ser2mcp"),
        ]:
            with self.subTest(artifact=artifact):
                root = self.work / artifact
                package.assemble(root, self.target, artifact, VERSION)
                manifest = json.loads((root / "package.json").read_text(encoding="utf-8"))
                self.assertEqual(manifest["name"], "dsh-ser2mcp")
                self.assertEqual(manifest["version"], VERSION)
                self.assertIs(manifest["private"], True)
                self.assertEqual(manifest["engines"]["dsh"], "^0.3.0-rc.5")
                self.assertEqual(manifest["dsh"]["bundle"], {
                    "patch": "./cordis.patch.yml", "platforms": [platform],
                })
                self.assertTrue({"scripts", "dependencies", "main", "bin"}.isdisjoint(manifest))
                exports = manifest["exports"]
                self.assertEqual(exports["./package.json"], "./package.json")
                self.assertEqual(exports["./native"], "./" + native)
                self.assertEqual((root / exports["./native"]).read_bytes(), native.encode())
                self.assertEqual(ElementTree.parse(root / exports["./icon"]).getroot().tag,
                                 "{http://www.w3.org/2000/svg}svg")
                for language in ("zh", "en"):
                    locale = root / exports["./locale/*.json"].replace("*", language)
                    meta = json.loads(locale.read_text(encoding="utf-8"))["meta"]
                    self.assertTrue(meta["title"].strip() and meta["description"].strip())
                self.assertEqual(sorted(p.name for p in root.glob("ser2mcp*")), [native])
                self.assertTrue((root / "docs/DSH_INTEGRATION.md").is_file())
                self.assertTrue((root / "docs/ser2mcp/index.html").is_file())
                self.assertFalse((root / "docs/.lock").exists())
                for name in ("bin", ".mcp.json", ".zcode-plugin", "marketplace.json", "node_modules"):
                    self.assertFalse((root / name).exists())
                paths = {p.relative_to(root) for p in (root / "skills").glob("*/SKILL.md")}
                self.assertEqual(paths, {Path("skills/ser2mcp-usage/SKILL.md"),
                                         Path("skills/ser2mcp-file-transfer/SKILL.md")})
                for path in paths:
                    self.assertEqual((root / path).read_bytes(), (package.ROOT / path).read_bytes())

    def test_patch_registers_only_the_managed_server_and_its_own_skills(self):
        # 对比实际组合包中的两行官方插件。路径表达式另用真实 DSH 加载器执行。
        root = self.work / "解压目录"
        package.assemble(root, self.target, WINDOWS, VERSION)
        patch_text = (root / "cordis.patch.yml").read_text(encoding="utf-8")
        self.assertEqual(patch_text.count("- insert:"), 1)
        self.assertEqual(patch_text.count("    - id: "), 2)
        server, skills = patch_text.split("    - id: ")[1:]
        self.assertTrue(server.startswith("mcp-server-ser2mcp\n"))
        self.assertTrue(skills.startswith("ser2mcp-skills\n"))
        self.assertIn("name: '@deepseek-ai/dsh-mcp-manager/server'", server)
        self.assertIn("serverName: ser2mcp", server)
        self.assertIn("transport: stdio", server)
        self.assertIn("args: []", server)
        self.assertIn("toolCallTimeoutMs: 600000", server)
        self.assertIn("createRequire(baseUrl).resolve('dsh-ser2mcp/native')", server)
        self.assertNotIn("enabled:", server)
        self.assertIn("name: '@deepseek-ai/dsh-skill-filesystem'", skills)
        self.assertIn("providerName: ser2mcp-skills", skills)
        self.assertIn("includeDefaultRoots: false", skills)
        self.assertIn("customSkillDirs:", skills)
        self.assertIn("createRequire(baseUrl).resolve('dsh-ser2mcp/package.json')", skills)
        self.assertIn("'skills'", skills)
        self.assertEqual(patch_text.count("!!js"), 2)
        for unsafe in ("--list-ports", ".dsh/", "process.cwd(", "process.env.", "node:child_process"):
            self.assertNotIn(unsafe, patch_text)

    def test_directory_install_preserves_zcode_and_plain_stdio(self):
        root = package.ROOT
        plugin = json.loads((root / ".zcode-plugin/plugin.json").read_text(encoding="utf-8"))
        market = json.loads((root / "marketplace.json").read_text(encoding="utf-8"))
        entry = next(p for p in market["plugins"] if p["name"] == plugin["name"])
        self.assertEqual(entry["source"], ".")
        self.assertEqual(entry["version"], plugin["version"])
        self.assertEqual(plugin["skills"], "skills")
        self.assertEqual(plugin["mcpServers"]["ser2mcp"], {
            "type": "stdio", "command": "${ZCODE_PLUGIN_ROOT}/bin/ser2mcp", "args": [], "timeoutMs": 90000,
        })
        for name in ("README.md", "README.en.md"):
            guide = (root / name).read_text(encoding="utf-8")
            examples = [json.loads(b) for b in re.findall(r"```json\n(.*?)\n```", guide, re.DOTALL)]
            self.assertIn({"mcpServers": {"ser2mcp": {
                "command": "/absolute/path/to/ser2mcp", "args": [],
            }}}, examples)
            self.assertIn("dsh-ser2mcp", guide)
            self.assertIn("docs/DSH_INTEGRATION.md", guide)

    def test_relative_guide_links_resolve_in_extracted_layout(self):
        root = self.work / "guides"
        package.assemble(root, self.target, LINUX, VERSION)
        for guide in root.rglob("*.md"):
            for link in re.findall(r"\]\(([^)\s]+)\)", guide.read_text(encoding="utf-8")):
                if link.startswith(("https://", "http://", "mailto:", "#")):
                    continue
                path = (guide.parent / link.partition("#")[0]).resolve()
                self.assertIn(root.resolve(), path.parents, (guide.name, link))
                self.assertTrue(path.exists(), (guide.name, link))

    def test_package_fails_closed_for_missing_binary_documentation_or_existing_directory(self):
        root = self.work / "already here"
        root.mkdir()
        keep = root / "untouched"
        keep.write_bytes(b"keep")
        with self.assertRaises(FileExistsError):
            package.assemble(root, self.target, LINUX, VERSION)
        self.assertEqual(keep.read_bytes(), b"keep")
        (self.target / "release/ser2mcp.exe").unlink()
        with self.assertRaises(FileNotFoundError):
            package.assemble(self.work / "no-win", self.target, WINDOWS, VERSION)
        (self.target / "doc/ser2mcp/index.html").unlink()
        with self.assertRaises(FileNotFoundError):
            package.assemble(self.work / "no-doc", self.target, LINUX, VERSION)

    @unittest.skipIf(os.name == "nt", "需 POSIX 可执行位")
    def test_reject_non_executable_native_file(self):
        (self.target / "release/ser2mcp").chmod(0o644)
        with self.assertRaisesRegex(ValueError, "执行权限"):
            package.assemble(self.work / "broken", self.target, LINUX, VERSION)

    def test_only_supported_native_builds(self):
        self.assertEqual(package.host_artifact("win32", "AMD64"), WINDOWS)
        self.assertEqual(package.host_artifact("linux", "x86_64"), LINUX)
        self.assertEqual(package.host_artifact("darwin", "arm64"), MACOS)
        for system, arch in [("linux", "aarch64"), ("darwin", "x86_64"), ("win32", "arm64")]:
            with self.assertRaises(ValueError):
                package.host_artifact(system, arch)

    def test_archive_round_trip_and_exact_six_assets(self):
        dist = self.work / "dist"
        dist.mkdir()
        for artifact in (WINDOWS, LINUX, MACOS):
            stage = self.work / "stage" / (artifact + "-V" + VERSION)
            package.assemble(stage, self.target, artifact, VERSION)
            archive = package.compress(stage, dist, artifact)
            suffix = ".zip" if artifact == WINDOWS else ".tar.gz"
            self.assertEqual(archive.name, stage.name + suffix)
            extract = self.work / ("readback-" + artifact)
            package.unpack_local(archive, extract)
            if os.name != "nt" and artifact != WINDOWS:
                self.assertTrue(os.access(extract / stage.name / "ser2mcp", os.X_OK))
            self.assertEqual(package.inventory(stage), package.inventory(extract / stage.name))
            sidecar = dist / (archive.name + ".sha256")
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            self.assertEqual(sidecar.read_bytes(), f"{digest}  {archive.name}\n".encode())
        self.assertEqual(len(list(dist.iterdir())), 6)
        package.check_assets(dist, VERSION)
        extra = dist / "dsh-ser2mcp.tgz"
        extra.touch()
        with self.assertRaises(ValueError):
            package.check_assets(dist, VERSION)
        extra.unlink()
        with self.assertRaises(ValueError):
            package.check_assets(dist, "2.7.12")
        original = sidecar.read_bytes()
        sidecar.write_bytes(original.replace(archive.name.encode(), b"elsewhere"))
        with self.assertRaises(ValueError):
            package.check_assets(dist, VERSION)
        sidecar.write_bytes(original)
        archive.write_bytes(b"changed")
        with self.assertRaises(ValueError):
            package.check_assets(dist, VERSION)
        sidecar.unlink()
        with self.assertRaises(ValueError):
            package.check_assets(dist, VERSION)

    @patch("package_release.subprocess.run")
    def test_filter_that_executes_no_contract_test_is_rejected(self, run):
        run.return_value = subprocess.CompletedProcess([], 0, "test result: ok. 0 passed; 0 failed;")
        with patch("builtins.print"), self.assertRaisesRegex(ValueError, "未执行"):
            package.check_package(self.work / "bundle", self.target)
        self.assertEqual(run.call_args.kwargs["env"]["SER2MCP_TEST_PACKAGE_DIR"],
                         str(self.work / "bundle"))

    def test_cli_rejects_an_artifact_for_a_different_runner(self):
        args = ["package_release.py", "--artifact", MACOS, "--output", str(self.work / "out")]
        with patch("sys.argv", args), patch("package_release.host_artifact", return_value=WINDOWS), \
                patch("package_release.build") as build, self.assertRaisesRegex(SystemExit, "平台"):
            package.main()
        build.assert_not_called()

    def test_refuse_to_replace_existing_output(self):
        previous = self.work / "release"
        previous.mkdir()
        (previous / "artifact").write_bytes(b"keep")
        with self.assertRaises(FileExistsError):
            package.build(self.target, previous, LINUX)
        self.assertEqual((previous / "artifact").read_bytes(), b"keep")

    @patch("package_release.check_package")
    def test_reject_mixed_versions_or_failed_readback_before_exposing_any_asset(self, gate):
        output = self.work / "output"
        with patch("package_release.check_release", side_effect=ValueError("wrong version")):
            with self.assertRaises(ValueError):
                package.build(self.target, output, LINUX, "v" + VERSION)
            gate.assert_not_called()
        gate.side_effect = [None, ValueError("archive")]
        with patch("package_release.check_release", return_value="notes"):
            with self.assertRaisesRegex(ValueError, "archive"):
                package.build(self.target, output, LINUX, "v" + VERSION)
        self.assertFalse(output.exists())
        self.assertEqual(gate.call_count, 2)
        self.assertNotEqual(gate.call_args_list[0].args[0], gate.call_args_list[1].args[0])


if __name__ == "__main__":
    unittest.main()

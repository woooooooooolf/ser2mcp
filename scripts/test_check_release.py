"""发布前检查的离线测试。模拟 Cargo 和三个平台的版本输出，不启动发布程序。"""
import json
from pathlib import Path
import subprocess
import unittest
from unittest.mock import patch

import check_release as release


VERSION = "1.2.3"
HEADER = "## [1.2.3] - 2026-12-25"
NOTES = "### Fixed\n\n- 修复跨平台打包。\n"
SECTION = HEADER + "\n\n" + NOTES


class ReleaseChecks(unittest.TestCase):
    def test_only_canonical_numeric_tags(self):
        self.assertEqual(release.tag_version("v0.10.200"), "0.10.200")
        for tag in ("1.2.3", "V1.2.3", "v1.2", "v1.2.3.4", "v1.2.3-rc.1", "v1.2.3+ci",
                    "v01.2.3", "v1.02.3", "v1.2.03", "v１.2.3", "v1.2.3\n", "v1.2.3$(id)"):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                release.tag_version(tag)

    def test_exact_section_and_link_footer(self):
        changelog = (
            "## [Unreleased]\n- pending [1.2.3]\n"
            "## [1.2.30] - 2026-12-26\n- other\n"
            + SECTION + "\n## [1.2.2] - 2026-12-24\n- previous\n"
        )
        self.assertEqual(release.release_notes(changelog, VERSION), NOTES)
        footer = "\n[1.2.3]: https://example.test/v1.2.3\n[Unreleased]: next\n"
        self.assertEqual(release.release_notes(SECTION + footer, VERSION), NOTES)

    def test_missing_duplicate_malformed_or_empty_section_fails(self):
        for body in (
            "", "## [1.2.30] - 2026-12-25\n- wrong version",
            SECTION + "\n" + SECTION, SECTION + "\n## [1.2.3]\n- duplicate",
            "## [1.2.3]\n- no date", HEADER.replace("12-25", "02-30") + "\n- invalid date",
            HEADER, HEADER + "\n \t\n## [1.2.2] - 2026-12-01\n- old",
            HEADER + "\n### Changed\n\n[1.2.3]: link",
        ):
            with self.subTest(body=body), self.assertRaises(ValueError):
                release.release_notes(body, VERSION)

    @patch("check_release.subprocess.run")
    def test_metadata_selects_root_package_only(self, run):
        root = {"manifest_path": str(release.ROOT / "Cargo.toml"), "name": "ser2mcp", "version": VERSION}
        other = dict(root, manifest_path=str(release.ROOT / "member" / "Cargo.toml"), version="9.9.9")
        run.return_value.stdout = json.dumps({"packages": [other, root]})
        self.assertEqual(release.package_version(), VERSION)
        run.return_value.stdout = json.dumps({"packages": [other]})
        with self.assertRaises(ValueError):
            release.package_version()

    @patch("check_release.subprocess.run")
    @patch("check_release.package_version", return_value=VERSION)
    @patch("check_release.Path.read_text", return_value=SECTION)
    def test_versions_must_match_before_packaging(self, _read, _package, run):
        binary = Path(__file__).resolve()
        with self.assertRaises(ValueError):
            release.check_release("v1.2.4", binary)
        run.assert_not_called()
        run.return_value.stdout = "ser2mcp 1.2.3\r\n"
        self.assertEqual(release.check_release("v1.2.3", binary), NOTES)
        self.assertEqual(run.call_args.args[0], [str(binary), "--version"])
        for output in ("", "ser2mcp 1.2.30", "1.2.3", "ser2mcp 1.2.3\nextra", "ser2mcp 1.2.3 "):
            run.return_value.stdout = output
            with self.subTest(output=output), self.assertRaises(ValueError):
                release.check_release("v1.2.3", binary)
        run.side_effect = subprocess.CalledProcessError(1, "failed")
        with self.assertRaises(subprocess.CalledProcessError):
            release.check_release("v1.2.3", binary)


if __name__ == "__main__":
    unittest.main()

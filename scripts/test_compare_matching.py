"""只使用临时目录与微型归档，无需 Cargo、设备或完整 Git 历史。"""
import io
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import compare_matching as compare


class CompareMatchingTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.output = self.root / "report"
        self.inputs = self.root / "inputs"
        self.inputs.mkdir()
        refs = {}
        for label, (revision, _) in compare.SOURCES.items():
            files = {"src/ring.rs": label.encode(), compare.BENCH: label.encode() + b"\n"}
            self.archive(revision, files)
            refs[label] = (revision, compare.tree_hash(files))
        override = patch.object(compare, "SOURCES", refs)
        override.start()
        self.addCleanup(override.stop)

    def archive(self, revision, files):
        with tarfile.open(self.inputs / f"{revision}.tar", "w",
                          pax_headers={"comment": revision}) as archive:
            for name, data in files.items():
                entry = tarfile.TarInfo(name)
                entry.size = len(data)
                archive.addfile(entry, io.BytesIO(data))

    def prepare(self):
        with patch.object(compare, "run", side_effect=AssertionError("不应调用 Git 或 Cargo")):
            compare.main(["--archives", self.inputs.as_posix(), "--prepare-only",
                          "--output", self.output.as_posix()])
        return json.loads((self.output / "manifest.json").read_text(encoding="utf-8"))

    def test_archive_replay_replaces_only_the_benchmark_and_refuses_existing_output(self):
        report = self.prepare()
        self.assertEqual(report["status"], "prepared")
        for label in compare.SOURCES:
            self.assertEqual((self.output / label / compare.BENCH).read_bytes(), b"after\n")
            self.assertEqual((self.output / label / "src/ring.rs").read_bytes(), label.encode())
        self.assertIn(b"-prior\n+after\n", (self.output / "benchmark.patch").read_bytes())
        original = (self.output / "manifest.json").read_bytes()
        with self.assertRaises(FileExistsError):
            self.prepare()
        self.assertEqual(original, (self.output / "manifest.json").read_bytes())

    def test_wrong_revision_or_edited_source_is_rejected(self):
        prior = compare.SOURCES["prior"][0]
        after = compare.SOURCES["after"][0]
        path = self.inputs / f"{prior}.tar"
        path.write_bytes((self.inputs / f"{after}.tar").read_bytes())
        with self.assertRaisesRegex(ValueError, "提交标识"):
            self.prepare()
        self.output = self.root / "retry"
        self.archive(prior, {"src/ring.rs": b"after", compare.BENCH: b"prior\n"})
        with self.assertRaisesRegex(ValueError, "源码摘要"):
            self.prepare()
        self.assertFalse((self.output / "median.json").exists())

    def test_prepared_files_cannot_be_swapped_before_build(self):
        report = self.prepare()
        (self.output / "prior/src/ring.rs").write_bytes(b"after")
        with self.assertRaisesRegex(ValueError, "构建目录"):
            compare.build(self.output, "prior", report)

    def test_nonzero_command_is_visible_and_terminal(self):
        report = {"commands": []}
        with self.assertRaises(RuntimeError):
            compare.run(report, self.root, [sys.executable, "-B", "-c", "raise SystemExit(7)"],
                        self.root / "failed.log")
        self.assertEqual(report["commands"][0]["exit_code"], 7)

    def test_all_seven_cases_must_appear_once(self):
        rows = ["test result: ok. 1 passed; 0 failed;"]
        for ansi in ("true", "false"):
            rows.append(f"case=contended ansi={ansi} push_p50_ns=1 push_p99_ns=2 push_max_ns=3")
            for case in ("growing", "rolling", "rolling_offset"):
                if case != "rolling_offset" or ansi == "true":
                    rows.append(f"case={case} ansi={ansi} elapsed_ns=1 probe_p50_ns=2 probe_p99_ns=3 hit_ns=4")
        self.assertEqual(len(compare.metrics("\n".join(rows))), 26)
        for incomplete in [rows[1:], rows[:-1], rows + [rows[-1]]]:
            with self.assertRaises(ValueError):
                compare.metrics("\n".join(incomplete))


if __name__ == "__main__":
    unittest.main()

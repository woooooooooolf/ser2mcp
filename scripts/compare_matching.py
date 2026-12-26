"""用固定提交和同一份内存基准复验第五阶段，所有产物只写入新目录。"""
import argparse
import difflib
import hashlib
import json
import os
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys
import tarfile
import time


ROOT = Path(__file__).resolve().parents[1]
# 完整提交 ID、指定导出范围内全部文件的 SHA-256 清单摘要，固定版本，不接受自定义标签。
SOURCES = {
    "prior": ("97b7762ade60ce0d7e1561495f99adbd2c25b32f",
              "36b4165d9ca9d2e05e638a0596a393733ccb3b504076dd0a9a5fc0f4ab2ebe89"),
    "after": ("4a0422bdad2d4d138e860cc0a39de6d3be2b98a3",
              "083711e5709b2f7f0d61a7dc9044ee1052c9ea891f31727fc2cef440107f0f81"),
}
EXPORT = ["Cargo.toml", "Cargo.lock", "src", "tests", "README.md", "README.en.md",
          "docs/MCP_CONTRACT.md", "skills"]
BENCH = "src/ring/benchmark.rs"
TEST_ARGS = ["--ignored", "--exact", "ring::benchmark::fragmented_stream",
             "--nocapture", "--test-threads=1"]


def sha(data):
    return hashlib.sha256(data).hexdigest()


def hashes(files):
    return {name: sha(files[name]) for name in sorted(files)}


def tree_hash(files):
    return sha("".join(f"{digest}  {name}\n" for name, digest in hashes(files).items()).encode())


def cpu_seconds(child=None):
    if os.name != "nt":
        import resource
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        return usage.ru_utime + usage.ru_stime
    if child is None:
        return 0
    import ctypes as c
    times = [c.c_ulonglong() for _ in range(4)]
    if not c.windll.kernel32.GetProcessTimes(c.c_void_p(child._handle), *map(c.byref, times)):
        raise c.WinError()
    return (times[2].value + times[3].value) / 10_000_000


def run(report, cwd, argv, stdout, timed=False):
    stderr = stdout.with_name(stdout.name + ".stderr")
    entry = dict(argv=list(map(str, argv)), cwd=str(cwd), stdout=str(stdout),
                 stderr=str(stderr), exit_code=None)
    report["commands"].append(entry)
    with stdout.open("xb") as out, stderr.open("xb") as err:
        if timed:
            cpu_start = cpu_seconds()
        start = time.monotonic()
        with subprocess.Popen(entry["argv"], cwd=cwd, stdout=out, stderr=err,
                              env={**os.environ, "GIT_NO_LAZY_FETCH": "1"}) as child:
            try:
                child.wait(timeout=180 if timed else None)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                entry["timeout"] = True
            entry["exit_code"] = child.returncode
            entry["wall_s"] = time.monotonic() - start
            if timed:
                entry["cpu_s"] = round(cpu_seconds(child) - cpu_start, 7)
    if entry["exit_code"] or entry.get("timeout"):
        raise RuntimeError(f"命令失败，见 {stdout} 和 {stderr}")
    return entry


def read_source(path, revision, expected):
    # 不调用 extractall。只将通过提交标识和固定全树摘要校验的普通文件写到构建目录。
    files = {}
    with tarfile.open(path, "r:") as archive:
        if archive.pax_headers.get("comment") != revision:
            raise ValueError(f"{path} 的 Git 提交标识不符")
        for member in archive:
            if member.isdir():
                continue
            if not member.isfile() or member.name in files or "\n" in member.name:
                raise ValueError(f"{path} 中存在非法条目")
            files[member.name] = archive.extractfile(member).read()
    if tree_hash(files) != expected:
        raise ValueError(f"{path} 的源码摘要不符")
    return files


def prepare(root, archives, report):
    inputs = root / "inputs"
    inputs.mkdir()
    sources = {}
    for label, (revision, expected) in SOURCES.items():
        path = inputs / f"{revision}.tar"
        if archives is None:
            run(report, ROOT, ["git", "--no-replace-objects", "-c", "core.autocrlf=false",
                               "-c", "core.eol=lf", "archive", "--format=tar", revision, *EXPORT], path)
        else:
            path.write_bytes((archives / path.name).read_bytes())
        files = read_source(path, revision, expected)
        report[label] = dict(commit=revision, archive_sha256=sha(path.read_bytes()),
                             original_tree_sha256=expected, original_benchmark_sha256=sha(files[BENCH]))
        sources[label] = files

    previous = sources["prior"][BENCH]
    common = sources["after"][BENCH]
    patch = difflib.unified_diff(previous.decode().splitlines(True), common.decode().splitlines(True),
                                 "a/" + BENCH, "b/" + BENCH)
    (root / "benchmark.patch").write_bytes("".join(patch).encode())
    sources["prior"][BENCH] = common
    for label, files in sources.items():
        for name, content in files.items():
            dest = root / label / name
            dest.parent.mkdir(parents=True, exist_ok=True)
            with dest.open("xb") as f:
                f.write(content)
        report[label]["files_sha256"] = hashes(files)
        report[label]["build_tree_sha256"] = tree_hash(files)


def build(root, label, report):
    work = root / label
    target = root / (label + "-target")
    actual = {path.relative_to(work).as_posix(): sha(path.read_bytes())
              for path in work.rglob("*") if path.is_file()}
    if actual != report[label]["files_sha256"]:
        raise ValueError(f"{label} 的构建目录与已验证输入不符")
    log = root / (label + "-build.jsonl")
    run(report, work, ["cargo", "test", "--release", "--lib", "--offline", "--locked",
                       "--no-run", "--message-format=json", "--target-dir", target], log)
    artifacts = [item for item in map(json.loads, log.read_bytes().splitlines())
                 if item["reason"] == "compiler-artifact" and item.get("executable")
                 and item["target"]["name"] == "ser2mcp" and "lib" in item["target"]["kind"]]
    if len(artifacts) != 1:
        raise RuntimeError(f"{label} 未产生唯一的库测试可执行文件")
    exe = Path(artifacts[0]["executable"]).resolve()
    if target not in exe.parents:
        raise RuntimeError(f"{label} 的测试程序不在本次构建目录内")
    report[label]["binary"] = dict(path=str(exe), sha256=sha(exe.read_bytes()))
    return exe


def metrics(log):
    if "test result: ok. 1 passed; 0 failed;" not in log:
        raise ValueError("指定基准未通过或未执行")
    pending = {(name, mode) for name in ("growing", "rolling", "contended")
               for mode in ("raw", "ansi")}
    pending.add(("rolling_offset", "ansi"))
    result = {}
    for line in log.splitlines():
        if "case=" not in line:
            continue
        row = dict(pair.split("=") for pair in line[line.index("case="):].split())
        kind = row["case"]
        mode = {"true": "ansi", "false": "raw"}[row["ansi"]]
        if (kind, mode) not in pending:
            raise ValueError(f"未知或重复的基准场景 {kind}/{mode}")
        pending.remove((kind, mode))
        keys = (["push_p50_ns", "push_p99_ns", "push_max_ns"] if kind == "contended"
                else ["elapsed_ns", "probe_p50_ns", "probe_p99_ns", "hit_ns"])
        for key in keys:
            result[f"{kind}_{mode}_{key}"] = int(row[key])
    if pending:
        raise ValueError("基准场景或指标不完整")
    return result


def measure(root, runs, report):
    for tool in ("cargo", "rustc"):
        run(report, root, [tool, "-Vv"], root / f"{tool}.txt")
    binaries = {label: build(root, label, report) for label in SOURCES}
    samples = {label: [] for label in SOURCES}
    for i in range(1, runs + 1):
        for label, exe in binaries.items():
            log = root / f"{label}-{i}.log"
            entry = run(report, root / label, [exe, *TEST_ARGS], log, timed=True)
            row = metrics(log.read_text(encoding="utf-8"))
            samples[label].append(dict(cpu_s=entry["cpu_s"], **row))
    summary = {key: {name: median(r[key] for r in samples[label])
                     for name, label in (("before", "prior"), ("after", "after"))}
               for key in samples["prior"][0]}
    (root / "median.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path, help="必须是全新目录")
    parser.add_argument("--archives", type=Path, help="使用上一次导出的 inputs 目录，不调用 Git")
    parser.add_argument("--prepare-only", action="store_true", help="只准备并验证输入，不调用 Cargo")
    parser.add_argument("--runs", type=int, default=5, help="每组重复次数，默认 5")
    args = parser.parse_args(argv)
    if args.runs < 1:
        parser.error("--runs 必须为正整数")
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    report = dict(platform=platform.platform(), python=sys.version, commands=[], status="failed",
                  script_sha256=sha(Path(__file__).read_bytes()), runs=0 if args.prepare_only else args.runs)
    try:
        prepare(root, args.archives, report)
        if not args.prepare_only:
            measure(root, args.runs, report)
        report["status"] = "prepared" if args.prepare_only else "completed"
    finally:
        (root / "manifest.json").write_text(
            json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(root / "manifest.json")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, KeyError, tarfile.TarError) as error:
        sys.exit(str(error))

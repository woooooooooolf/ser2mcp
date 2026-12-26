"""核对源码版本、已构建的 ser2mcp 和发布说明。只做本地检查，不创建标签或发布。"""
import argparse
import json
from datetime import date
from pathlib import Path
import re
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
NUMBER = r"(?:0|[1-9][0-9]*)"


def tag_version(tag: str) -> str:
    if not re.fullmatch(rf"v{NUMBER}\.{NUMBER}\.{NUMBER}", tag):
        raise ValueError("标签必须为 vX.Y.Z（小写 v，三段十进制整数，无多余前导零）")
    return tag[1:]


def release_notes(changelog: str, version: str) -> str:
    lines = changelog.splitlines()
    prefix = f"## [{version}]"
    matches = [i for i, line in enumerate(lines) if line.startswith(prefix)]
    if len(matches) != 1:
        raise ValueError(f"CHANGELOG.md 中 {prefix} 应恰好出现一次，找到 {len(matches)} 次")
    start = matches[0]
    header = re.fullmatch(re.escape(prefix) + r" - ([0-9]{4}-[0-9]{2}-[0-9]{2})", lines[start])
    if not header:
        raise ValueError(f"版本标题应为 {prefix} - YYYY-MM-DD")
    date.fromisoformat(header[1])

    body = []
    for line in lines[start + 1:]:
        if re.match(r"^##(?:\s|$)", line):
            break
        if not re.match(r"^\[[^]]+\]:", line):
            body.append(line)
    if not any(line.strip() and not line.startswith("### ") for line in body):
        raise ValueError(f"{prefix} 缺少发布说明正文")
    return "\n".join(body).strip("\n") + "\n"


def package_version() -> str:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked", "--offline"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE, encoding="utf-8",
    )
    for package in json.loads(result.stdout)["packages"]:
        if Path(package["manifest_path"]).resolve() == ROOT / "Cargo.toml" and package["name"] == "ser2mcp":
            return package["version"]
    raise ValueError("未找到根包 ser2mcp")


def check_release(tag: str, binary: Path = None) -> str:
    version = tag_version(tag)
    package = package_version()
    if package != version:
        raise ValueError(f"标签 {tag} 与根包 ser2mcp {package} 不一致")
    notes = release_notes((ROOT / "CHANGELOG.md").read_text(encoding="utf-8"), version)
    if binary is not None:
        result = subprocess.run(
            [str(binary.resolve(strict=True)), "--version"],
            check=True, stdout=subprocess.PIPE, encoding="utf-8", timeout=15,
        )
        if result.stdout.splitlines() != [f"ser2mcp {version}"]:
            raise ValueError(f"{binary} --version 与标签 {tag} 不一致，收到 {result.stdout!r}")
    return notes


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="vX.Y.Z")
    parser.add_argument("--binary", type=Path, help="本平台刚构建的 ser2mcp")
    parser.add_argument("--notes-file", type=Path, help="校验成功后写入发布说明")
    args = parser.parse_args()
    try:
        notes = check_release(args.tag, args.binary)
        if args.notes_file:
            args.notes_file.write_text(notes, encoding="utf-8")
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        sys.exit(f"发布校验失败：{exc}")
    print(f"{args.tag} 发布校验通过")


if __name__ == "__main__":
    main()

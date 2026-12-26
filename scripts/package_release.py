"""构建或核验三平台 Release 资产。所有操作均在本地完成。"""
import argparse
import hashlib
from pathlib import Path
import os
import platform
import shutil
from string import Template
import subprocess
import sys
import tarfile
import tempfile
from typing import NamedTuple

from check_release import ROOT, check_release, package_version, tag_version


class Target(NamedTuple):
    platform: str
    arch: str
    binary: str
    archive: str
    suffix: str


TARGETS = {
    "ser2mcp-windows-x64": Target("win32", "x64", "ser2mcp.exe", "zip", ".zip"),
    "ser2mcp-linux-x64": Target("linux", "x64", "ser2mcp", "gztar", ".tar.gz"),
    "ser2mcp-macos-arm64": Target("darwin", "arm64", "ser2mcp", "gztar", ".tar.gz"),
}
DSH = ROOT / "integrations/dsh"
INDEX = """<!doctype html>
<html lang="zh-CN">
<meta charset="utf-8">
<meta http-equiv="refresh" content="0; url=ser2mcp/index.html">
<title>ser2mcp docs</title>
<a href="ser2mcp/index.html">ser2mcp Rust 文档</a>
</html>
"""


def host_artifact(system: str, machine: str) -> str:
    machine = machine.lower()
    arch = {"x86_64": "x64", "amd64": "x64", "aarch64": "arm64"}.get(machine, machine)
    for name, target in TARGETS.items():
        if (target.platform, target.arch) == (system, arch):
            return name
    raise ValueError(f"没有适用于 {system}/{machine} 的发布包")


def assemble(root: Path, target_dir: Path, artifact: str, version: str) -> None:
    """只取本次构建的原生程序。仓库 bin/ 可能仍是上一版。"""
    target = TARGETS[artifact]
    binary = target_dir / "release" / target.binary
    docs = target_dir / "doc"
    for path in (binary, docs / "ser2mcp/index.html"):
        if not path.is_file():
            raise FileNotFoundError(f"缺少构建产物 {path}")

    if os.name != "nt" and target.platform != "win32" and not os.access(binary, os.X_OK):
        raise ValueError(f"程序缺少执行权限：{binary}")
    root.mkdir(parents=True, exist_ok=False)
    shutil.copy2(binary, root / target.binary)
    shutil.copytree(docs, root / "docs", ignore=shutil.ignore_patterns(".*"))
    (root / "docs/index.html").write_bytes(INDEX.encode())
    for name in ("README.md", "README.en.md", "SECURITY.md", "LICENSE-MIT", "LICENSE-APACHE",
                 "docs/DSH_INTEGRATION.md", "docs/MCP_CONTRACT.md", "scripts/linux-serial-permissions.sh"):
        (root / name).parent.mkdir(exist_ok=True)
        shutil.copy2(ROOT / name, root / name)
    shutil.copytree(ROOT / "skills", root / "skills")

    # 组合包与普通 stdio 安装共享同一个程序和同一份技能，按平台写入包导出。
    for name in ("cordis.patch.yml", "icon.svg", "locale/en.json", "locale/zh.json"):
        (root / name).parent.mkdir(exist_ok=True)
        shutil.copy2(DSH / name, root / name)
    template = Template((DSH / "package.json.in").read_text(encoding="utf-8"))
    manifest = template.substitute(version=version, platform=target.platform, binary=target.binary)
    (root / "package.json").write_bytes(manifest.encode())


def digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def inventory(root: Path) -> dict:
    return {p.relative_to(root): digest(p) for p in root.rglob("*") if p.is_file()}


def sidecar(archive: Path) -> bytes:
    return f"{digest(archive)}  {archive.name}\n".encode("ascii")


def compress(root: Path, dist: Path, artifact: str) -> Path:
    archive = Path(shutil.make_archive(
        str(dist / root.name), TARGETS[artifact].archive, root_dir=root.parent, base_dir=root.name,
    ))
    (dist / (archive.name + ".sha256")).write_bytes(sidecar(archive))
    return archive


def unpack_local(archive: Path, destination: Path) -> None:
    """只回读由本进程生成的临时包，兼容尚无 tar 提取过滤器的 Python 3.8。"""
    if archive.suffix == ".zip":
        shutil.unpack_archive(str(archive), str(destination))
    else:
        with tarfile.open(archive, "r:gz") as tar:
            options = {"filter": "data"} if hasattr(tarfile, "data_filter") else {}
            tar.extractall(destination, **options)


def check_assets(dist: Path, version: str) -> None:
    """发布前检查下载后的完整集合，防止漏传、混入其他版本或多发插件包。"""
    archives = [f"{name}-V{version}{target.suffix}" for name, target in TARGETS.items()]
    expected = set(archives) | {name + ".sha256" for name in archives}
    actual = {p.name for p in dist.iterdir()}
    if actual != expected:
        raise ValueError(f"发布资产清单不符，缺少 {sorted(expected - actual)}，多出 {sorted(actual - expected)}")
    for name in archives:
        archive = dist / name
        checksum = dist / (name + ".sha256")
        if (not archive.is_file() or archive.is_symlink() or not archive.stat().st_size
                or not checksum.is_file() or checksum.is_symlink() or checksum.read_bytes() != sidecar(archive)):
            raise ValueError(f"发布资产与校验文件不符：{name}")


def check_package(root: Path, target_dir: Path) -> None:
    """通过子进程实际验证包内程序、MCP 输出契约和 SKILL。"""
    result = subprocess.run(
        ["cargo", "test", "--locked", "--test", "e2e", "e2e_tool_registration_matches_shipped_skills",
         "--", "--exact"],
        env=dict(os.environ, SER2MCP_TEST_PACKAGE_DIR=str(root), CARGO_TARGET_DIR=str(target_dir)),
        cwd=ROOT, stdout=subprocess.PIPE, encoding="utf-8", errors="replace",
    )
    print(result.stdout, end="")
    result.check_returncode()
    if "test result: ok. 1 passed;" not in result.stdout:
        raise ValueError("未执行预期的包内契约测试")


def build(target_dir: Path, output: Path, artifact: str, tag: str = None) -> None:
    if output.exists() or output.is_symlink():
        raise FileExistsError(f"请使用全新的输出目录：{output}")
    if tag is None:
        version = package_version()
    else:
        version = tag_version(tag)
        check_release(tag, target_dir / "release" / TARGETS[artifact].binary)
    stem = f"{artifact}-V{version}"
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".ser2mcp-") as scratch:
        stage = Path(scratch) / "stage" / stem
        dist = Path(scratch) / "dist"
        dist.mkdir()
        assemble(stage, target_dir, artifact, version)
        check_package(stage, target_dir)
        archive = compress(stage, dist, artifact)

        # 只解压刚刚在本次临时目录生成的归档。解压后的所有文件必须逐字节一致。
        unpacked = Path(scratch) / "unpacked"
        unpack_local(archive, unpacked)
        if set(unpacked.iterdir()) != {unpacked / stem} or inventory(stage) != inventory(unpacked / stem):
            raise ValueError("压缩包回读与组装目录不一致")
        check_package(unpacked / stem, target_dir)
        dist.rename(output)
    print(f"已验证 {output / archive.name} 及配套 .sha256")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--output", type=Path, help="全新的输出目录")
    mode.add_argument("--check-assets", type=Path, help="验证三个平台的六个发布文件")
    parser.add_argument("--artifact", choices=TARGETS, help="核对工作流矩阵与当前平台")
    parser.add_argument("--tag", help="正式打包必须传入 vX.Y.Z，省略时仅供本地或 CI 验证")
    args = parser.parse_args()
    try:
        if args.check_assets:
            if not args.tag or args.artifact:
                parser.error("--check-assets 需要 --tag，不能指定单个平台")
            check_assets(args.check_assets, tag_version(args.tag))
        else:
            artifact = host_artifact(sys.platform, platform.machine())
            if args.artifact and args.artifact != artifact:
                raise ValueError(f"产物 {args.artifact} 与本机平台 {artifact} 不符")
            target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
            build(target, args.output.absolute(), artifact, args.tag)
    except (OSError, ValueError, subprocess.SubprocessError, shutil.ReadError) as exc:
        sys.exit(f"打包检查失败：{exc}")


if __name__ == "__main__":
    main()

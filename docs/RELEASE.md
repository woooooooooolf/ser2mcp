# ser2mcp 版本发布流程

本文固定 ser2mcp 的版本发布、GitHub Release 生成和仓库预编译二进制同步流程，供后续发布直接复用。

`.github/workflows/ci.yml` 与 `.github/workflows/release.yml` 是自动化行为的事实来源。二者发生影响发布的变更时，必须在同一提交中同步本文。

## 1. 核心原则

发布分为两个独立阶段：

```text
发布准备提交 ── annotated tag vX.Y.Z ── GitHub Release 与远端构建产物
      │
      └── main 后续提交：同步插件清单版本和 bin/ 预编译二进制，不再打 tag
```

- 只有得到明确发布授权后，才能创建 tag 或 GitHub Release。
- tag 必须指向“发布准备提交”，不能指向后续的二进制同步提交。
- `.zcode-plugin/plugin.json`、`marketplace.json` 和 `bin/` 在远端 Release 成功前保持上一版本。
- 仓库 `bin/` 只能使用对应 tag 的 GitHub Release 资产；本地 `target/release/` 不能替代远端产物。
- 下载的压缩包必须先通过配套 `.sha256` 校验，再提取和复制二进制。
- `bin/ser2mcp` 是多平台入口文件，发布同步时不得替换或修改。
- 任一步骤校验失败即停止，不带着已知失败继续创建 tag、替换二进制或报告发布完成。

## 2. 版本与产物命名

设纯版本号为 `X.Y.Z`：

| 对象 | 格式 | 示例 |
| --- | --- | --- |
| Cargo / 插件清单版本 | `X.Y.Z` | `0.8.6` |
| Git tag | `vX.Y.Z`，小写 `v` | `v0.8.6` |
| Release 标题 | `ser2mcp VX.Y.Z` | `ser2mcp V0.8.6` |
| 包内版本前缀 | `VX.Y.Z`，大写 `V` | `V0.8.6` |

Release workflow 当前生成以下六个自定义资产：

| 平台 | Runner 架构 | 压缩包 | 校验文件 |
| --- | --- | --- | --- |
| Windows | X64 | `ser2mcp-windows-x64-VX.Y.Z.zip` | 同名加 `.sha256` |
| Linux | X64 | `ser2mcp-linux-x64-VX.Y.Z.tar.gz` | 同名加 `.sha256` |
| macOS | ARM64 | `ser2mcp-macos-arm64-VX.Y.Z.tar.gz` | 同名加 `.sha256` |

工作流会在构建前核对 `RUNNER_ARCH`。架构与名称不一致时必须失败，不能发布错误标注的产物。

每个压缩包包含平台二进制、双语 README、许可证、`SECURITY.md`、`docs/DSH_INTEGRATION.md`、`docs/MCP_CONTRACT.md`、`scripts/linux-serial-permissions.sh`、`skills/` 和 Rust 文档。根目录同时提供 DSH 的 `package.json`、`cordis.patch.yml`、`icon.svg` 和 `locale/{zh,en}.json`。DSH 目录安装与通用 stdio 使用同一个程序和同两份 SKILL。无需额外的插件压缩包或市场索引。Release 包不包含 `.zcode-plugin/plugin.json`、`marketplace.json` 或仓库 `bin/` 目录。

[平台打包脚本](../scripts/package_release.py)使用 [DSH 模板](../integrations/dsh/package.json.in)生成私有组合包 `dsh-ser2mcp`。`version` 来自 Cargo 根包，随本次构建生成，不需要在模板中手工升级。`engines.dsh` 独立声明宿主兼容范围。Windows 的 `platforms` 为 `["win32"]`，`./native` 指向 `./ser2mcp.exe`。Linux 和 macOS 分别为 `["linux"]` 与 `["darwin"]`，都指向包内可执行的 `./ser2mcp`。CPU 架构由平台矩阵和打包机检查。

## 3. 发布前置检查

1. 确认本次工作已得到创建 tag 和 Release 的明确授权。
2. 确认位于 `main`，工作区干净，且本地与远端没有未知分歧：

   ```powershell
   git fetch origin main --tags
   git status --short
   git rev-list --left-right --count origin/main...HEAD
   ```

   期望工作区无输出，分歧为 `0 0`。`fetch`、凭据或网络失败时停止，不使用归档下载等方式替代正常 Git 历史。

3. 确认目标版本尚不存在：

   ```powershell
   $Version = "X.Y.Z"
   $Tag = "v$Version"
   git tag --list $Tag
   ```

4. 检查当前 Release 和 CI workflow，确认平台矩阵、架构、资产命名与本文一致。

## 4. 阶段一：准备并发布源码版本

### 4.1 更新会进入 Release 的版本文件

只更新以下文件：

- `Cargo.toml`：`package.version`
- `Cargo.lock`：根包 `ser2mcp` 的版本
- `CHANGELOG.md`：把 `[Unreleased]` 内容归入 `## [X.Y.Z] - YYYY-MM-DD`，并更新底部版本链接

发布说明由 workflow 从 `CHANGELOG.md` 的对应版本段自动提取，因此标题格式必须精确为：

```markdown
## [X.Y.Z] - YYYY-MM-DD
```

同一版本只能有一个标题，日期必须有效。正文从标题下一行开始，止于下一条二级标题或文件末尾，保留三级分类和变更条目，排除底部链接定义。只有空白、分类标题或版本链接时校验失败。不要把其它版本的变更放在同一段里。

此时不得提前修改：

- `.zcode-plugin/plugin.json`
- `marketplace.json`
- `bin/ser2mcp.exe`
- `bin/ser2mcp-linux`
- `bin/ser2mcp-macos`
- `bin/SHA256SUMS`

修改 `Cargo.toml` 后运行一次 Cargo 命令刷新并核对 `Cargo.lock`；不要用无关依赖升级扩大版本提交范围。

### 4.2 本地发布门禁

CI 在三个平台上检查 stable Rust、延迟探针和 Python 辅助客户端。Ubuntu 额外运行 `cargo +1.88.0 check --locked --all-targets --all-features` 验证最低 Rust 版本。CI 与 Release 的构建均使用已提交的 `Cargo.lock`。CI 在优化构建后执行与正式流程相同的组装、压缩及回读测试，输出到 `target/ci-release`，不上传、不发布。

在仓库根目录依次执行。Linux 和 macOS 使用 `python3` 运行 Python 测试。

```powershell
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo test --locked --all-features --example latency_probe
python -B -m unittest discover -s scripts -v
cargo doc --locked --no-deps
cargo build --locked --release
.\target\release\ser2mcp.exe --version
git diff --check
```

Linux/macOS 使用：

```bash
./target/release/ser2mcp --version
```

输出必须恰好为一行 `ser2mcp X.Y.Z`。在打 tag 前用第 3 节的目标标签名复核，脚本只在本地读取根包、发布说明和指定程序的版本。

```powershell
python -B scripts/check_release.py $Tag --binary .\target\release\ser2mcp.exe
```

Linux/macOS 使用 `python3 -B scripts/check_release.py "vX.Y.Z" --binary ./target/release/ser2mcp`，将示例标签替换为目标标签。脚本使用 Python 标准库和 `cargo metadata --no-deps --format-version 1 --locked --offline`，从仓库根目录的 `Cargo.toml` 定位 `ser2mcp` 包。

本地可用下列命令演练本机平台包。先在干净构建目录中生成优化程序和 Rust 文档，默认使用 `target/`，也可设置 `CARGO_TARGET_DIR`。打包脚本仅使用 Python 3.8+ 标准库和本项目的 Rust 工具链。输出目录必须尚不存在。日常测试可省略 `--tag`，此时仍校验根包版本、DSH 元数据、MCP 初始化版本和包内文件，但不会要求 CHANGELOG 已存在对应的正式版本段。

```powershell
python -X utf8 -B scripts/package_release.py --tag $Tag --output target/release-check
```

Linux 和 macOS 使用 `python3 -X utf8 -B scripts/package_release.py --tag "$Tag" --output target/release-check`。更改 DSH 接入时，解压后还应按[接入指南](DSH_INTEGRATION.md)核对固定目录安装、工具命名、两份技能与启停。普通 CI 不修改或依赖本机 DSH 配置。可参考 [DSH 目录安装验收](../CONTRIBUTING.md#dsh-目录安装验收)，用 `scripts/check_dsh.mjs` 在临时 profile 中运行真实宿主测试。

`tests/e2e.rs` 会启动本次构建的服务，将 `tools/list` 与两份 SKILL 的完整参数清单逐项比较。用独立的 JSON Schema Draft 2020-12 校验器验证每个工具的输入、输出和实际响应。修改契约时同步更新 [MCP 接口契约](MCP_CONTRACT.md)、SKILL、初始化提示、辅助客户端和中英文说明。发布准备与二进制同步之间，仓库 `bin/` 仍为上一版本，新增字段要说明如何按实际工具清单判断是否可用。当前开发构建保留 `Ser2McpResponseV1` 标识，错误对象须有九个必填字段，包含允许字符串或 null 的 `device_error`。

Linux 常规测试包含 `tests/pty.rs`、`tests/pty_stdio.rs`、`tests/multiport.rs` 及 `tests/loopback.rs` 的软件回环，覆盖挂断唤醒、3 MiB 分页交付、断线后拒写和同一服务的双端口并发。可用 `TOKIO_WORKER_THREADS=1 cargo test --locked --test multiport` 单独验证文件发送时另一端口可交互与重开、同口写入有序，以及内核写入背压下另一端口仍能收发。验收记录中分别标注软件回环和真实硬件结果。

匹配路径变更时按 [分片匹配复验说明](MATCHING.md) 运行参考比对与优化构建基准。手动基准默认忽略，单独按名称运行，不访问设备。Linux 上先执行 `cargo build --locked`，再运行 Python 测试。测试会用实际 CLI 验证串口操作 SKILL 中的就绪条件，并检查文件传输 SKILL 的终端恢复示例。示例验收需要 GNU Coreutils。`latency_probe` 实测会发送 Linux Shell 命令，只有显式指定授权端口才可使用。

如果本次变更影响串口读写、缓冲、超时、取消或文件传输语义，还必须执行真实 TX-RX 回环测试：

```powershell
$env:SER2MCP_LOOPBACK_PORT = "COM10"
cargo test --locked --test loopback -- --ignored --nocapture
```

端口名按实际环境调整。测试前确认端口未被其它进程占用，测试后确认串口已关闭、临时文件已清理。涉及真实终端交互时，再按变更范围补充设备端登录和命令测试。

### 4.3 创建发布准备提交并等待 CI

确认差异仅包含预期版本和变更说明后：

```powershell
git add -- Cargo.toml Cargo.lock CHANGELOG.md
git commit -m "发布：准备 VX.Y.Z"
git push origin main
$ReleaseCommit = git rev-parse HEAD
```

等待 `CI` workflow 针对 `$ReleaseCommit` 的 Ubuntu、Windows、macOS 三个 job 全部成功。必须核对精确 commit SHA，不能用分支上其它成功记录代替。

可使用 GitHub Actions 页面，或在 GitHub CLI 可用时执行：

```powershell
gh run list --workflow CI --commit $ReleaseCommit --limit 1
gh run watch <run-id> --exit-status
```

### 4.4 创建并核对 annotated tag

仅在发布准备提交的 CI 成功后执行：

```powershell
git tag -a $Tag -m "ser2mcp V$Version"
git cat-file -t $Tag
git for-each-ref --format="%(objectname) %(objecttype) %(*objectname) %(*objecttype)" "refs/tags/$Tag"
git push origin $Tag
```

核对要求：

- `git cat-file -t` 输出 `tag`，证明它是 annotated tag。
- `for-each-ref` 的 peeled object 是 commit。
- peeled commit 必须精确等于 `$ReleaseCommit`。

tag 已推送后不得自行移动、删除或重建；需要改写 tag 时必须再次取得明确授权。

## 5. 等待并验证 GitHub Release

tag push 会触发 `Release` workflow。必须等待三个 build job 和 publish job 全部成功。

三个构建任务分别将 `--tag` 和矩阵中的 `--artifact` 传给 `scripts/package_release.py`，由它调用 `scripts/check_release.py` 的版本校验逻辑。脚本核对小写 `vX.Y.Z` 标签、根包版本和该平台刚构建的程序的 `--version` 输出，并检查第 4.1 节的发布说明。版本号各段除单独的 0 外不能有前导零。任一平台校验失败都会阻止发布。

打包脚本在压缩前和重新解压后各运行一次契约测试，用 `SER2MCP_TEST_PACKAGE_DIR` 指向对应目录。测试先确认 DSH 清单的名称、版本、平台和导出入口，逐项核对补丁、图标和语言文件，再直接启动包内程序，检查 `initialize`、实际 `tools/list`、必填错误字段及两份 SKILL 的内容与参数表。这个测试不会打开串口。两个目录的文件清单和 SHA-256 全部一致且测试通过后才输出压缩包及其校验文件。也可以在相同版本的源码目录中，将 `$PackageDir` 指向已解包的本平台产物复查。

```powershell
$previousPackage = $env:SER2MCP_TEST_PACKAGE_DIR
try {
    $env:SER2MCP_TEST_PACKAGE_DIR = (Resolve-Path -LiteralPath $PackageDir).Path
    cargo test --locked --test e2e e2e_tool_registration_matches_shipped_skills -- --exact
    if ($LASTEXITCODE) { throw "发布包契约检查失败" }
} finally {
    $env:SER2MCP_TEST_PACKAGE_DIR = $previousPackage
}
```

`publish` 下载三个平台的构建产物后执行 `python3 -B scripts/package_release.py --check-assets dist --tag "$GITHUB_REF_NAME"`。目录必须恰好包含当前版本的六个指定文件，所有 `.sha256` 的摘要和文件名都要匹配。缺失、多余、混版或校验失败时中止发布。随后再次核对标签与根包，提取指定版本到 `release-notes.md`。目标版本缺失、重复、格式错误或正文为空时直接失败。只有校验成功后才调用 `gh release create --verify-tag --notes-file release-notes.md`，要求远端已有该标签，始终使用这一段说明。

Release 验收条件：

- tag 为 `vX.Y.Z`
- 标题为 `ser2mcp VX.Y.Z`
- 非 draft、非 prerelease
- 发布说明完整来自 `CHANGELOG.md` 的目标版本段
- 三个平台压缩包和三个 `.sha256` 共六个自定义资产齐全
- Windows/Linux/macOS 资产名称与第 2 节完全一致
- 解压后可从中英文 README 打开 MCP 接口契约、DSH 接入指南、安全说明、两份 SKILL 及许可证
- 同一解压目录可交给 DSH 插件管理器，`./native` 指向对应平台程序，技能来自本包，仓库根目录无需安装插件

可使用：

```powershell
gh run list --workflow Release --limit 10
gh run watch <release-run-id> --exit-status
gh release view $Tag --json tagName,name,isDraft,isPrerelease,assets,url
```

Release workflow 失败、资产缺失、说明错误或架构名称不一致时，停止在当前状态；不要开始更新仓库 `bin/`。

## 6. 阶段二：用远端资产同步仓库 bin

### 6.1 下载到隔离目录

在仓库内创建唯一临时目录，不与已有文件混用：

```powershell
$DownloadDir = Join-Path $PWD ".tmp-release-$Tag"
if (Test-Path -LiteralPath $DownloadDir) {
  throw "临时目录已存在：$DownloadDir"
}
New-Item -ItemType Directory -Path $DownloadDir | Out-Null
gh release download $Tag --dir $DownloadDir
```

下载工具可以更换，但来源必须是同一 GitHub Release。GitHub CLI 或网络失败时不得回退到本地 `target/release/`。

### 6.2 校验压缩包 sidecar SHA-256

对三个 `.sha256` 逐一执行：

```powershell
$Sidecars = @(Get-ChildItem -LiteralPath $DownloadDir -Filter '*.sha256')
if ($Sidecars.Count -ne 3) {
  throw "期望 3 个 sidecar，实际为 $($Sidecars.Count)"
}
$Sidecars | ForEach-Object {
  $Line = (Get-Content -LiteralPath $_.FullName -Raw).Trim()
  if ($Line -notmatch '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
    throw "非法 sidecar：$($_.Name)"
  }
  $Expected = $Matches[1].ToLowerInvariant()
  $AssetName = $Matches[2].Trim()
  $AssetPath = Join-Path $DownloadDir $AssetName
  if (-not (Test-Path -LiteralPath $AssetPath -PathType Leaf)) {
    throw "sidecar 对应资产不存在：$AssetName"
  }
  $Actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $AssetPath).Hash.ToLowerInvariant()
  if ($Actual -ne $Expected) {
    throw "SHA-256 不一致：$AssetName"
  }
}
```

校验的是 Release 压缩包与其 sidecar。后续 `bin/SHA256SUMS` 则记录提取后二进制的哈希，两者不能混用。

### 6.3 提取并映射二进制

| Release 包内文件 | 仓库目标 |
| --- | --- |
| Windows 包根目录 `ser2mcp.exe` | `bin/ser2mcp.exe` |
| Linux 包根目录 `ser2mcp` | `bin/ser2mcp-linux` |
| macOS ARM64 包根目录 `ser2mcp` | `bin/ser2mcp-macos` |

复制前记录入口文件哈希：

```powershell
$LauncherHashBefore = (Get-FileHash -Algorithm SHA256 -LiteralPath 'bin/ser2mcp').Hash
```

DSH 清单随平台包分发，不复制到仓库根目录。提取压缩包后，将三个平台二进制复制到上表目标，并执行以下更新。

1. 把 `.zcode-plugin/plugin.json` 的 `version` 与 `marketplace.json` 中对应插件条目的 `version` 同步更新为 `X.Y.Z`。
2. 核对 `.zcode-plugin/plugin.json` 与 `marketplace.json` 插件条目的 `name`、`version`、`description` 和 `description_i18n` 完全一致；市场顶层 `name` / `owner` 以及插件 `source` 仍指向既有仓库结构。
3. 重建 `bin/SHA256SUMS`，内容顺序和格式保持为：

   ```text
   <sha256> *ser2mcp-linux
   <sha256> *ser2mcp.exe
   <sha256> *ser2mcp-macos
   ```

4. 再次计算 `bin/ser2mcp` 哈希，必须与 `$LauncherHashBefore` 相同。

Windows 可能因正在运行的 `bin/ser2mcp.exe` 而拒绝覆盖。此时先精确确认占用进程的 `ExecutablePath`：

- 只处理确实来自当前仓库 `bin/ser2mcp.exe` 的实例。
- 不得误停客户端安装目录或其他仓库中的 ser2mcp。
- 不得在未确认串口会话状态时强杀进程；需要中断活动实例时先取得确认。
- 最终不得在仓库留下 `.old`、`.new` 或临时下载文件。

### 6.4 同步后本地验证

至少完成：

- `.zcode-plugin/plugin.json` 与 `marketplace.json` 均可解析，ZCode 插件清单和市场条目的版本都为 `X.Y.Z`，重复的名称和描述字段一致
- ZCode MCP command 仍为 `${ZCODE_PLUGIN_ROOT}/bin/ser2mcp`，市场插件 `source` 仍为 `.`
- `bin/SHA256SUMS` 与三个实际二进制一致
- Windows 二进制执行 `--version` 输出目标版本
- Linux 文件为 ELF64 X64，macOS 文件为 Mach-O ARM64，Windows 文件为 PE X64
- 三个仓库二进制与刚从 Release 解压的源文件哈希一致，配套 SKILL 与源码一致。确认同步后再开放仓库在线和离线插件安装
- `bin/ser2mcp` 内容和可执行位不变
- `git diff --check` 通过
- fmt、clippy、全部 feature 测试再次通过

此阶段仅同步以下六个文件。

```text
.zcode-plugin/plugin.json
marketplace.json
bin/SHA256SUMS
bin/ser2mcp.exe
bin/ser2mcp-linux
bin/ser2mcp-macos
```

### 6.5 创建二进制同步提交并等待 CI

```powershell
git add -- .zcode-plugin/plugin.json marketplace.json bin/SHA256SUMS bin/ser2mcp.exe bin/ser2mcp-linux bin/ser2mcp-macos
git commit -m "构建：更新 VX.Y.Z 预编译二进制"
git push origin main
$BinaryCommit = git rev-parse HEAD
```

不为该提交创建 tag。等待 `CI` workflow 针对 `$BinaryCommit` 的三个平台 job 全部成功。

## 7. 最终远端闭环

```powershell
git fetch origin main --tags --prune
git status --short
git rev-list --left-right --count origin/main...HEAD
git for-each-ref --format="%(objectname) %(objecttype) %(*objectname) %(*objecttype)" "refs/tags/$Tag"
```

最终必须确认：

- 工作区干净，无临时下载、解压目录或备份二进制
- `main` 与 `origin/main` 分歧为 `0 0`
- tag 仍指向发布准备提交，不是二进制同步提交
- Release workflow 和二进制同步后的 CI 均成功
- Release 非 draft、非 prerelease，六个资产与说明完整
- 当前仓库 ZCode 插件版本、三个 `bin` 二进制和 `bin/SHA256SUMS` 一致

## 8. 必须停止并报告的情况

- Git fetch、push、凭据或网络失败
- 本地或远端出现未知提交、未知工作区修改或非 `0 0` 分歧
- 任一 fmt、clippy、test、doc、build、硬件门禁失败
- 发布准备 CI 或 Release workflow 失败
- tag 类型或 peeled commit 不正确
- Release 为 draft/prerelease、说明错误或资产不完整
- sidecar 格式错误或 SHA-256 不一致
- 产物实际架构与名称不一致
- Windows 二进制被无法安全识别或协调的进程占用

出现上述情况时保留证据和当前状态，等待处理；不得改写 tag、替换下载来源、使用本地构建物冒充 Release 产物或宣称发布完成。

## 9. 发布检查清单

- [ ] 已取得创建 tag 和 Release 的明确授权
- [ ] `main` 干净且与 `origin/main` 分歧 `0 0`
- [ ] Cargo/lock/CHANGELOG 已更新，ZCode 插件清单与 `bin` 尚未提前更新
- [ ] 本地发布门禁通过，相关串口改动已完成硬件验证
- [ ] 平台包压缩前和解压后的 DSH 元数据、程序与 SKILL 契约通过，DSH 接入变更已做目录安装复验
- [ ] 发布准备提交已推送，精确提交的三平台 CI 成功
- [ ] annotated tag 已推送，peeled commit 正确
- [ ] Release workflow 成功，说明和六个资产通过验收
- [ ] 三个远端压缩包的 sidecar SHA-256 校验通过
- [ ] ZCode 插件版本和三个 `bin` 二进制已用远端产物更新，ZCode 两份 JSON 的重复字段一致
- [ ] `bin/SHA256SUMS` 已重建，`bin/ser2mcp` 未改变
- [ ] 二进制同步提交已推送，精确提交的三平台 CI 成功
- [ ] 最终工作区干净，远端分歧 `0 0`

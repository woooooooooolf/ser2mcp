# 将 ser2mcp 安装到 DeepSeek Harness

**首选方式是把 [中文 README](../README.md#安装与接入) 或 [English README](../README.en.md#install-and-connect) 中的安装提示词复制给 DSH Agent。** 有两个入口可选，按安装来源选择一段即可。

- **从正式版安装**　由 Agent 获取适合 DSH Host 的正式平台包、核对文件名和 SHA-256，解压到新的长期保留目录。
- **已校验的本地目录**　展开 README 中的“本地目录安装”，填入解压目录的绝对路径。适合预发布测试或离线安装，不需要再次下载。

同一个组合包提供原生 stdio 程序和两份技能。串口和文件路径均属于运行 DSH Host 的机器。安装不包含设备操作授权。

## 1. 安装前检查

1. 确认来源可信。旧的 V1.0.2 正式包没有 DSH 入口，本地开发构建可能与旧版同号。不能只看版本号。安装前必须检查 `package.json` 的 `name` 为 `dsh-ser2mcp`，且同目录有 `cordis.patch.yml`、对应平台程序和两份技能。仓库根目录、GitHub 自动生成的源码包、`bin/` 和 ZCode 清单均不适用。
2. 核对 Host 操作系统、CPU 架构和 `engines.dsh`。清单的 `dsh.bundle.platforms` 只标出操作系统，请另核对平台包的 CPU 架构。本包声明 `^0.3.0-rc.5`，已用 `0.3.0-rc.5` 的桌面组件验证，该范围不包含 `0.4.0-alpha.1`。没有兼容包时停止并说明原因，不自动授予版本豁免或改用其他安装方式。
3. 选择 Host 上可长期保留的独立版本目录。避开临时目录、会自动清理的构建目录和不受信任者可写的目录。若指定目录不合适，先停下告知用户，不自行移动文件或修改权限。DSH 可能记录 `link:` 依赖，安装后移动或删除原目录会导致重新加载失败。

### 排查重复安装

- **组合包**　用 `plugin_manager` 的 `list_bundles` 查看当前 profile。若 `nextOffset` 非空，将其作为下一次的 `offset`，直到 `nextOffset` 为 `null`。按 `name` 查找 `dsh-ser2mcp` 并核对旧适配包。
- **服务**　核对当前 `mcp__ser2mcp__*` 工具来源，以及 Settings、profile 和自定义补丁中的 `ser2mcp` 注册。已停用的同名设置仍可能占用服务名，工具列表为空也不能排除冲突。
- **技能**　检查用户和工作区中的 `ser2mcp-usage` 和 `ser2mcp-file-transfer`。同名副本可能遮蔽组合包技能。验收时若可以查看提供方，应为 `ser2mcp-skills`。

在组合包清单中，`installed` 表示 profile 是否声明该依赖，`enabled` 表示是否选中。核对 `source` 指向的实际目录、`availability` 和 `error`。仅凭包名或启用状态无法确认加载成功。

从同一目录安装的组合包已生效且无冲突时，直接[验收](#3-验收与使用)。发现冲突或安装前无法确认来源时，停止并说明原因，参考[迁移和升级](#迁移和升级)。不要自行停用、删除旧配置或重复安装。

### 由 Agent 安装

使用当前 profile 的 `plugin_manager`，将 `action` 设为 `install_bundle`，`target` 设为组合包根目录的绝对路径，`enabled` 设为 `true`。仅申请本次操作需要的批准。按返回的 `application` 和可选的 `nextStep` 判断进度。

| `application` | 如何处理 |
|---|---|
| `applied` | 已应用，进入[验收](#3-验收与使用) |
| `restart-required` | 报告“已登记，待重启”并结束本次操作。用户重启 DSH 后单独使用[验收提示词](#3-验收与使用) |
| `cancelled`、`overridden`、`failed` | 操作已取消、被更高优先级配置覆盖或失败。停止并报告原因，不宣称安装成功 |

## 2. 手工安装（备选）

没有 `plugin_manager` 的会话，或希望自行操作的用户，可按下列步骤手工安装。已有经过校验的解压目录时，直接[安装并启用整个组合包](#安装并启用整个组合包)。

### 选择平台并校验文件

从 [Releases](https://github.com/woooooooooolf/ser2mcp/releases) 下载对应 Host 的压缩包和同名 `.sha256`。下面的 `X.Y.Z` 代表实际发布版本。

| Host | 压缩包 | 解压后 `exports["./native"]` |
|---|---|---|
| Windows x64 | `ser2mcp-windows-x64-VX.Y.Z.zip` | `./ser2mcp.exe` |
| Linux x64 | `ser2mcp-linux-x64-VX.Y.Z.tar.gz` | `./ser2mcp` |
| macOS ARM64 | `ser2mcp-macos-arm64-VX.Y.Z.tar.gz` | `./ser2mcp` |

从可信的同一发布获取两个文件。下列命令直接计算所选压缩包的摘要，将摘要、两个空格和文件名组成的整行与校验文件比对，避免校验另一个文件后解压目标包。命令在下载目录运行，请把 `X.Y.Z` 换成实际版本。校验失败或目标版本目录已存在时，停止并检查，不要覆盖解压。

**Windows x64（PowerShell）**

```powershell
& {
  $ErrorActionPreference = 'Stop'
  $archive = 'ser2mcp-windows-x64-VX.Y.Z.zip'
  $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLowerInvariant()
  $expected = (Get-Content -Raw -LiteralPath "$archive.sha256").TrimEnd([char[]]"`r`n")
  if ($expected -cne "$hash  $archive") { throw '文件名或 SHA-256 不匹配' }

  $dest = Join-Path $HOME 'ser2mcp'
  $folder = Join-Path $dest ([IO.Path]::GetFileNameWithoutExtension($archive))
  if (Test-Path -LiteralPath $folder) { throw '目标版本目录已存在，请先检查旧安装' }
  Expand-Archive -LiteralPath $archive -DestinationPath $dest
  (Get-Item -LiteralPath $folder).FullName
}
```

**Linux x64（Bash）**

```bash
(
  set -eu
  archive=ser2mcp-linux-x64-VX.Y.Z.tar.gz
  actual=$(sha256sum "$archive")
  expected=$(cat "$archive.sha256")
  if [ "$actual" != "$expected" ]; then
    echo '文件名或 SHA-256 不匹配' >&2
    exit 1
  fi
  dest="$HOME/ser2mcp"
  if [ -e "$dest/${archive%.tar.gz}" ] || [ -L "$dest/${archive%.tar.gz}" ]; then
    echo '目标版本目录已存在，请先检查旧安装' >&2
    exit 1
  fi
  mkdir -p "$dest"
  tar -xzf "$archive" -C "$dest"
  printf '%s\n' "$dest/${archive%.tar.gz}"
)
```

**macOS ARM64（Bash 或 Zsh）**

```bash
(
  set -eu
  archive=ser2mcp-macos-arm64-VX.Y.Z.tar.gz
  actual=$(shasum -a 256 "$archive")
  expected=$(cat "$archive.sha256")
  if [ "$actual" != "$expected" ]; then
    echo '文件名或 SHA-256 不匹配' >&2
    exit 1
  fi
  dest="$HOME/ser2mcp"
  if [ -e "$dest/${archive%.tar.gz}" ] || [ -L "$dest/${archive%.tar.gz}" ]; then
    echo '目标版本目录已存在，请先检查旧安装' >&2
    exit 1
  fi
  mkdir -p "$dest"
  tar -xzf "$archive" -C "$dest"
  printf '%s\n' "$dest/${archive%.tar.gz}"
)
```

确认命令成功后，核对输出的目录和清单。只安装可信包，`cordis.patch.yml` 中的 `!!js` 路径表达式会由宿主求值。风险与文件访问边界见[安全说明](../SECURITY.md)。

### 安装并启用整个组合包

1. 在解压结果中找到同时含清单、补丁、原生程序与 `skills/` 的目录。Linux/macOS 还需确认 `ser2mcp` 可执行。
2. 在 DSH 侧栏打开**插件**，点击**添加插件**。也可点击该按钮旁的箭头，选择**安装第三方插件**。两种入口打开同一安装对话框。
3. 输入上一步目录的本机绝对路径，例如 `C:\Users\your-name\ser2mcp\ser2mcp-windows-x64-VX.Y.Z`。勿填仓库地址、压缩包、单个程序或上一级目录。确认包名 `dsh-ser2mcp` 和版本，再安装并启用。按提示重启后再验收。
4. 保留原目录。无需再注册 MCP 服务器或复制用户级技能。

组合包包含两行官方组件。建议在**组合包**层面启停。只关闭服务行时，技能行仍可能保留。

| 插件行 | 作用 |
|---|---|
| `mcp-server-ser2mcp` | `@deepseek-ai/dsh-mcp-manager/server` 以 `serverName: ser2mcp` 注册本地 stdio 程序。参数为空，单次工具调用的客户端时限为 600000 毫秒 |
| `ser2mcp-skills` | `@deepseek-ai/dsh-skill-filesystem` 以独立提供方 `ser2mcp-skills` 加载包内 `skills/`。`includeDefaultRoots: false` 只作用于这一个提供方，不会关闭 DSH 其他技能来源 |

两行均通过 profile 的 `baseUrl` 和本包导出定位资源，无需把某个用户的安装路径写进包。程序和技能随目录提供，安装过程无需运行项目提供的构建脚本。

## 3. 验收与使用

安装生效后再验证。若提示重启，请先重启 DSH，再将下方提示词复制给 Agent，无需重发安装提示词。

<!-- dsh-verify-only -->
```text
请只验证当前 DSH 的 ser2mcp 接入，不安装或更改任何配置。
确认只有一个 ser2mcp 服务，提供 14 个工具，且 ser2mcp-usage 和 ser2mcp-file-transfer 均来自当前组合包。
对串口服务只调用 mcp__ser2mcp__uart_available，参数为 {"port":"SER2MCP_TEST_UNOPENED"}。
预期 ok=true 且 result.open=false。不要操作真实串口，无法核实的项目请明确列出。
```

- `uart_available` 查询未打开的测试端口时不会打开设备。`result.open=false` 是本次验收的预期值。查询成功只证明服务可用，仍需核对工具与技能来源。若宿主未展示完整清单，请标注未核实的部分。
- DSH 原生工具名形如 `mcp__ser2mcp__uart_available`，实际调用以宿主清单为准。另有设备枚举需求时，可使用 `mcp__ser2mcp__uart_list_ports`，`result.ports` 为空数组也表示枚举成功。
- 若能看到 `tools/list`，检查 `outputSchema.title=Ser2McpResponseV1`，错误对象的 `device_error` 应必填且可空。DSH 可能只呈现文本，按其中的 JSON 读取 `ok` 和 `result`。遇到 `MCP_TOOL_ERROR`，若错误消息中有 JSON，核对 `error.code`、`error.stage`、`error.written` 和 `error.device_error`。没有完整回执时不要自动重发。[MCP 接口契约](MCP_CONTRACT.md)
- 600000 毫秒是 DSH 客户端的单次调用预算。排队、打开文件、驱动调用和结果传输均会耗时。长文件先用 `mcp__ser2mcp__uart_send_estimate` 估算并保留余量，按需要设置 `max_duration_ms`。客户端等待超时无法证明写入已经停止。宿主传入 JSON 数值前可能发生舍入，超出 JavaScript 安全整数范围的值应使用能保持精度的客户端。

## 迁移和升级

1. 结束正在进行的串口任务，取完需要保留的数据，关闭端口。记录旧版安装路径和配置，保留回退副本。
2. 检查旧的本地适配包（例如 `@local/dsh-ser2mcp`）、Settings 中的 `ser2mcp` 和自定义补丁。若存在，停用并解除旧注册。仅禁用同名 Settings 条目仍可能占用服务名。按提示重启，确认旧进程已退出。不要直接编辑运行中的 profile 或强杀仍在收发的程序。
3. 若以前手动复制过技能，核实来源并备份，把旧的 `~/.dsh/skills/ser2mcp-usage/` 和 `~/.dsh/skills/ser2mcp-file-transfer/` 移到扫描目录之外。另检查工作区同名技能。较近的作用域可能优先于新组合包，不要误删用户修改或其他项目的技能。仅当确认没有客户端再引用时，才清理旧的手动安装程序。
4. 同名组合包升级时，先在插件管理器中移除旧版本，再从新的固定目录安装并重新验收。回退时先停用并移除新版，恢复原版本的程序与技能，确保始终只有一个同名注册。

**卸载**时同样先完成串口收尾，再停用和移除整个组合包。等待服务退出并确认工具已撤回，最后再删除不再使用的解压目录。若技能仍在，核对其来源和作用域。

## 手动 stdio 接入

若明确选择手动配置，可遵照[通用客户端示例](../README.md#通用-stdio-接入)将 `ser2mcp` 注册为 stdio 服务。将命令设为本平台程序的绝对路径，参数留空。`--list-ports` 只用于命令行枚举，不能传给常驻服务。若需手动安装技能，使用与程序同版本的整个技能目录。该方式与组合包二选一。

## 排查

- `not-a-package` 或 `not-a-bundle` 通常说明选错目录、使用了旧包，或压缩包没有完整解压。
- 连接失败时确认目录仍在、程序架构正确、系统允许执行，且没有同名服务器。可以先在该目录运行 `.\ser2mcp.exe --version` 或 `./ser2mcp --version`。
- 端口访问被拒绝时，Linux 可查阅[串口权限脚本](../scripts/linux-serial-permissions.sh)，Windows 请检查 USB 转串口驱动。安装插件不会自动给设备授权。
- 服务重启后需要重新打开端口。先核对设备状态，不复用旧快照或把之前未确认的操作直接重放。

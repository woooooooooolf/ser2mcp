# 将 ser2mcp 安装到 DeepSeek Harness

**安装入口是解压后的平台目录。** 该目录同时包含 DSH 组合包、原生 stdio 程序和两份技能。DSH 负责启停服务和加载技能。串口和文件路径均属于启动服务的 Host 机器。

适用于带有 `package.json` 和 `cordis.patch.yml` 的平台包。V1.0.2 的旧发布包没有这个入口。旧版用户先看[迁移和升级](#迁移和升级)。仓库根目录、GitHub 自动生成的源码压缩包、单独的 `bin/` 和 ZCode 清单都不能作为这个目录安装。

## 1. 选择平台，验证文件

从 [Releases](https://github.com/woooooooooolf/ser2mcp/releases) 下载对应 Host 的压缩包和同名 `.sha256`。下面的 `X.Y.Z` 代表实际发布版本。

| Host | 压缩包 | 解压后 `exports["./native"]` |
|---|---|---|
| Windows x64 | `ser2mcp-windows-x64-VX.Y.Z.zip` | `./ser2mcp.exe` |
| Linux x64 | `ser2mcp-linux-x64-VX.Y.Z.tar.gz` | `./ser2mcp` |
| macOS ARM64 | `ser2mcp-macos-arm64-VX.Y.Z.tar.gz` | `./ser2mcp` |

DSH 清单声明 `engines.dsh = ^0.3.0-rc.5`，以 `0.3.0-rc.5` 的桌面组件为验证基线。该范围不包含 `0.4.0-alpha.1`。如宿主提示版本不兼容，可改用[手动 stdio 接入](#手动-stdio-接入)。平台字段约束操作系统，下载时还需核对 CPU 架构。

Windows 在下载目录中使用 PowerShell 校验并解压。将文件名换成实际名称，保留独立的版本目录。

```powershell
$archive = 'ser2mcp-windows-x64-VX.Y.Z.zip'
$expected = (Get-Content -Raw -LiteralPath "$archive.sha256").Trim() -split '\s+', 2
if ($expected.Count -ne 2 -or $expected[1] -ne $archive -or
    $expected[0] -ne (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash) {
    throw '文件名或 SHA-256 不匹配'
}
Expand-Archive -LiteralPath $archive -DestinationPath "$HOME\ser2mcp"
```

在两个文件所在目录执行对应平台的命令。Linux x64 使用 `sha256sum`。

```bash
archive=ser2mcp-linux-x64-VX.Y.Z.tar.gz
sha256sum -c "$archive.sha256" && mkdir -p "$HOME/ser2mcp" && tar -xzf "$archive" -C "$HOME/ser2mcp"
```

macOS ARM64 使用 `shasum`。

```bash
archive=ser2mcp-macos-arm64-VX.Y.Z.tar.gz
shasum -a 256 -c "$archive.sha256" && mkdir -p "$HOME/ser2mcp" && tar -xzf "$archive" -C "$HOME/ser2mcp"
```

确认校验和解压均成功。只安装可信包，`cordis.patch.yml` 中的 `!!js` 路径表达式会由宿主求值。风险与文件访问边界见[安全说明](../SECURITY.md)。

## 2. 安装并启用整个组合包

1. 在解压结果中找到同时包含 `package.json`、`cordis.patch.yml`、程序和 `skills/` 的目录。Linux/macOS 还需确认 `ser2mcp` 可执行。
2. 在 DSH 的**插件 → 添加插件 → 安装第三方插件**中填入该目录的本机绝对路径。例如 `C:\Users\your-name\ser2mcp\ser2mcp-windows-x64-VX.Y.Z`。使用实际路径，勿填 ZIP、下载网址、单个程序或上一级目录。
3. 核对识别到的包名 `dsh-ser2mcp` 和版本，再安装并启用。若宿主提示需要重启，请重启 DSH。
4. 保留原目录。按目录安装时宿主可能保存 `link:` 依赖，移动或清理目录会使下次加载失败。无需再注册 MCP 服务器或复制用户级技能。

组合包包含两行官方组件。建议在**组合包**层面启停。只关闭服务行时，技能行仍可能保留。

| 插件行 | 作用 |
|---|---|
| `mcp-server-ser2mcp` | `@deepseek-ai/dsh-mcp-manager/server` 以 `serverName: ser2mcp` 注册本地 stdio 程序。参数为空，单次工具调用的客户端时限为 600000 毫秒 |
| `ser2mcp-skills` | `@deepseek-ai/dsh-skill-filesystem` 以独立提供方 `ser2mcp-skills` 加载包内 `skills/`。`includeDefaultRoots: false` 只作用于这一个提供方，不会关闭 DSH 其他技能来源 |

两行均通过 profile 的 `baseUrl` 和本包导出定位资源，无需把某个用户的安装路径写进包。程序和技能随目录提供，安装过程无需运行项目提供的构建脚本。

## 3. 验收与使用

- 在 DSH 确认只有一个 `ser2mcp` 服务，连接后可用 14 个工具和 `ser2mcp-usage`、`ser2mcp-file-transfer` 两份技能。DSH 原生工具名形如 `mcp__ser2mcp__uart_available`，实际调用以宿主提供的名称为准。
- 无需硬件即可尝试 `mcp__ser2mcp__uart_available`，给出未打开的端口名，例如 `{"port":"SER2MCP_TEST_UNOPENED"}`。它不会打开设备，正常返回 `ok=true` 和 `result.open=false`。也可用 `mcp__ser2mcp__uart_list_ports` 枚举，`result.ports` 为空数组仍然成功。
- 若能看到 `tools/list`，检查 `outputSchema.title=Ser2McpResponseV1`，错误对象的 `device_error` 应必填且可空。DSH 可能只呈现文本，按其中的 JSON 读取 `ok` 和 `result`。遇到 `MCP_TOOL_ERROR`，若错误消息中有 JSON，核对 `error.code`、`stage`、`written` 和 `device_error`。没有完整回执时不要自动重发。[MCP 接口契约](MCP_CONTRACT.md)
- 600000 毫秒是 DSH 客户端的单次调用预算。排队、打开文件、驱动调用和结果传输均会耗时。长文件先用 `mcp__ser2mcp__uart_send_estimate` 估算并保留余量，按需要设置 `max_duration_ms`。客户端等待超时无法证明写入已经停止。宿主传入 JSON 数值前可能发生舍入，超出 JavaScript 安全整数范围的值应使用能保持精度的客户端。

## 迁移和升级

1. 结束正在进行的串口任务，取完需要保留的数据，关闭端口。记录旧版安装路径和配置，保留回退副本。
2. 检查旧的本地适配包（例如 `@local/dsh-ser2mcp`）、Settings 中的 `ser2mcp` 和自定义补丁。若存在，停用并解除旧注册。仅禁用同名 Settings 条目仍可能占用服务名。按提示重启，确认旧进程已退出。不要直接编辑运行中的 profile 或强杀仍在收发的程序。
3. 若以前手动复制过技能，核实来源并备份，把旧的 `~/.dsh/skills/ser2mcp-usage/` 和 `~/.dsh/skills/ser2mcp-file-transfer/` 移到扫描目录之外。另检查工作区同名技能。较近的作用域可能优先于新组合包，不要误删用户修改或其他项目的技能。仅当确认没有客户端再引用时，才清理旧的手动安装程序。
4. 同名组合包升级时，先在插件管理器中移除旧版本，再从新的固定目录安装并重新验收。回退时先停用并移除新版，恢复原版本的程序与技能，确保始终只有一个同名注册。

**卸载**时同样先完成串口收尾，再停用和移除整个组合包。等待服务退出并确认工具已撤回，最后再删除不再使用的解压目录。若技能仍在，核对其来源和作用域。

## 手动 stdio 接入

仍可遵照[通用客户端示例](../README.md)将 `ser2mcp` 注册为 stdio 服务。将命令设为本平台程序的绝对路径，参数留空。`--list-ports` 只用于命令行枚举，不能传给常驻服务。若需手动安装技能，使用与程序同版本的整个技能目录。该方式与组合包二选一。

## 排查

- `not-a-package` 或 `not-a-bundle` 通常说明选错目录、使用了旧包，或压缩包没有完整解压。
- 连接失败时确认目录仍在、程序架构正确、系统允许执行，且没有同名服务器。可以先在该目录运行 `.\ser2mcp.exe --version` 或 `./ser2mcp --version`。
- 端口访问被拒绝时，Linux 可查阅[串口权限脚本](../scripts/linux-serial-permissions.sh)，Windows 请检查 USB 转串口驱动。安装插件不会自动给设备授权。
- 服务重启后需要重新打开端口。先核对设备状态，不复用旧快照或把之前未确认的操作直接重放。

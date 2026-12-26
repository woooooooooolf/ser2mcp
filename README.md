# ser2mcp

[![CI](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/woooooooooolf/ser2mcp?sort=semver)](https://github.com/woooooooooolf/ser2mcp/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

简体中文 | [English](README.en.md)

ser2mcp 是一个用于 UART 串口通信的本地 MCP 服务器。AI 客户端通过标准输入输出（stdio）接入，可采集开发板启动日志、收发串口命令和发送文件。设备协议由上层应用处理。

## 核心能力

- 多个串口独立工作。在一个端口等待设备启动时，其他端口仍可收发数据。
- 支持 UTF-8 文本和十六进制字节。可等待指定输出，并在匹配后立即回复。
- 后台持续接收数据。长日志可分页读取，缺失的页面可从最近一次接收快照补读，无需重发命令。
- 按路径流式发送本地文件，无需将文件内容写入提示词。支持耗时估算、进度查询和取消。

## 安装与接入

[Releases](https://github.com/woooooooooolf/ser2mcp/releases/latest) 提供 Windows x64、Linux x64 和 macOS ARM64 预编译包及 SHA-256 校验文件，无需安装 Rust。选择以下一种方式接入即可。

### DeepSeek Harness（DSH）

#### 复制安装提示词给 DSH Agent（推荐）

<details>
<summary>从 GitHub Releases 安装</summary>

<!-- dsh-install-release -->
```text
请在当前 DSH profile 安装 ser2mcp。
用 plugin_manager 分页查完 list_bundles，核对已装包、mcp__ser2mcp__* 工具、
同名服务配置（含停用项）及用户和工作区同名技能。冲突、来源不明或无法检查就停止并报告。
只申请单次授权，不删除旧配置、不覆盖文件、不绕过检查。

仅从 https://github.com/woooooooooolf/ser2mcp/releases 获取适合 DSH Host 系统和 CPU 的最新正式包及同名 .sha256。
核对文件名和 SHA-256。校验失败或目标目录已存在即停止并报告。解压到长期保留的独立版本目录。
避开临时目录和不受信任者可写的目录，安装后不移动或删除。
核对 package.json 中的包名 dsh-ser2mcp、发布版本、平台和 engines.dsh，
确认有 cordis.patch.yml、原生程序及两份技能。检查失败或无兼容包即停止并报告，不自制替代包。

用 plugin_manager，action=install_bundle，target 为目录绝对路径，enabled=true。不要另注册 MCP 或复制技能。
查看 application 和可选的 nextStep。若为 restart-required，报告“已登记，待重启”并停止，重启后由我单独验收。
其他未生效情况也停止并报告。

生效后确认仅一个 ser2mcp 服务提供 14 个工具，ser2mcp-usage 和 ser2mcp-file-transfer 均来自该包。
对串口服务只调用 mcp__ser2mcp__uart_available，参数 {"port":"SER2MCP_TEST_UNOPENED"}。
预期 ok=true 且 result.open=false。不操作真实串口。报告版本、目录、结果和未核实项。
```

</details>

<details>
<summary>本地目录安装（已校验并解压）</summary>

将 `<绝对路径>` 替换为已校验并解压的组合包目录，目录中应包含 `package.json` 和 `cordis.patch.yml`。

<!-- dsh-install-local -->
```text
请在当前 DSH profile 仅从已校验的本地目录「<绝对路径>」安装 ser2mcp，不另下载。
用 plugin_manager 分页查完 list_bundles，核对已装包、mcp__ser2mcp__* 工具、
同名服务配置（含停用项）及用户和工作区同名技能。冲突、来源不明或无法检查就停止并报告。
只申请单次授权，不删除旧配置、不覆盖文件、不绕过检查。

若目录为临时目录或不受信任者可写，停止并报告。安装后保留原目录。
核对 package.json 中的包名 dsh-ser2mcp、Host 系统、CPU 和 engines.dsh，
确认有 cordis.patch.yml、原生程序及两份技能。缺失或不兼容即停止并报告。
该目录的组合包已生效且无冲突时，直接验收。

用 plugin_manager，action=install_bundle，target 为目录绝对路径，enabled=true。不要另注册 MCP 或复制技能。
查看 application 和可选的 nextStep。若为 restart-required，报告“已登记，待重启”并停止，重启后由我单独验收。
其他未生效情况也停止并报告。

生效后确认仅一个 ser2mcp 服务提供 14 个工具，ser2mcp-usage 和 ser2mcp-file-transfer 均来自该包。
对串口服务只调用 mcp__ser2mcp__uart_available，参数 {"port":"SER2MCP_TEST_UNOPENED"}。
预期 ok=true 且 result.open=false。不操作真实串口。报告版本、目录、结果和未核实项。
```

</details>

#### 手工安装（备选）

校验并解压平台包，在 **插件 → 添加插件** 中输入组合包目录的绝对路径，安装并启用 `dsh-ser2mcp`。安装后保留原目录。详见 [DSH 接入指南](docs/DSH_INTEGRATION.md)。

### ZCode

在 **设置 → 插件 → 创建 → 添加插件市场** 中输入 `https://github.com/woooooooooolf/ser2mcp`，安装并启用 `ser2mcp`。

### 通用 stdio 接入

校验并解压平台包，将可执行文件的绝对路径填入客户端配置，启动参数留空。以下示例适用于支持 `mcpServers` 的客户端。

```json
{
  "mcpServers": {
    "ser2mcp": { "command": "/absolute/path/to/ser2mcp", "args": [] }
  }
}
```

Windows 下的 JSON 路径示例为 `"C:\\tools\\ser2mcp.exe"`。

## 基本用法

用 `uart_list_ports` 列出串口。采集启动日志时，将下例中的 `COM3` 换成实际端口名（如 `/dev/ttyUSB0`），并按设备要求设置串口参数。

> 以 115200 波特、8N1 打开 COM3，不发送数据。读取启动日志，直到出现 `login:` 或等待满 10 秒。返回日志并关闭串口。

DSH 和 ZCode 插件自动加载 [串口操作](skills/ser2mcp-usage/SKILL.md) 和 [文件传输](skills/ser2mcp-file-transfer/SKILL.md) 两份技能。其他支持技能的客户端可从 `skills/` 目录加载。

## MCP 工具

| 工具 | 用途 |
|---|---|
| `uart_list_ports` | 枚举串口和 USB 设备信息 |
| `uart_open`、`uart_configure`、`uart_close` | 打开、重新配置和关闭串口 |
| `uart_read`、`uart_write` | 读取或发送数据 |
| `uart_exchange` | 写入命令并读取响应 |
| `uart_expect`、`uart_expect_send` | 等待指定输出，或在匹配后自动回复 |
| `uart_available`、`uart_clear` | 查询串口状态和发送进度，或清空接收缓冲与快照 |
| `uart_send_estimate`、`uart_send_file`、`uart_send_cancel` | 估算传输量和耗时、发送文件或取消发送 |

14 个工具的参数、返回值和错误码见 [MCP 接口契约](docs/MCP_CONTRACT.md)。

## 卸载

先结束传输并关闭串口，再按接入方式移除服务。

- 在 **DSH** 中停用并移除整个 `dsh-ser2mcp` 组合包。
- 在 **ZCode** 的插件管理中卸载 `ser2mcp`。
- 使用 **stdio** 时，从客户端配置中删除 `ser2mcp` 条目。

确认没有其他客户端使用后，可删除解压目录和手动安装的技能。

## 编译与测试

- 构建需要 Rust 1.88+ 和 Cargo。完整依赖见 [Cargo.toml](https://github.com/woooooooooolf/ser2mcp/blob/main/Cargo.toml)。
- Linux 需要 libudev 开发包。Debian/Ubuntu 可执行 `sudo apt-get install -y libudev-dev`。
- 脚本测试需要 Python 3.8+，仅使用标准库。

在源码仓库根目录运行以下命令。Windows 可用 `python` 替换 `python3`。

```bash
cargo build --locked --release
cargo test --locked --all-features
cargo test --locked --all-features --example latency_probe
python3 -B -m unittest discover -s scripts -v
```

编译产物位于 `target/release/`。其他检查见 [贡献指南](https://github.com/woooooooooolf/ser2mcp/blob/main/CONTRIBUTING.md)。

## 安全

服务通过本地 stdio 通信，不监听网络端口。客户端可以读写串口，并发送服务进程有权读取的任意普通文件。请限制进程权限，发送前确认目标设备和文件路径。详见 [安全说明](SECURITY.md)。

## 许可证

[MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE)，任选其一。

# ser2mcp

[![CI](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/woooooooooolf/ser2mcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/woooooooooolf/ser2mcp?sort=semver)](https://github.com/woooooooooolf/ser2mcp/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

简体中文 | [English](README.en.md)

ser2mcp 是一个本地 UART 串口 MCP 服务器，把串口枚举、配置、读写、输出匹配和文件发送封装为标准 MCP 工具，供支持 stdio MCP 的 AI 客户端调用。

**请配套使用程序和 SKILL。** 安装发布版时，从同一个平台压缩包取程序和两份技能。试用开发版时，使用本次源码编译的程序和同一提交的 `skills/`。若仓库 `bin/` 仍为 V1.0.2，请勿搭配新版技能。

开发构建与旧版可能显示相同的程序版本号。当前源码的 `tools/list` 中，`outputSchema.title` 为 `Ser2McpResponseV1`，错误对象必须包含可空字段 `device_error`。旧开发版可能仅标题相同。详见 [MCP 接口契约](docs/MCP_CONTRACT.md)。

## 核心能力

- 提供 14 个 `uart_*` 工具，支持多个串口独立并发、运行时重配置、写后读取和按输出 pattern 编排时序
- 后台持续接收，环形缓冲报告数据覆盖。每条连接保留最近一次非空接收快照，支持按页读取、丢失响应补读和断线排尾
- 支持 hex、UTF-8 text 和仅用于返回侧的 text-escaped，适配二进制协议与终端日志
- 通过一次 `uart_send_file` 流式发送本地文件，支持连续 base64、进度查询、估算和取消
- Windows、Linux、macOS 单可执行文件交付，无需安装 Rust 运行时

## 安装与接入

### DeepSeek Harness（DSH）目录安装

#### 复制给 DSH Agent 安装（首选）

从正式版安装时，复制下面的提示词。**V1.0.2 正式包没有 DSH 入口**。试用已校验的本地构建时，展开下方的“本地目录安装”，只复制其中的提示词。

已有旧适配包、同名服务或手动安装的技能时，先看[迁移和升级](docs/DSH_INTEGRATION.md#迁移和升级)。仅需验收时，使用[单独的验收提示词](docs/DSH_INTEGRATION.md#3-验收与使用)。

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

<details>
<summary>本地目录安装（已校验并解压到固定目录）</summary>

将 `<绝对路径>` 换成包含 `package.json` 和 `cordis.patch.yml` 的目录绝对路径。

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

1. 按 [DSH 接入指南](docs/DSH_INTEGRATION.md) 检查冲突、校验并解压。保留同时含 `package.json`、`cordis.patch.yml`、原生程序和 `skills/` 的目录。
2. 在 DSH 侧栏打开**插件**，点击**添加插件**，也可从旁边的箭头选择**安装第三方插件**。输入上一步目录的绝对路径，确认 `dsh-ser2mcp` 并启用整个组合包。
3. 启用后按指南[验证安装](docs/DSH_INTEGRATION.md#3-验收与使用)。若提示需要重启，先重启再验收。不要移动解压目录、重复注册服务或另装技能。

### 通用 stdio 接入

预编译包面向 Windows x64、Linux x64 和 macOS ARM64。可从 [Releases](https://github.com/woooooooooolf/ser2mcp/releases) 下载对应平台的程序。若已通过 DSH 组合包启用同名服务，跳过此节。

**从源码构建（可选）**

需要 Rust 1.88 或更高版本。下列命令生成独立的 stdio 程序。构建可供 DSH 安装的目录包请按源码仓库中 `CONTRIBUTING.md` 的“DSH 目录安装验收”操作。

```bash
git clone https://github.com/woooooooooolf/ser2mcp.git
cd ser2mcp

# Debian/Ubuntu 构建依赖；Windows/macOS 跳过
sudo apt-get install -y libudev-dev

cargo build --locked --release
target/release/ser2mcp --list-ports
```

不带参数运行 `ser2mcp` 即进入 MCP stdio 服务模式。通用客户端配置：

```json
{
  "mcpServers": {
    "ser2mcp": {
      "command": "/absolute/path/to/ser2mcp",
      "args": []
    }
  }
}
```

Windows 路径示例：`"command": "C:\\tools\\ser2mcp.exe"`。日志写入 stderr，可用 `RUST_LOG` 调整级别，默认 `info`。

### ZCode 插件市场安装

**安装前先核对版本。** 从仓库或本地副本安装时，请确认[三平台程序和 SKILL 已同步](https://github.com/woooooooooolf/ser2mcp/blob/main/docs/RELEASE.md)。同步完成前请用上面的 stdio 配置。

仓库根目录的 `marketplace.json` 提供 ZCode 插件市场，插件清单位于 `.zcode-plugin/plugin.json`。在 ZCode 中打开 **设置 → 插件**，点击右上角 **创建 → 添加插件市场**，输入完整仓库地址 `https://github.com/woooooooooolf/ser2mcp`，然后安装并启用 `ser2mcp`。

安装后会自动加载全部 `uart_*` MCP 工具和仓库内的两个 SKILL。调用 `uart_list_ports` 验证；成功时查看 `result.ports`（V1.0.2 为 `ports`），空数组表示当前没有可枚举串口。离线安装时，只将已核实同步的插件目录作为本地市场源。

仓库的 ZCode 清单中 `timeoutMs=90000`。如果宿主将其用于单次调用，按 115200、8N1、无片间等待传输 1 MiB 的原始数据约需 91 秒，Base64 约需 123 秒，均超过预算。先用 `uart_send_estimate` 核对并预留时间。不同宿主的超时行为需实测。

## 工具

| 工具 | 用途 |
|---|---|
| `uart_list_ports` | 枚举串口名称、类型与 USB 描述 |
| `uart_open` / `uart_configure` / `uart_close` | 打开、运行时重配置和关闭端口 |
| `uart_write` | 只发送数据，不等待回复 |
| `uart_read` | 等待输入、续取下一页或按快照 ID 和字节偏移重读 |
| `uart_exchange` | 在同一连接内连续完成写入与 idle 收尾读取 |
| `uart_expect` | 可选发送数据，并等待输出出现指定 pattern |
| `uart_expect_send` | 命中 pattern 后立即发送 reply |
| `uart_available` / `uart_clear` | 查询设备状态、接收快照、溢出与发送进度，或清空缓冲和快照 |
| `uart_send_estimate` | 无需打开串口，估算文件发送字节数和耗时 |
| `uart_send_file` / `uart_send_cancel` | 同步阻塞地流式发送本地文件；请求取消仍在进行的传输 |

除 `uart_list_ports` 和 `uart_send_estimate` 外，其余工具都需要 `port`。端口名（如 `COM3`、`/dev/ttyUSB0`）就是句柄。

## 多串口并发

同一服务实例内，`COM3` 等待设备启动标记或发送文件时，`COM4` 可以同时收发、配置和关闭。宿主需要支持并发调用。使用当前源码构建的程序，或检查 `initialize` 返回的 `instructions` 是否声明不同串口可独立并行。`Ser2McpResponseV1` 只标识返回结构。避免用多个别名操作同一个物理端口。

| 操作 | 在目标连接上的行为 |
|---|---|
| 读取与快照重读、写入、交换、匹配及自动回复、配置、文件发送 | 按实际入队顺序独占执行。交换的写入和读取之间、文件分片之间都不会插入另一笔普通 I/O |
| `uart_available`、`uart_clear`、`uart_send_cancel` | 绕过队列。清空会丢弃快照和实时未读数据。取消发送只作用于当时的活动文件 |
| `uart_close` | 先中止本连接的等待者并请求取消活动发送，再等待已提交的驱动操作和读线程退出。回收完成前同名重开返回 `port_closing` |

每次打开都会创建新队列。请求 ID、发送顺序和响应顺序都不能代替实际入队顺序。需要先配置再写入时，先等配置结果并核对。`timeout_ms` 从轮到本次接收并完成可选发送后计时。宿主超时还应预留排队、驱动调用和结果传输时间。各端口仍共享进程资源和 stdio 通道，无法保证硬实时响应。

## MCP 接口契约

所有 14 个工具都提供 `inputSchema`、`outputSchema` 和操作提示。新版调用方先检查 JSON-RPC 协议错误，再读取 MCP 工具结果的 `structuredContent`。详见 [接口定义、示例和错误码](docs/MCP_CONTRACT.md)。

| 工具返回 | 含义 | 下一步 |
|---|---|---|
| `isError=false`，`ok=true` | `result` 包含业务结果 | 检查 `reason`、`matched`、`read_error` 及实际进度 |
| `isError=true`，`ok=false` | `error` 包含结构化错误 | 用 `code` 判断原因，`stage` 定位步骤，`field` 定位参数 |

例如 `uart_list_ports` 成功时返回 `{"ok":true,"result":{"ports":[]}}`。下文的业务字段均相对于 `result`，失败字段相对于 `error`。未知工具和格式错误的协议请求仍走 JSON-RPC。

参数区分大小写，使用小写枚举。未用参数直接省略，禁止多余字段或显式 `null`。`uart_configure` 至少提供一项设置。十六进制每个分组必须独立包含完整字节，`0x1 0x2` 会被拒绝。读取指定快照时只传 `port`、`snapshot_id`、`offset` 以及可选的 `limit_bytes`、`read_mode`。

## AI 使用指南

仓库内含两个通用 Agent Skills：

- [`ser2mcp-usage`](skills/ser2mcp-usage/SKILL.md)：串口交互工具的完整参数、选择、编码、完成判定、缓冲与故障处理
- [`ser2mcp-file-transfer`](skills/ser2mcp-file-transfer/SKILL.md)：文件工具的完整参数、发送授权、估算、接收端准备、EOF、取消和端到端对账

DSH 组合包和 ZCode 插件均会加载这两份 SKILL。Claude Code、Codex 等 Agent 可把 `skills/` 挂载到各自的技能目录。

最重要的语义边界：

- `uart_read` 和 `uart_exchange` 的 `max_bytes` 触发收尾，`limit_bytes` 限制每页返回的原始字节数。超过一页时用 `uart_read` 续取
- 打开、配置和查询状态均返回 `input_discarded` 与 `discard_error`。默认要求清除驱动输入。清除失败时连接仍可用，但应先检查残留数据，避免用历史提示触发自动回复。
- stdio 每个 JSON 请求最多 16 MiB，含行尾。工具数字参数按原文精确判断整数，接受范围内的 `1.0`、`1e2` 和完整无符号 64 位值。客户端需要避免在发送前舍入
- `read_timeout_ms` 配置驱动超时。Windows 打开和重配置时，写总超时常量取该值，读兜底取 `min(该值, 100)` 毫秒。0 表示立即读且不设写总时限。等待命令回复请设置读取或匹配工具的 `timeout_ms`
- `reason="idle"` 只表示字节流静默，不表示命令已完成；有提示符或结束标记时使用 `uart_expect`
- `uart_exchange` 会返回调用前已有的历史缓冲，但只有观察到本次写入后的新上行数据，才允许按 idle 或字节阈值收尾
- `uart_read` / `uart_exchange` 的 `new_data_observed` 表示调用后是否观察到新上行数据；`pending` 表示返回快照中仍有未读缓冲。`pending=false` 不证明设备之后不会继续输出，也不代表命令完成
- `uart_read` / `uart_exchange` 的 `timeout` 和 `device_error` 可能带空数据，也可能带有部分输出
- `matched=true` 只证明 pattern 按所选的原始字节/忽略 ANSI 语义在匹配范围内命中，不代表设备事务成功；终端用提示符/输出标记，AT 或无回显 MCU 用状态码/事务标识，二进制协议用帧字段与校验
- `uart_expect.match_scope="buffer"`（默认）允许历史未读数据参与匹配。使用 `"new"` 时，以轮到本连接执行后、可选发送前记录的字节位置为起点匹配新数据。对开启输入回显的终端，关闭回显或使用完整 pattern 不连续出现在命令文本中的输出锚点
- pattern 默认按原始字节匹配；彩色终端中可显式设置 `ignore_ansi=true`，让匹配跳过常见 CSI、OSC 等 ANSI 控制序列。该选项不修改原始缓冲或返回数据，二进制协议不要启用
- 两个 expect 工具在同一次等待中增量匹配分片输入。无需反复发送命令或切成多次短等待。清空、消费和覆盖会改变有效范围，必要时重新扫描。检查 `overflow_delta` 和 `overflow_total`，被覆盖的数据不能恢复。
- 两个 expect 工具在 `timeout_ms=0` 时只检查本次探测开始时已有且仍保留的字节。正超时以服务端观察时间为准。超时后才观察到的匹配不会触发回复。若命中后回复写入失败，请检查错误中的已消费、已写入信息和设备状态，避免重复触发
- `uart_expect_send.newline` 作用于 `reply`；终端回复可传 `reply_mode="text"` 和 `newline="crlf"`，不需要把行尾嵌入 reply 文本
- `uart_expect` 默认截取到命中标记末尾。标记可能位于后续页，`matched` 针对完整匹配范围。标记之后的字节留在实时缓冲区
- 带参数工具的未知字段会报错，不再静默忽略；`buffer_size` 只能在 `uart_open` 时设置，需调整时先关闭再重新打开端口
- `uart_list_ports` 中相同 USB serial 的多个 COM 项可能是同一芯片的多个串口实例；不能只凭 serial 合并，应按端口名与功能确认
- 旧请求不会自动转入同名新连接。`uart_close` 返回 `closed=true` 后，须显式调用 `uart_open` 才能继续使用该端口
- `overflow_delta > 0` 表示环形缓冲已有数据被覆盖，当前读取结果存在缺口
- `uart_send_file` 的 overflow 是返回时快照；返回后用 `uart_available` / `uart_read` 再确认最新 `overflow_total`，0 不代表最终无溢出
- `uart_send_file` 同步返回。`max_duration_ms` 从传输开始计时，片内每次写入前也会检查。文件发送按当前帧格式分段，每次写入预计线时长目标为 25 毫秒和剩余时间的较小值，最少一个字节。到期后停止继续提交，返回 `reason="duration_limit"` 和进度。单字节线时长、阻塞中的读取、写入或刷新都可能使总耗时超过时限
- `gap_ms` 只在相邻两个非空输出片之间等待。估算按 8N1，`est_time_ms = floor(est_sent_bytes × 10000 / baudrate) + max(est_chunks - 1, 0) × gap_ms`。Base64 的收尾换行可能自成一片。片内的驱动分段不增加片数和间隔
- 文件发送前应让对端在打开目标文件、完成 tty 模式切换后、紧邻接收命令前输出独立就绪标记，`uart_expect` 命中后再发送；不要在接收命令的 `uart_write` 返回后立刻推流
- 文件发送的 `sent_bytes` 统计驱动已接受的字节，`chunks` 统计完整写入并成功刷新（flush）的分片。发送错误时先通过 `uart_available` 查看进度，再与对端核对，避免盲目重发
- 最后一片成功刷新并通过源文件长度和结尾检查后，若没有读线程故障，`reason="completed"` 不会被迟到的时限或取消改变。取消请求的回执不证明发送已停。端到端完整性必须用对端长度和解码后哈希确认
- 大输出或文件对账让板端只返回 `wc -c` 与 `sha256sum`（不可用时 `md5sum`）摘要，不要把完整内容读进 Agent 上下文

## 分页、补读与断线

`uart_read`、`uart_exchange`、`uart_expect` 和 `uart_expect_send` 的 `limit_bytes` 默认 8192，范围为 1 到 1048576。普通读取满足收尾条件时截取整批内容。两个 expect 默认截取到模式末尾，`consume=false` 则不截取。所有偏移和长度都按原始字节计算。

例如一次 `uart_exchange` 收到 12000 字节。第一页返回 `offset=0`、`bytes=8192`，以及 `snapshot` 对象。若其 `id` 为 `123-4`，可在**同一个服务进程、同一条连接**上取剩余 3808 字节。

```json
{"port":"COM3","snapshot_id":"123-4","offset":8192,"read_mode":"hex"}
```

- 以上是 `uart_read` 的参数。正常续取也可只传 `port`。有余页时优先返回快照数据，在线时 `reason="page"`，断线时 `reason="device_error"`。两种情况都按偏移检查数据，续读不会访问设备或再次发送。新 exchange 和两种 expect 在此期间报 `code="snapshot_pending"`，不会发命令。
- 每个端口只保存最近一次非空捕获，单页或末页也能重读。需要恢复能力时，发命令前记下 `uart_available.snapshot.id`。丢失首响应后先检查 ID 是否变化，并核对 `source` 和 `total_bytes`。未命中、空超时或 `consume=false` 会保留旧 ID，不能据此推断本次匹配或写入是否成功。确认属于本次操作后，从本地缺失的首个字节开始，按 `offset + bytes` 继续至 `total_bytes`。`next_offset` 表示服务器已返回过的连续长度，不能跳过未交付字节。过期 ID 或越界位置返回 `code="invalid_snapshot"`，不会改读实时数据。
- `buffered_bytes` 等于 `snapshot.remaining_bytes` 加实时缓冲未读量，可能超过 `buffer_size`。首次捕获结算 `overflow_delta`，续页和重读该字段为 0。快照内的 `overflow_delta` 和 `overflow_total` 保留捕获时的计数，不能逐页相加。
- `read_mode="text"` 按页判定，切开 UTF-8 时可能退回 `mode="hex"`。双向控制字符、零宽空格、字连接符和 BOM 也会使当页回退为 `hex`，`text-escaped` 将它们按 UTF-8 字节转为 `\xNN`。需要精确还原时，逐页解码 hex 再按偏移拼接。匹配仍使用完整模式，返回的 `pattern` 只预览前 256 个 UTF-8 字节，另有 `pattern_truncated` 和解码后的 `pattern_bytes`。
- 新的非空捕获、清空、关闭或进程退出使旧快照失效。`uart_clear` 会同时丢弃实时未读字节和快照，返回的 `cleared` 只计被丢弃的未读字节。匹配后回复失败时，使用错误结果中的 `snapshot` 找回前缀，避免重复触发。

**断线后先取回数据，再关闭。** 读线程报告致命错误会唤醒等待和文件分片间隔。检查 `reason="device_error"`、`read_error`、`written` 或发送进度，`open=true` 只说明会话还在。已知断开时新写入及重配置会被拒绝，等待中的自动回复停止。普通读取和已写出的交换仍可带回尾部。用 `uart_read` 取完余页和需要的尾数据。`draining=true` 表示挂断尾字节仍在入环，即便此刻读空也不能视为结束。确认同一故障会话的 `draining=false` 且 `pending=false` 后停止等待。检查连接，关闭旧会话后再显式打开。

## 取消、连接与发送进度

- `uart_send_file` 先绑定连接并排队，轮到它时才打开源文件。文件准备期间 `send.active=false`，保留上一笔进度。`max_duration_ms` 不含排队和打开时间。估算与发送在每个服务实例内共享 8 个文件准备名额。已经进入系统调用的打开任务即使被取消，也要到实际结束时才释放名额。用 `expected_raw_bytes` 核对排队期间文件长度是否改变。
- 收到 MCP `notifications/cancelled` 会中止相应请求的排队、输入等待和未触发的自动回复。`uart_close` 也会唤醒该端口正在等待的请求。已提交的驱动写入无法撤回，正在发送的文件会在检查点退出。客户端超时不保证服务端收到取消，取消后也可能收不到结果。先核对设备状态，避免重复发送。
- `uart_expect` 和 `uart_expect_send` 在发送前检查模式长度，解码后必须为 `1..=min(65536, buffer_size)` 字节。忽略 ANSI 匹配时，实际输出还可能包含额外的控制字节。
- 所有工具执行错误都包含 `code`、`stage`、`message`、`field`、`written`、`consumed_bytes`、`chunks`、`snapshot` 和 `device_error`。无对应信息的可空字段会返回 null。驱动报 `write_failed` 或 `flush_failed` 时，已观察到的读线程断线会同时出现在 `error.device_error`。例如 `uart_exchange` 的 `stage="read", written=2` 表明驱动已接受 2 字节，读阶段失败。写入量不等于对端确认量。缺少工具结果时不要自行推测进度。
- 发送稳定文件时，建议把 `uart_send_estimate.file_size` 传入 `uart_send_file.expected_raw_bytes`，包括 base64 模式。打开时长度不符会在发送前拒绝。发送范围限于本次打开时的原始长度，提前 EOF 或检查时发现长度变化会报错。`stage="prepare"` 时上一次进度保持不变，传输中失败时 `written` 和 `chunks` 记录累计输出量与已刷新片数。等长改写仍需靠对端哈希发现。板端若按长度接收，先安排接收超时与终端恢复。

在 Rust 异步应用中可用 `open_configured`、`available_async`、`clear_async` 和 `close_cancellable`，把同步驱动、状态采样与回收移出 Tokio 工作线程。`open`、`available` 和 `clear` 仍是同步方法。

Rust 调用方通过 `manager.request(port, cancel)?` 取得一次性的 `PortRequest`，再调用其读写、匹配、配置或发送方法。用 `page_size(PageSize::try_from(n)?)` 设置页大小，用 `read_snapshot(id, offset)` 重读。无需取消时可传 `Default::default()`。示例见 [loopback](https://github.com/woooooooooolf/ser2mcp/blob/main/examples/loopback.rs)。

## 辅助客户端与条件执行（仅源码仓库）

平台压缩包不含 `scripts/mcp_cli.py`。以下命令在对应版本的源码仓库根目录运行。

`scripts/mcp_cli.py` 按列表顺序逐一执行动作。要让多个端口并行，请使用支持并发请求的 MCP 客户端。辅助脚本的接收动作可以设置 `"follow_pages": true`，例如 `{"tool":"uart_read","follow_pages":true,"args":{"port":"COM3","limit_bytes":4096}}`。默认只打印一页。开启后在同一进程内按偏移读至这次快照末尾，每页一行 JSON，续页标为 `uart_read`。不会追读下一批实时数据。每页单独计时，工具失败或分页异常会中止后续动作。脚本会预检 `Ser2McpResponseV1`、必填错误字段和 `args` 数字的整数精度，具体参数范围由服务在每次调用时校验。

调用方式为 `python -B scripts/mcp_cli.py <程序路径> '<动作数组 JSON>'`。动作的 `require` 由脚本检查，放在 `args` 外面。两个 expect 默认要求 `matched=true`，`uart_send_file` 默认要求 `reason="completed"`。不满足条件时返回 `error.code="require_failed"`，保留 `error.result` 和写入进度，停止续页及后续动作，退出码为 1。普通读取仍可取回超时或断线数据。需要明确等待超时时设 `"require":{"reason":"timeout","read_error":null}`。

示例假设设备收到 `ARM` 后返回完整的 `\r\nREADY\r\n`，然后才接受 `GO`。匹配按字节查找，单独使用 `READY` 也会命中 `NOT_READY` 或 `ALREADY`。请替换为获准的端口和实际协议。脚本会先检查工具契约及全组结果条件。当前动作已提交的写入无法撤回，包括 `uart_expect_send` 的即时回复。条件只在首个结果上检查。详见 [MCP 契约与脚本行为](docs/MCP_CONTRACT.md)。

<!-- cli-guard-example -->
```json
[
  {"tool":"uart_open","args":{"port":"COM3"},"require":{"input_discarded":true,"read_error":null}},
  {"tool":"uart_expect","args":{"port":"COM3","data":"ARM","mode":"text","pattern":"\r\nREADY\r\n","pattern_mode":"text","match_scope":"new","read_mode":"text-escaped","timeout_ms":5000},"follow_pages":true,"require":{"read_error":null,"overflow_delta":0}},
  {"tool":"uart_write","args":{"port":"COM3","mode":"text","data":"GO"}},
  {"tool":"uart_close","args":{"port":"COM3"}}
]
```

## 验证与开发（仅源码仓库）

以下 Cargo 命令、示例与测试需要源码仓库中的 `Cargo.toml`、`examples/` 和测试文件。

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo test --locked --all-features --example latency_probe
python3 -B -m unittest discover -s scripts -v
cargo doc --locked --no-deps
```

Python 单测只用标准库，Windows 可将 `python3` 替换为 `python`。

Linux 上普通 `cargo test` 还会运行内核 PTY 挂断、3 MiB stdio 交换与软件回环测试。先生成 `target/debug/ser2mcp` 再运行脚本测试，可额外验证 CLI 多页读回与错误后停止写入。这些用例不接触物理设备。

分片匹配的本地基准不访问设备。可在源码目录运行 `cargo test --release --locked --lib ring::benchmark::fragmented_stream -- --ignored --exact --nocapture --test-threads=1`。源码中的 `docs/MATCHING.md` 说明各项指标。

`latency_probe` 会清除旧输入并发出 Linux Shell 命令。仅在确认设备和授权后运行。普通、`bench` 和 `benchw` 三种模式都必须显式提供端口。先用 `cargo build --locked --release` 编译服务，探针会打印所选程序路径及版本，核对工具契约与连接状态后再写入。驱动未确认丢弃旧输入时停止测量。超时和仅回显会计数并继续采样，检测到溢出、设备故障或快照余页就停止发送。`benchw` 在单次写入计时之外查询连接状态。

另可使用真实硬件进行 TX-RX 回环测试。

```bash
cargo run --locked --release --example loopback -- --list
cargo run --locked --release --example loopback -- COM3 115200
```

Linux 无权打开 `/dev/ttyUSB0` 时，从需要串口权限的普通用户账户运行 `sudo sh scripts/linux-serial-permissions.sh`，然后注销并重新登录。Windows 枚举不到端口时，检查 CH340、CP210x 等 USB 转串口驱动。

## 安全

ser2mcp 会把串口读写和本地文件发送能力交给 AI 客户端。`uart_send_file` 可以读取 ser2mcp 进程有权访问的任意普通文件并经串口发出，服务端不限制目录。请使用权限受限的账户运行，只连接可信设备，并在发送文件前确认路径与目标设备均在用户授权范围内。完整说明见 [SECURITY.md](SECURITY.md)。

## License

MIT OR Apache-2.0（见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)）

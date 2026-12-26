---
name: ser2mcp-file-transfer
description: 使用 ser2mcp 经 UART/COM 串口发送本地文件或固件。用于 uart_send_estimate、uart_send_file、uart_send_cancel，选择 text/base64、chunk_size/gap_ms 与可选 max_duration_ms，准备 Linux tty 接收端，处理 EOF/取消/设备断开，并用对端长度和哈希验证完整性。
---

# ser2mcp 文件传输

## 确认服务能力

**在 DeepSeek Harness（DSH）中**，若工具清单使用 `mcp__ser2mcp__` 前缀，下文的文件工具分别对应 `mcp__ser2mcp__uart_send_estimate`、`mcp__ser2mcp__uart_send_file` 和 `mcp__ser2mcp__uart_send_cancel`。核对进度用 `mcp__ser2mcp__uart_available`。只给工具名加一次前缀，参数不变。其他宿主按其实际清单调用。

若 DSH 只呈现文本，解析其中的 JSON，检查 `ok`、`result.reason` 和进度。`MCP_TOOL_ERROR` 的消息若含 JSON，查看 `error.code`、`error.written`、`error.chunks` 和 `error.device_error`。缺少回执时先查状态并与对端核实，不自动重发。

能查看当前连接的 `tools/list` 时，确认所需工具的 `outputSchema.title` 为 `Ser2McpResponseV1`，错误对象声明下文九个必填字段，其中 `device_error` 允许字符串或 null。缺少该字段的同名旧开发程序须使用配套 SKILL。`isError=false`、`structuredContent.ok=true` 时从 `structuredContent.result` 读取业务字段。下文省略 `result.` 前缀。检查 `reason` 和两端实际进度，不能只看 `ok`。

`isError=true`、`structuredContent.ok=false` 时读取 `structuredContent.error` 的 `code`、`stage`、`message`、`field`、`written`、`consumed_bytes`、`chunks`、`snapshot` 和 `device_error`。协议错误、超时或取消也可能没有工具结果。收到错误时先核对设备，不自动重发。

V1.0.2 正式发布的预编译程序没有该输出契约，业务字段直接在 `structuredContent`，不接受 `expected_raw_bytes`，也没有接收分页。使用旧程序时请使用配套发布包的 SKILL，确保源文件稳定，避免在文件准备期间关闭重开。不要仅凭版本号判断能力。

当 `tools/list` 中 `uart_read` 有 `limit_bytes` 时，两个 expect 的匹配前缀也会分页。请同时遵循以下规则。

- 就绪和退出标记用 `matched` 判断，核对 `read_error` 与溢出。长前缀中标记可能不在第一页。`snapshot.remaining_bytes>0` 时先用 `uart_read` 补完前缀，避免下个匹配返回 `snapshot_pending`。用 `snapshot_id` 和 `offset` 重读丢失的日志页，不能用重发文件来恢复日志。补读页的顶层 `overflow_delta` 固定为 0，需要检查 `snapshot.overflow_delta`。丢失就绪调用结果时，不可只凭日志快照推断 `matched`、读错或写入进度并开始推流。
- `reason="device_error"` 表示传输过程中读线程异常退出。若准备时设备已断开，检查 `error.code="device_disconnected"`。文件发送在分片间等待也会被唤醒，已提交的写入不能撤回。核对 `sent_bytes`、`chunks`、`device_error` 和 `uart_available.send`。先排空需要保留的快照和断线尾部，待 `uart_available` 同时显示 `draining=false` 和 `pending=false` 后，再关闭并检查设备。
- 文件发送不会消费串口上行。`uart_clear` 会使已保留的接收快照失效并丢弃活动缓冲，不能用来复位板端接收器。

**DSH 安装验收无需打开串口。** 确认只有一个 `ser2mcp` 服务，提供 14 个工具，两份技能均来自当前组合包。对串口服务只调用 `mcp__ser2mcp__uart_available`，参数为 `{"port":"SER2MCP_TEST_UNOPENED"}`。预期 `ok=true` 且 `result.open=false`。不要操作真实串口、访问待传文件或发送接收命令。未显示的清单项标为未核实。仅验收安装时，到此停止，不执行下方设备示例。

## 5 步最小流程

仅在用户已授权将指定文件发往指定设备、确认端口与协议后使用。本例用于受控的 Linux 串口环境。先确认对端具备所需命令，且接收器异常退出时后续字节不会进入交互式 Shell。未满足时请改用失败后仍独占输入的专用接收器。设备自有协议的收尾、重试和校验按设备定义执行。

1. `uart_send_estimate {path: "C:/tmp/fw.bin", mode: "text", chunk_size: 256, baudrate: 115200}`。记下原始 `file_size` 与线上 `est_sent_bytes`。
2. 将下文的接收命令按实际长度和时限填好，作为 `uart_expect` 的 `data`。使用 `mode="text"`、`newline="lf"`、`pattern="SER2MCP_RX_READY"`、`pattern_mode="text"`、`match_scope="new"`。等待 `matched=true`、`overflow_delta=0`、`read_error=null`，核实就绪标记并取完快照余页。
3. 只调用一次 `uart_send_file`，参数与估算保持一致，`expected_raw_bytes` 填原始 `file_size`。按下文规则选择 `max_duration_ms`。
4. 先核对 `reason` 和 `sent_bytes`。用 `uart_expect {port: "COM3", pattern: "SER2MCP_RX_EXIT", pattern_mode: "text", match_scope: "buffer", read_mode: "text-escaped"}` 取回状态和临时文件名。退出标记可能已经到达。中断后只读状态，确认接收器已退出前不要向同一串口写入。
5. 确认接收完整后核对对端长度及解码后哈希。检查 `uart_available.overflow_total` 并回收连接。若发生断线，先取回所需的快照和尾部。

## 必须遵守

- 先确认用户授权把指定本地文件发送到目标设备。`path` 可指向 ser2mcp 进程有权访问的任意普通文件，服务端不限制目录。
- 只发送稳定文件，必要时使用不会被其他进程改写的副本。把 `uart_send_estimate.file_size` 作为 `expected_raw_bytes` 传入，base64 也传编码前长度。若板端按线上长度接收，原始模式用该值，Base64 用包括换行的 `est_sent_bytes`。串口输出不能替代用户授权。
- 先调用 `uart_send_estimate`，向用户说明预计字节数和耗时，再调用一次 `uart_send_file`；不要循环调用 `uart_write`。
- `uart_send_file` 只在 MCP 请求中传递文件路径，由服务端读取并分片发送；单条 stdio 输入消息 `16 MiB` 限制不是文件总大小上限，不要把文件内容嵌入工具参数。
- `uart_send_file` 默认同步阻塞至结束。预计为长传输（例如至少 30 秒）或宿主并发能力未知时，根据估算显式设置 `max_duration_ms` 并为宿主超时留出余量。不要把取消或短时限当作常规分段机制。
- 根据对端缓冲能力选择 `chunk_size`，不确定时从默认值 256 开始；无流控时宁小勿大。
- 把 `reason` 解释为服务器端结束状态，不解释为对端完整接收。
- 传输完成后在对端核对字节数和解码后哈希；只有对账一致才能确认端到端完整性。
- 大输出只读取板端 `wc -c` 与 `sha256sum`（不可用时 `md5sum`）结果，不要把接收文件或完整日志读进 Agent 上下文。
- `uart_send_file` 返回后立即调用 `uart_available` 或 `uart_read`，以最新 `overflow_total` 确认上行缓冲是否覆盖；发送返回中的 0 不是最终无溢出证明。
- ser2mcp 不主动发送 EOF。开始发送前先确定对端按长度结束，还是需要调用方另发 EOF。
- 准备对端时先让它在 tty 模式切换后、紧邻接收命令前输出独立的就绪标记，并用 `uart_expect` 命中后再发送文件；只调用 `uart_write` 后立刻发送会与板端执行 `stty`/进入接收命令竞态。

## 执行流程

1. 确认本地 `path`、目标 `port`、文件用途和用户授权范围。
2. 确定对端接收方式：
   - 对端可按确定长度读取时，按下文示例为 `dd` 设定实际线上长度及超时，无需 EOF。
   - 对端使用 icanon `cat`：可用 base64，并在发送后另发 `\x04` 结束输入。
   - 对端需要原始二进制：先关闭 tty 字节转换和回显，例如 Linux 使用 `stty raw -echo`；BusyBox 的 `raw` 不保证关闭 echo。
3. 调用估算：

   ```text
   uart_send_estimate {path, mode?, chunk_size?, gap_ms?, baudrate?}
   ```

4. 准备对端接收并等待它输出就绪标记，再调用一次：

   ```text
   uart_send_file {port, path, expected_raw_bytes?, mode?, chunk_size?, gap_ms?, max_duration_ms?}
   ```

5. 必要时单独发送 EOF，或等待按长度接收结束。发送中断时 `dd` 可能仍在等待剩余字节。在确认其退出前不要向同一串口发送对账或恢复命令，避免将命令写入文件。
6. 检查返回状态，并在对端核对长度和哈希。

## 完整参数清单

各工具只接受本行列出的字段，参数不会从相似工具继承；未知字段会被拒绝。

| 工具 | 必填字段 | 可选字段 |
|---|---|---|
| `uart_send_estimate` | `path` | `mode`, `chunk_size`, `gap_ms`, `baudrate` |
| `uart_send_file` | `port`, `path` | `expected_raw_bytes`, `mode`, `chunk_size`, `gap_ms`, `max_duration_ms` |
| `uart_send_cancel` | `port` | 无 |

`uart_send_estimate` 不需要 `port`，其 `baudrate` 只参与耗时估算；`uart_send_file` 使用已打开端口的实际波特率，不接受 `baudrate`。

`port` 和 `path` 不得为空白或含 NUL。参数严格区分大小写，使用原生类型。未知字段或显式 `null` 会得到 `invalid_argument`，未用字段直接省略。`uart_send_estimate.baudrate` 与打开端口一致，范围为 50 到 4000000。长度和时间均用整数，`expected_raw_bytes` 和 `max_duration_ms` 属于无符号 64 位整数。

## 选择发送参数

| 参数 | 选择规则 |
|---|---|
| `expected_raw_bytes` | 可选，0 到 18446744073709551615，传估算的 `file_size`。打开文件时长度不符会在第一片写入前拒绝。 |
| `mode="text"` | 原样发送文件字节。适合原始二进制或对端按长度接收；不要把名称理解为 UTF-8 转码。 |
| `mode="base64"` | 连续编码整个文件，padding 仅在 EOF；每 76 字符换行，末尾补 `\n`。适合文本安全通道或 icanon 行缓冲。 |
| `chunk_size` | 原始文件分片大小，默认 256，范围 `1..=1 MiB`。应不大于对端可安全接收的缓冲；base64 输出约为原始数据的 1.34 倍并含换行。 |
| `gap_ms` | 只在相邻非空输出片之间等待的毫秒数，末片之后不等待。默认 0，最大 60000。仅在设备处理能力低于串口持续输入速率时增加。 |
| `max_duration_ms` | 可选，1 到 18446744073709551615 毫秒。默认不限制。到期后停止提交新的写入，可能返回不足一片的进度。 |
| `baudrate` | 只用于估算，默认 115200；应与实际串口波特率一致。 |

工具参数按十进制原文精确判断整数。`1.0` 和 `1e2` 可用，非整数会被拒绝。大整数使用能保留完整有效位的客户端。DSH 等 JavaScript 宿主可能在发送前舍入超过 `2^53 - 1` 的整数，无法保证精度时不要用这些值进行长度对账。stdio 的 JSON 请求每行最多 16 MiB，含行尾。

耗时按 8N1 估算，`est_time_ms = floor(est_sent_bytes × 10000 / baudrate) + max(est_chunks - 1, 0) × gap_ms`。`est_chunks` 按非空输出片计。Base64 收尾的补位或换行可独立成片，空文件和单输出片均无等待。

`max_duration_ms` 从活动传输开始计时。宿主超时还需预留排队、打开文件和返回时间。每个服务实例最多同时准备 8 个文件，已取消的打开操作实际结束后才释放名额。文件发送即使未设时限也分段提交驱动，每次写入前检查时限、取消和断线。每段按波特率及帧宽估算，目标为 25 毫秒与剩余时限的较小值，最少一字节。低波特率、文件读取、流控、驱动写入和刷新可令调用超出时限，无法强制中断。

Windows 的 `read_timeout_ms` 同时设置驱动写总超时常量和不超过 100 毫秒的读兜底。设为 0 时立即读且不设写总时限。不要用它代替传输时限。

1 MiB 文件在 115200、8N1、`gap_ms=0` 下，text 估算约 91 秒，base64 约 123 秒，另需预留刷新和调度时间。DSH 组合包设置 `toolCallTimeoutMs=600000`。长传输仍须计入排队、文件准备和驱动时间。仓库的 ZCode 清单设置了 `timeoutMs=90000`。若宿主将它用作单次调用时限，两种传输都超出预算。先核对宿主配置和 `uart_send_estimate`。

长传输的时限选择：先用 estimate 取得 `est_time_ms`。若宿主工具超时已知，先确保它大于完整传输估算；`max_duration_ms` 可从 `max(est_time_ms × 1.5, est_time_ms + 30000)` 起步，并至少给宿主保留 5–10 秒返回余量。若宿主超时容不下估算与余量，应先提高宿主超时或缩小任务，而不是设置一个必然截断的短时限；被截断的 base64 流不能假定可直接续传。

## 文件变化、重连与取消

- 每次打开端口都有独立的先进先出队列（FIFO）。`uart_send_file` 与同一连接的读取及重读、写入、交换、两种匹配和配置互斥。按参数验证后实际入队的顺序执行。请求 ID、发送或返回顺序都不能保证设备事务顺序，先等待上一动作完成并核对结果。
- 请求绑定本次连接，轮到它执行才打开源文件。准备时 `send.active=false`，保留上次进度。用宿主的 MCP 请求取消可立即退出排队或准备，即使后台打开稍后才返回，也不会开始发送。文件在排队期间可能变化，传入估算时的 `expected_raw_bytes` 核对长度。
- `uart_available`、`uart_clear` 和 `uart_send_cancel` 绕过队列，只作用于目标连接。`uart_send_cancel` 只请求中止当时的活动发送。若本次请求仍在排队，它可能取消同一端口上另一任务的发送。先核对任务归属。
- `uart_close` 先中止本连接排队、准备和输入等待，请求取消活动发送，再等待收尾。活动传输中已经开始的系统调用返回后才能释放队列。同名重开时旧任务不会转到新连接。等 `closed=true` 后再重开，回收期间重开返回 `port_closing`。
- 即使不传 `expected_raw_bytes`，发送也以本次打开文件时的原始长度为上限。首片前复核长度，提前 EOF 或在结尾发现长度变化会报错，不发送新增字节。长度相同的内容改写可能无法发现，始终核对对端长度和解码后哈希。
- 先按 `error.code` 判断原因。`file_access` 表示源文件无法读取，`file_changed` 表示长度不符，`file_read_failed` 表示读取失败，`estimate_overflow` 表示估算结果无法表示。`stage="prepare"` 或 `stage="file_open"` 时还未进入发送，`uart_available.send` 可能仍是上一次记录。`file_read`、`write`、`flush` 分别表示读取、写入和刷新阶段。`error.written` 是累计已接受的输出字节，`error.chunks` 为已刷新分片数，尚无进度时为 null。
- 已启动板端接收器时，哪怕本次写入量为零也要先确认接收器退出。中止、短收或文件变化可能使 `dd` 继续等待。优先预设板端接收超时及 tty 恢复流程，未确认退出前不要在同一端口追加命令或重发。

## 解释发送结果

- `reason="completed"` 表示已完成全部刷新和源文件结尾检查，仍需对端对账。末次写入或刷新期间的时限到达、迟到的取消不会推翻已完成的发送。`uart_send_cancel.cancelled=true` 只确认发出过请求，最终记录查 `uart_available.send`。
- `reason="duration_limit"`：调用方显式设置的 `max_duration_ms` 到达，发送在检查点停止。检查 `sent_bytes` 和对端残留；不要把部分 base64 数据当成可直接续接的完整编码流。
- 使用源码仓库中的 `scripts/mcp_cli.py` 时，文件动作默认要求 `reason="completed"`。如需核对写入量，可在动作顶层加 `require`，例如原始 5 字节文件指定 `"require":{"sent_bytes":5,"device_error":null,"overflow_delta":0}`。未满足时脚本停止，查看 `error.result` 中的进度。该条件只控制后续动作，不能撤回当前发送，也不能替代对端对账。
- `reason="cancelled"`：由 `uart_send_cancel`、目标端口的 `uart_close`，或宿主实际发送的客户端取消通知中止。MCP 请求被取消时，宿主可能收不到该调用的结果，可在连接仍在时查 `uart_available.send`。停止等待、结束 Agent 任务或客户端超时本身不保证服务器收到取消。检查对端残留并清理后再决定是否重发。
- `reason="device_error"`：读线程检测到致命错误，如设备断开。即使写调用曾成功，也不要认为设备收到数据；查看 `device_error` 并停止对账假设。
- 驱动写入或刷新失败时保留 `write_failed` 或 `flush_failed`。若此时也已观察到断线，`error.device_error` 会同时提供诊断。文件读取或驱动故障的 `send.last_reason` 为 `error`。核对 `error.written`、`error.chunks` 和对端残留，不自动重发。
- `raw_bytes`：原文件总字节数。
- `sent_bytes` 统计驱动已接受的字节，包括失败分片内已写入的部分。flush 失败时，设备收到多少仍然未知。base64 下还包含编码和换行。
- `chunks` 只统计完整写入并成功刷新（flush）的非空输出片。片内多次驱动操作不会额外增加片数或等待。
- `overflow_delta` / `overflow_total`：从发送开始到生成返回时，读线程已观察到的上行环形缓冲覆盖快照。串口驱动或线路中的尾部字节可能在返回后继续推高计数；即使返回 0，也要用随后的 `uart_available` / `uart_read` 获取最新 `overflow_total`。这些字段不是下行传输完整性证明。

检查 `initialize` 返回的 `instructions` 或 `tools/list` 中 `uart_send_file` 的描述，确认明确支持独立端口并行。`Ser2McpResponseV1` 只标识返回结构。确认支持后，在同一服务实例中可让 A 发送文件、B 同时交互或发送另一个文件。避免并发使用同一物理端口的多个别名。宿主须支持并发调用，调度和驱动仍可能造成延迟。用目标端口的 `uart_available` 查看 `send.active`、`sent_bytes`、`total_bytes`、`chunks` 和 `last_reason`。严格串行且持续等待当前调用的宿主无法同时查询或取消，长传输应事前估算并显式设置 `max_duration_ms`。宿主停止等待后，若还能访问同一服务，先查进度再决定是否取消。

## 对端接收示例

### 按线上长度接收并恢复终端

适用于有 POSIX `sh`、GNU Coreutils 的 Linux Shell。需要 `stty`、`mktemp`、支持 `--foreground` 的 `timeout`、支持 `status=none` 的 `dd` 和 `wc`。选用可信且可写的工作目录。下面是**一条**命令，示例接收 5 字节，限制 180 秒。只修改开头的 `n`、`t` 为已核对的正整数和时限，再以单个 LF 结束命令，避免 CRLF 的多余字节进入文件。

| `uart_send_file.mode` | 接收端 `n` | 发送端 `expected_raw_bytes` |
|---|---|---|
| `text` | `file_size` | `file_size` |
| `base64` | `est_sent_bytes`，包括换行 | 编码前 `file_size` |

**先安排停止次序。** 接收端计时从就绪标记之前开始。`t` 必须覆盖宿主等待、发送时限、驱动收尾和链路余量。就绪标记发出后，`dd` 仍可能因启动失败、磁盘写满等原因提前退出。即使时限足够，剩余字节也可能被 Shell 当作命令。不要在缺少输入隔离的交互式终端上传输任意二进制数据。若无法阻断残余输入，使用独占串口且失败后继续隔离输入的接收器。断电、强制结束或掉线时，终端恢复没有保证。

```sh
(n=5; t=180s; saved=$(stty -g) || exit 1; f=$(mktemp ./ser2mcp-rx.XXXXXXXX) || exit 1; exec 3>"$f" || exit 1; trap 'stty "$saved"' 0; stty raw -echo || exit 1; rx_status=ABORT; if timeout --foreground "$t" sh -c 'printf "SER2MCP_%s\n" RX_READY && exec dd bs=1 count="$1" status=none >&3' rx "$n" && [ "$(wc -c < "$f")" -eq "$n" ]; then rx_status=COMPLETE; fi; stty "$saved" || exit 1; trap - 0; printf "\n%s %s SER2MCP_%s\n" "$rx_status" "$f" RX_EXIT)
```

- 命令先建立临时文件并保存终端设置。切换到 raw、关闭回显后才打印 `SER2MCP_RX_READY`。标记由 `printf` 拼接，可与命令回显区分。两种模式都按线上字节数结束，**不要追加 Ctrl+D**。
- 正常收满时输出 `COMPLETE ./ser2mcp-rx.XXXXXXXX SER2MCP_RX_EXIT`。超时、短收或接收失败时为 `ABORT`。退出标记只在 `stty` 恢复成功后输出。若没有退出标记，先从独立通道核实状态，勿把恢复或对账命令写入尚未结束的接收器。
- 检查临时文件确实在获准目录内。不要直接把设备返回的文字拼入命令。`COMPLETE` 只表示接收程序成功且线上长度一致。原始文件用 `wc -c`、`sha256sum` 核对。Base64 先核对线上文件长度，再用 `base64 -d` 解码到另一临时文件，检查解码退出码和原始长度、哈希。核对通过后再按用户授权处理目标文件。`ABORT` 的临时文件保留供排查，不能当成完整文件。

### 已有接收器使用规范模式

仅当对端明确使用 `icanon` 下的 `cat`，并约定 Ctrl+D 为 EOF 时，才在完整 Base64 流之后用 `uart_write {port, data: "04"}` 发送 EOF。发出前核对 `reason="completed"`、写入量、读错和对端状态。若最后一行没有换行，Ctrl+D 可能只提交本行。中断后按对端的恢复流程处理，不能假定追加 EOF 或从某片续传一定安全。

---
name: ser2mcp-file-transfer
description: 使用 ser2mcp 经 UART/COM 串口发送本地文件或固件。用于 uart_send_estimate、uart_send_file、uart_send_cancel，选择 text/base64、chunk_size/gap_ms 与可选 max_duration_ms，准备 Linux tty 接收端，处理 EOF/取消/设备断开，并用对端长度和哈希验证完整性。
---

# ser2mcp 文件传输

## 确认服务能力

先看当前连接的 `tools/list`。新版工具的 `outputSchema.title` 为 `Ser2McpResponseV1`。`isError=false`、`structuredContent.ok=true` 时从 `structuredContent.result` 读取业务字段。下文省略 `result.` 前缀。检查 `reason` 和两端实际进度，不能只看 `ok`。

`isError=true`、`structuredContent.ok=false` 时读取 `structuredContent.error` 的 `code`、`stage`、`message`、`field`、`written`、`consumed_bytes`、`chunks` 和 `snapshot`。协议错误、超时或取消也可能没有工具结果。收到错误时先核对设备，不自动重发。

V1.0.2 预编译程序没有该输出契约，业务字段直接在 `structuredContent`，不接受 `expected_raw_bytes`，也没有接收分页。使用旧程序时请使用配套发布包的 SKILL，确保源文件稳定，避免在文件准备期间关闭重开。不要仅凭版本号判断能力。

当 `tools/list` 中 `uart_read` 有 `limit_bytes` 时，两个 expect 的匹配前缀也会分页。请同时遵循以下规则。

- 就绪和退出标记用 `matched` 判断，核对 `read_error` 与溢出。长前缀中标记可能不在第一页。`snapshot.remaining_bytes>0` 时先用 `uart_read` 补完前缀，避免下个匹配返回 `snapshot_pending`。用 `snapshot_id` 和 `offset` 重读丢失的日志页，不能用重发文件来恢复日志。补读页的顶层 `overflow_delta` 固定为 0，需要检查 `snapshot.overflow_delta`。丢失就绪调用结果时，不可只凭日志快照推断 `matched`、读错或写入进度并开始推流。
- `reason="device_error"` 表示传输过程中读线程异常退出。若准备时设备已断开，检查 `error.code="device_disconnected"`。文件发送在分片间等待也会被唤醒，已提交的写入不能撤回。核对 `sent_bytes`、`chunks`、`device_error` 和 `uart_available.send`。先排空需要保留的快照和断线尾部，待 `uart_available` 同时显示 `draining=false` 和 `pending=false` 后，再关闭并检查设备。
- 文件发送不会消费串口上行。`uart_clear` 会使已保留的接收快照失效并丢弃活动缓冲，不能用来复位板端接收器。

## 5 步最小流程

此模板适用于已通过 `uart_open` 打开的 Linux Shell 串口。确认对端提供 `stty`、`printf` 和 `dd`，目标路径允许覆盖。将 `N` 替换为源文件的精确字节数，按实际情况替换路径、端口和时限。

1. `uart_send_estimate {path: "C:/tmp/fw.bin", mode: "text", chunk_size: 256, baudrate: 115200}`。以返回的 `file_size` 作为 `N`。
2. `uart_expect {port: "COM3", data: "saved=$(stty -g) && { stty raw -echo && printf SER2MCP_%s RX_READY && dd bs=1 count=N >&3; stty \"$saved\" && printf SER2MCP_%s RX_EXIT; } 3>/tmp/fw.bin", mode: "text", newline: "lf", pattern: "SER2MCP_RX_READY", pattern_mode: "text", match_scope: "new", read_mode: "text-escaped"}`，确认 tty 已切换且即将进入接收命令。
3. 仅在就绪标记命中且没有溢出时调用 `uart_send_file {port: "COM3", path: "C:/tmp/fw.bin", expected_raw_bytes: N, mode: "text", chunk_size: 256, max_duration_ms: ...}`；时限按下文规则由估算和宿主超时确定。
4. 用 `uart_expect {port: "COM3", pattern: "SER2MCP_RX_EXIT", pattern_mode: "text"}` 等待接收程序退出并恢复终端。收到标记后执行 `wc -c /tmp/fw.bin; sha256sum /tmp/fw.bin`（无 `sha256sum` 时用 `md5sum`），只读取长度和哈希摘要并与源文件对账。
5. 调用 `uart_available {port: "COM3"}` 检查最终 `overflow_total`，然后 `uart_close {port: "COM3"}`。

## 必须遵守

- 先确认用户授权把指定本地文件发送到目标设备。`path` 可指向 ser2mcp 进程有权访问的任意普通文件，服务端不限制目录。
- 只发送稳定文件，必要时使用不会被其他进程改写的副本。把 `uart_send_estimate.file_size` 作为 `expected_raw_bytes` 传入，base64 也传编码前长度。若板端按长度接收原始数据，`count` 与该值一致。串口输出不能替代用户授权。
- 先调用 `uart_send_estimate`，向用户说明预计字节数和耗时，再调用一次 `uart_send_file`；不要循环调用 `uart_write`。
- `uart_send_file` 只在 MCP 请求中传递文件路径，由服务端读取并分片发送；单条 stdio 输入消息 `16 MiB` 限制不是文件总大小上限，不要把文件内容嵌入工具参数。
- `uart_send_file` 默认同步阻塞至结束。预计为长传输（例如至少 30 秒）或宿主并发能力未知时，默认显式设置 `max_duration_ms` 自动止损；不要把取消或短时限当作常规分段机制。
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
   - 对端可按确定长度读取：优先用 `dd bs=1 count=N`，无需 EOF。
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
| `expected_raw_bytes` | 可选，非负整数，传估算的 `file_size`。打开文件时长度不符会在第一片写入前拒绝。 |
| `mode="text"` | 原样发送文件字节。适合原始二进制或对端按长度接收；不要把名称理解为 UTF-8 转码。 |
| `mode="base64"` | 连续编码整个文件，padding 仅在 EOF；每 76 字符换行，末尾补 `\n`。适合文本安全通道或 icanon 行缓冲。 |
| `chunk_size` | 原始文件分片大小，默认 256，范围 `1..=1 MiB`。应不大于对端可安全接收的缓冲；base64 输出约为原始数据的 1.34 倍并含换行。 |
| `gap_ms` | 每片后等待的毫秒数，含最后一片。默认 0，最大 60000。仅在设备处理能力低于串口持续输入速率时增加。 |
| `max_duration_ms` | 可选自动止损时限，默认不限制。长传输或宿主并发能力未知时默认显式设置；达到后在检查点返回部分进度。 |
| `baudrate` | 只用于估算，默认 115200；应与实际串口波特率一致。 |

耗时按 8N1 估算，`est_time_ms = floor(est_sent_bytes × 10000 / baudrate) + est_chunks × gap_ms`。`max_duration_ms` 从进入发送循环开始计时。宿主超时还要另外预留排队、打开文件和返回时间。发送在分片或间隔检查点停止，无法强制打断阻塞中的文件读取、写入或 flush。最后一片写完后的等待也可能触发 `duration_limit`。

理论参考：1 MiB @ 115200 时，text 下限约 91 秒，base64 约 123 秒，均未计 flush、调度和 `gap_ms` 开销。以 `uart_send_estimate` 的当前结果为准。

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

- `reason="completed"`：服务器发送循环已把全部输出字节写入串口驱动；仍需对端对账。
- `reason="duration_limit"`：调用方显式设置的 `max_duration_ms` 到达，发送在检查点停止。检查 `sent_bytes` 和对端残留；不要把部分 base64 数据当成可直接续接的完整编码流。
- `reason="cancelled"`：由 `uart_send_cancel`、目标端口的 `uart_close`，或宿主实际发送的客户端取消通知中止。MCP 请求被取消时，宿主可能收不到该调用的结果，可在连接仍在时查 `uart_available.send`。停止等待、结束 Agent 任务或客户端超时本身不保证服务器收到取消。检查对端残留并清理后再决定是否重发。
- `reason="device_error"`：读线程检测到致命错误，如设备断开。即使写调用曾成功，也不要认为设备收到数据；查看 `device_error` 并停止对账假设。
- 中途写入或文件读取失败以工具错误返回。根据错误信息和 `uart_available.send` 复核进度，核对对端残留后再决定是否重发。
- `raw_bytes`：原文件总字节数。
- `sent_bytes` 统计驱动已接受的字节，包括失败分片内已写入的部分。flush 失败时，设备收到多少仍然未知。base64 下还包含编码和换行。
- `chunks` 只统计完整写入并成功 flush 的输出分片。
- `overflow_delta` / `overflow_total`：从发送开始到生成返回时，读线程已观察到的上行环形缓冲覆盖快照。串口驱动或线路中的尾部字节可能在返回后继续推高计数；即使返回 0，也要用随后的 `uart_available` / `uart_read` 获取最新 `overflow_total`。这些字段不是下行传输完整性证明。

检查 `initialize` 返回的 `instructions` 或 `tools/list` 中 `uart_send_file` 的描述，确认明确支持独立端口并行。`Ser2McpResponseV1` 只标识返回结构。确认支持后，在同一服务实例中可让 A 发送文件、B 同时交互或发送另一个文件。避免并发使用同一物理端口的多个别名。宿主须支持并发调用，调度和驱动仍可能造成延迟。用目标端口的 `uart_available` 查看 `send.active`、`sent_bytes`、`total_bytes`、`chunks` 和 `last_reason`。严格串行且持续等待当前调用的宿主无法同时查询或取消，长传输应事前估算并显式设置 `max_duration_ms`。宿主停止等待后，若还能访问同一服务，先查进度再决定是否取消。

## 对端接收示例

下面的 Shell 命令会预先打开并截断目标文件，使用文件描述符 3 保存内容。只有文件打开并切换 tty 成功后才打印 `SER2MCP_RX_READY`。检查 `matched=true` 和 `overflow_delta=0` 后再推流。`SER2MCP_RX_EXIT` 表示接收命令已结束且 tty 已恢复，仍要核对文件内容。这个标记可能已在传输期间到达，等待它时保留默认 `match_scope="buffer"`。

下列 `N` 均替换为估算得到的原始文件字节数。Base64 示例要求对端支持 `cat`，并已将 Ctrl+D 配置为 EOF。

```text
uart_expect {port, data: "saved=$(stty -g) && { stty icanon -echo && printf SER2MCP_%s RX_READY && cat >&3; stty \"$saved\" && printf SER2MCP_%s RX_EXIT; } 3>/tmp/f.b64", mode: "text", newline: "lf", pattern: "SER2MCP_RX_READY", pattern_mode: "text", match_scope: "new", read_mode: "text-escaped"}
uart_send_file {port, path: "C:/tmp/fw.bin", expected_raw_bytes: N, mode: "base64", chunk_size: 256}
uart_write {port, data: "04"}
uart_expect {port, pattern: "SER2MCP_RX_EXIT", pattern_mode: "text", read_mode: "text-escaped"}
uart_exchange {port, data: "wc -c /tmp/f.b64; base64 -d < /tmp/f.b64 | sha256sum", mode: "text", newline: "lf", read_mode: "text-escaped"}
```

确认对端编码文件字节数等于 `sent_bytes`，解码后 SHA-256 等于源文件。

原始二进制按长度接收：

```text
uart_expect {port, data: "saved=$(stty -g) && { stty raw -echo && printf SER2MCP_%s RX_READY && dd bs=1 count=65536 >&3; stty \"$saved\" && printf SER2MCP_%s RX_EXIT; } 3>/tmp/f.bin", mode: "text", newline: "lf", pattern: "SER2MCP_RX_READY", pattern_mode: "text", match_scope: "new", read_mode: "text-escaped"}
uart_send_file {port, path: "C:/tmp/f.bin", expected_raw_bytes: 65536, mode: "text", chunk_size: 1024}
uart_expect {port, pattern: "SER2MCP_RX_EXIT", pattern_mode: "text", read_mode: "text-escaped"}
uart_exchange {port, data: "wc -c /tmp/f.bin; sha256sum /tmp/f.bin", mode: "text", newline: "lf", read_mode: "text-escaped"}
```

把 `count` 和 `expected_raw_bytes` 的 65536 都替换为源文件精确字节数。默认 tty 的 IXON、ICRNL 等转换会破坏任意二进制；发送原始字节前必须等到 raw/-echo 切换后的独立就绪标记，不能在接收命令 `uart_write` 返回后立刻发送。启动接收命令时使用 `newline="lf"`，避免 `\r\n` 中残留的 `\n` 被文件接收程序读入。对账只读取 `wc -c` 和哈希摘要；BusyBox 缺少 `sha256sum` 时可改用 `md5sum`，并与源文件的同算法结果比较。

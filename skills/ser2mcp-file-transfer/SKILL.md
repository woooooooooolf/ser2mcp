---
name: ser2mcp-file-transfer
description: 使用 ser2mcp 经 UART/COM 串口发送本地文件或固件。用于 uart_send_estimate、uart_send_file、uart_send_cancel，选择 text/base64、chunk_size/gap_ms 与可选 max_duration_ms，准备 Linux tty 接收端，处理 EOF/取消/设备断开，并用对端长度和哈希验证完整性。
---

# ser2mcp 文件传输

## 5 步最小 happy path

此模板适用于已通过 `uart_open` 打开的 Linux Shell 串口。确认对端提供 `stty`、`printf` 和 `dd`，目标路径允许覆盖。将 `N` 替换为源文件的精确字节数，按实际情况替换路径、端口和时限。

1. `uart_send_estimate {path: "C:/tmp/fw.bin", mode: "text", chunk_size: 256, baudrate: 115200}`。
2. `uart_expect {port: "COM3", data: "saved=$(stty -g) && { stty raw -echo && printf SER2MCP_%s RX_READY && dd bs=1 count=N >&3; stty \"$saved\" && printf SER2MCP_%s RX_EXIT; } 3>/tmp/fw.bin", mode: "text", newline: "lf", pattern: "SER2MCP_RX_READY", pattern_mode: "text", match_scope: "new", read_mode: "text-escaped"}`，确认 tty 已切换且即将进入接收命令。
3. 仅在就绪标记命中且没有溢出时调用 `uart_send_file {port: "COM3", path: "C:/tmp/fw.bin", mode: "text", chunk_size: 256, max_duration_ms: ...}`；时限按下文规则由估算和宿主超时确定。
4. 用 `uart_expect {port: "COM3", pattern: "SER2MCP_RX_EXIT", pattern_mode: "text"}` 等待接收程序退出并恢复终端。收到标记后执行 `wc -c /tmp/fw.bin; sha256sum /tmp/fw.bin`（无 `sha256sum` 时用 `md5sum`），只读取长度和哈希摘要并与源文件对账。
5. 调用 `uart_available {port: "COM3"}` 检查最终 `overflow_total`，然后 `uart_close {port: "COM3"}`。

## 必须遵守

- 先确认用户授权把指定本地文件发送到目标设备。`path` 可指向 ser2mcp 进程有权访问的任意普通文件，服务端不限制目录。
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
   uart_send_file {port, path, mode?, chunk_size?, gap_ms?, max_duration_ms?}
   ```

5. 必要时单独发送 EOF，或等待按长度接收结束。发送中断时 `dd` 可能仍在等待剩余字节。在确认其退出前不要向同一串口发送对账或恢复命令，避免将命令写入文件。
6. 检查返回状态，并在对端核对长度和哈希。

## 完整参数清单

各工具只接受本行列出的字段，参数不会从相似工具继承；未知字段会被拒绝。

| 工具 | 必填字段 | 可选字段 |
|---|---|---|
| `uart_send_estimate` | `path` | `mode`, `chunk_size`, `gap_ms`, `baudrate` |
| `uart_send_file` | `port`, `path` | `mode`, `chunk_size`, `gap_ms`, `max_duration_ms` |
| `uart_send_cancel` | `port` | 无 |

`uart_send_estimate` 不需要 `port`，其 `baudrate` 只参与耗时估算；`uart_send_file` 使用已打开端口的实际波特率，不接受 `baudrate`。

## 选择发送参数

| 参数 | 选择规则 |
|---|---|
| `mode="text"` | 原样发送文件字节。适合原始二进制或对端按长度接收；不要把名称理解为 UTF-8 转码。 |
| `mode="base64"` | 连续编码整个文件，padding 仅在 EOF；每 76 字符换行，末尾补 `\n`。适合文本安全通道或 icanon 行缓冲。 |
| `chunk_size` | 原始文件分片大小，默认 256，范围 `1..=1 MiB`。应不大于对端可安全接收的缓冲；base64 输出约为原始数据的 1.34 倍并含换行。 |
| `gap_ms` | 每片后等待的毫秒数，含最后一片。默认 0，最大 60000。仅在设备处理能力低于串口持续输入速率时增加。 |
| `max_duration_ms` | 可选自动止损时限，默认不限制。长传输或宿主并发能力未知时默认显式设置；达到后在检查点返回部分进度。 |
| `baudrate` | 只用于估算，默认 115200；应与实际串口波特率一致。 |

耗时按 8N1 估算，`est_time_ms = floor(est_sent_bytes × 10000 / baudrate) + est_chunks × gap_ms`。`max_duration_ms` 从进入发送循环开始计时，排队时间另计。发送在分片或间隔检查点停止，无法强制打断阻塞中的写入或 flush。最后一片写完后的等待也可能触发 `duration_limit`。

理论参考：1 MiB @ 115200 时，text 下限约 91 秒，base64 约 123 秒，均未计 flush、调度和 `gap_ms` 开销。以 `uart_send_estimate` 的当前结果为准。

长传输的时限选择：先用 estimate 取得 `est_time_ms`。若宿主工具超时已知，先确保它大于完整传输估算；`max_duration_ms` 可从 `max(est_time_ms × 1.5, est_time_ms + 30000)` 起步，并至少给宿主保留 5–10 秒返回余量。若宿主超时容不下估算与余量，应先提高宿主超时或缩小任务，而不是设置一个必然截断的短时限；被截断的 base64 流不能假定可直接续传。

## 解释发送结果

- `reason="completed"`：服务器发送循环已把全部输出字节写入串口驱动；仍需对端对账。
- `reason="duration_limit"`：调用方显式设置的 `max_duration_ms` 到达，发送在检查点停止。检查 `sent_bytes` 和对端残留；不要把部分 base64 数据当成可直接续接的完整编码流。
- `reason="cancelled"`：由 `uart_send_cancel`、目标端口的 `uart_close`，或宿主实际发送的客户端取消通知中止。停止等待、结束 Agent 任务或客户端超时本身不保证服务器收到取消。检查对端残留并清理后再决定是否重发。
- `reason="device_error"`：读线程检测到致命错误，如设备断开。即使写调用曾成功，也不要认为设备收到数据；查看 `device_error` 并停止对账假设。
- 中途写入或文件读取失败以工具错误返回。根据错误信息和 `uart_available.send` 复核进度，核对对端残留后再决定是否重发。
- `raw_bytes`：原文件总字节数。
- `sent_bytes` 统计驱动已接受的字节，包括失败分片内已写入的部分。flush 失败时，设备收到多少仍然未知。base64 下还包含编码和换行。
- `chunks` 只统计完整写入并成功 flush 的输出分片。
- `overflow_delta` / `overflow_total`：从发送开始到生成返回时，读线程已观察到的上行环形缓冲覆盖快照。串口驱动或线路中的尾部字节可能在返回后继续推高计数；即使返回 0，也要用随后的 `uart_available` / `uart_read` 获取最新 `overflow_total`。这些字段不是下行传输完整性证明。

发送期间服务端允许用 `uart_available` 查看 `send.active`、`sent_bytes`、`total_bytes`、`chunks` 和 `last_reason`，也允许 `uart_send_cancel` 请求取消；宿主必须支持并发调用，或在前一次会话/任务停止等待后仍能访问同一 ser2mcp 服务。严格串行且持续等待当前调用的宿主无法同时发出取消，此时长传输必须依赖事前估算和显式 `max_duration_ms`。普通 I/O、配置和 expect 调用仍会等待全局 I/O 锁。

## 对端接收示例

下面的 Shell 命令会预先打开并截断目标文件，使用文件描述符 3 保存内容。只有文件打开并切换 tty 成功后才打印 `SER2MCP_RX_READY`。检查 `matched=true` 和 `overflow_delta=0` 后再推流。`SER2MCP_RX_EXIT` 表示接收命令已结束且 tty 已恢复，仍要核对文件内容。这个标记可能已在传输期间到达，等待它时保留默认 `match_scope="buffer"`。

Base64 示例要求对端支持 `cat`，并已将 Ctrl+D 配置为 EOF。

```text
uart_expect {port, data: "saved=$(stty -g) && { stty icanon -echo && printf SER2MCP_%s RX_READY && cat >&3; stty \"$saved\" && printf SER2MCP_%s RX_EXIT; } 3>/tmp/f.b64", mode: "text", newline: "lf", pattern: "SER2MCP_RX_READY", pattern_mode: "text", match_scope: "new", read_mode: "text-escaped"}
uart_send_file {port, path: "C:/tmp/fw.bin", mode: "base64", chunk_size: 256}
uart_write {port, data: "04"}
uart_expect {port, pattern: "SER2MCP_RX_EXIT", pattern_mode: "text", read_mode: "text-escaped"}
uart_exchange {port, data: "wc -c /tmp/f.b64; base64 -d < /tmp/f.b64 | sha256sum", mode: "text", newline: "lf", read_mode: "text-escaped"}
```

确认对端编码文件字节数等于 `sent_bytes`，解码后 SHA-256 等于源文件。

原始二进制按长度接收：

```text
uart_expect {port, data: "saved=$(stty -g) && { stty raw -echo && printf SER2MCP_%s RX_READY && dd bs=1 count=65536 >&3; stty \"$saved\" && printf SER2MCP_%s RX_EXIT; } 3>/tmp/f.bin", mode: "text", newline: "lf", pattern: "SER2MCP_RX_READY", pattern_mode: "text", match_scope: "new", read_mode: "text-escaped"}
uart_send_file {port, path: "C:/tmp/f.bin", mode: "text", chunk_size: 1024}
uart_expect {port, pattern: "SER2MCP_RX_EXIT", pattern_mode: "text", read_mode: "text-escaped"}
uart_exchange {port, data: "wc -c /tmp/f.bin; sha256sum /tmp/f.bin", mode: "text", newline: "lf", read_mode: "text-escaped"}
```

把 `count` 设为源文件精确字节数。默认 tty 的 IXON、ICRNL 等转换会破坏任意二进制；发送原始字节前必须等到 raw/-echo 切换后的独立就绪标记，不能在接收命令 `uart_write` 返回后立刻发送。启动接收命令时使用 `newline="lf"`，避免 `\r\n` 中残留的 `\n` 被文件接收程序读入。对账只读取 `wc -c` 和哈希摘要；BusyBox 缺少 `sha256sum` 时可改用 `md5sum`，并与源文件的同算法结果比较。

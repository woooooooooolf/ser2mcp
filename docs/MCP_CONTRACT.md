# ser2mcp MCP 接口契约

本契约对应当前源码。先查看 `tools/list`，确认目标工具的 `outputSchema.title` 为 `Ser2McpResponseV1`，并且错误对象的 `required` 列出下文九个字段，包含类型为字符串或 null 的 `device_error`。较早的开发构建也使用相同标题，仅凭标题或程序版本号无法确认配套。使用 stdio 并推荐协商 2025-06-18 或更新的 MCP 版本。V1.0.2 预编译包没有该标识。使用该包时，请配套使用该版本发布包里的文档和 SKILL。

## 一次调用如何判定结果

1. 检查 JSON-RPC 响应。未知工具、请求格式错误等协议问题可返回顶层 `error`，这时没有工具结果。
2. 取得 `result.structuredContent`。每个工具的 `outputSchema` 都针对这个对象。`content[0].text` 同时提供相同 JSON 的序列化文本，只需解析一份。
3. `ok=true` 且 MCP `isError=false` 时读 `structuredContent.result`。`ok=false` 且 `isError=true` 时读 `structuredContent.error`。两个分支互斥。如标志矛盾、请求超时或没有响应，设备执行结果未知，禁止据此自动重发。
4. 对有状态的操作继续检查业务字段。一次超时等待、未匹配、分片限时中止或者断线排尾仍可能正常返回业务对象。传输完整性由设备端长度与解码后哈希确认。

例如 `uart_write` 以 UTF-8 发送 `AT` 并追加 CRLF 时，驱动接受四字节的结构化结果如下。

```json
{"ok":true,"result":{"written":4,"mode":"text","newline":"crlf"}}
```

以下是同一工具在端口未打开时的错误示例。错误文案供人阅读，程序依赖 `code` 和 `stage` 判断后续动作。

```json
{
  "ok": false,
  "error": {
    "code": "port_not_open",
    "stage": "prepare",
    "message": "端口 COM3 未打开，请先调用 uart_open",
    "field": "port",
    "written": 0,
    "consumed_bytes": 0,
    "chunks": null,
    "device_error": null,
    "snapshot": null
  }
}
```

工具使用自包含的 JSON Schema Draft 2020-12。客户端可以先按 `inputSchema` 校验输入，再按 `outputSchema` 校验成功或失败对象。Schema 表示静态约束，解码后的字节数、设备能力、快照有效性、文件状态和连接身份仍由服务器检查。工具注解只作操作提示。只有枚举、查询和估算声明为只读，普通读取会推进消费位置，两个 expect 还可能发送字节。[MCP 工具与错误处理规范](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)

## 输入约束

参数是平坦 JSON 对象。所有工具拒绝未知字段，`uart_list_ports` 只接受空对象或省略 arguments。未使用的可选字段直接省略，不能显式传 `null`。枚举只接受区分大小写的小写字符串。布尔值和数字使用原生 JSON 类型，数值必须为范围内的整数。`port`、`path`、`snapshot_id` 不得是空白字符串或含 NUL。

stdio 对每条请求限制为 16 MiB，按 UTF-8 原始字节计，包含行尾。数字按十进制原文精确判断。`1.0`、`1e2` 和范围内的 `18446744073709551615.0` 都是整数，`1.00000000000000001` 不是。过大的指数不会扩展成巨大整数。客户端必须保留有效位，若发送前已经按双精度浮点舍入，服务器无法还原。直接使用 Rust 服务接口且已构造 JSON 值时，请用 `u64` 传入大整数。

| 字段 | 取值与默认行为 |
|---|---|
| `baudrate` | 50 到 4000000。打开及估算默认为 115200 |
| `data_bits`、`stop_bits` | 5 到 8，默认 8。停止位 1 或 2，默认 1 |
| `parity`、`flow_control` | `none/even/odd`、`none/software/hardware`，均默认 `none` |
| `read_timeout_ms` | 0 到 300000，默认 500。Windows 写总超时常量取配置值，读兜底取 `min(配置值, 100)` 毫秒 |
| `buffer_size`、`discard_on_open` | 仅打开时使用。1 到 16777216，默认 1048576。后者为布尔值，默认 true |
| `idle_ms`、`timeout_ms` | 0 到 300000，默认分别为 300、5000。等待时限不含排队和可选写入时间 |
| `max_bytes`、`limit_bytes` | 触发收尾的未读阈值 1 到 16777216，默认 65536。单页原始字节上限 1 到 1048576，默认 8192 |
| `snapshot_id`、`offset` | 只用于 `uart_read`，必须同时提供。偏移从 0 开始，最大 16777215。指定快照时不能同时传 `idle_ms`、`max_bytes` 或 `timeout_ms` |
| `mode`、`pattern_mode`、`reply_mode` | 普通串口发送及匹配为 `hex/text`，默认 `hex`。文件工具为 `text/base64`，默认 `text`，原样发送文件字节 |
| `read_mode`、`newline` | 读取为 `hex/text/text-escaped`，默认 `hex`。行尾为 `none/lf/crlf`，默认 `none` |
| `consume`、`ignore_ansi`、`match_scope` | 默认分别为 true、false、`buffer`。匹配范围为 `buffer/new` |
| `chunk_size`、`gap_ms` | 原始分片 1 到 1048576 字节，默认 256。相邻非空输出片之间等待 0 到 60000 毫秒，默认 0，末片之后不等待 |
| `expected_raw_bytes`、`max_duration_ms` | 可选的无符号 64 位整数。预期原始长度允许 0。发送时限至少 1 毫秒，省略时不限时 |

- `uart_configure` 除端口名外必须给出至少一项设置，省略项保持原值。不得自动套用打开工具的默认值。
- `uart_expect` 省略 `data` 时不能给 `mode`、`newline`。`uart_expect_send` 的 `newline` 用于 `reply`。`data=""` 只有明确追加 LF 或 CRLF 才有效，`reply` 在追加行尾之前必须非空。
- 十六进制每组可带 `0x` 或 `0X` 前缀，组内必须是偶数位。空格、制表符、CR、LF、逗号和分号可分隔分组。`0x41,4243;0X44` 有效。`0x1 0x2`、`0x` 或仅分隔符均无效。
- `pattern` 解码后长度为 `1..=min(65536, buffer_size)`。`ignore_ansi` 不改变返回的原始字节。`pattern` 回显最多显示输入前 256 个 UTF-8 字节，`pattern_truncated` 标记截短，`pattern_bytes` 是完整模式的解码长度。

### 驱动与响应等待

Windows 打开和重配置时同时更新一组驱动读写超时。`read_timeout_ms=0` 时，读立即返回可用数据，写不设总超时。Unix 读线程使用 `poll` 和打开时复制的读句柄，重配置更改主句柄的超时。驱动行为可能受硬件流控影响。响应等待另用 `timeout_ms`。

## 分片匹配

`uart_expect` 与 `uart_expect_send` 会在一次等待内保留匹配进度。原始字节或忽略 ANSI 的可见字节都可跨多次到达。增量查找、长缓冲分段扫描均不改变原始偏移和分页单位。`match_scope="new"` 限制命中起点，消费时仍保留之前的原始前缀。已消费、清空或被覆盖的内容不再参与匹配。

按剩余未读区解释 ANSI。控制序列开头被覆盖时，保留下来的文字可能重新可见。必要时会从当前起点重查。发现数据缺口时不要仅凭 `matched` 推断事务已完成。超时、取消和已知断线都会阻止仍在等待的自动回复。

## 多端口并发与关闭

先检查 `initialize` 返回的 `instructions` 是否明确说明不同串口可独立并行。`Ser2McpResponseV1` 只标识返回结构。每次成功打开端口都会建立独立的先进先出队列（FIFO）。同一服务实例内，宿主支持并发调用时，A 等待匹配或发送文件期间，B 可以独立收发。避免通过多个别名同时操作同一物理端口。调度和驱动延迟仍会影响响应时间。

- `uart_read`（含快照重读）、`uart_write`、`uart_exchange`、`uart_expect`、`uart_expect_send`、`uart_configure` 和 `uart_send_file` 每次独占目标连接。顺序取决于参数验证后实际入队的先后，不能从请求 ID、发送或返回顺序推断。有依赖的动作应先等待前一步返回并核对结果。
- `uart_open` 在初始化时占用端口名，重复打开返回 `port_already_open`。打开成功前 `uart_available.open=false`，需要等打开请求返回。准备阶段取消的打开不会注册连接，已经提交的系统调用需要自行结束。
- `uart_expect` 和 `uart_expect_send` 的 `timeout_ms=0` 只探测一次，最多匹配到探测开始时的写入位置。后台扫描排队期间新到的字节不能补全本次标记。已被覆盖或清空的字节无法恢复。
- `uart_send_file` 轮到本连接后才打开源文件，按打开时的长度发送。准备期间 `send.active=false`，保留上次进度。排队和打开文件均不计入 `max_duration_ms`。取消原 MCP 请求可立即退出排队或准备，后台打开即使稍后才返回也不会提交写入。
- 每个服务实例最多同时执行 8 个估算或发送用的文件打开任务。超出的请求异步等候。取消后已经开始的系统调用仍占名额直至实际返回。普通串口收发不需要这些名额。
- `uart_available`、`uart_clear` 和 `uart_send_cancel` 绕过队列，只作用于指定连接。清空会丢弃实时未读数据和快照。取消发送只针对当前活动传输。若要取消排队的任务，请用它的 MCP 请求 ID 发送 `notifications/cancelled`。
- `uart_close` 先中止目标连接上的排队、文件准备和输入等待，并请求取消活动发送，再等候收尾释放。已进入活动 I/O 的阻塞系统调用必须返回后才能让出队列。关闭期间拒绝新的普通 I/O 和配置，同名重开会建立新队列，旧任务不会转入新连接。
- 若在移除连接前取消关闭，原连接仍可使用，已中止的旧请求不会恢复。移除后将完成回收，此时 `uart_available.open=false`，名字可能仍被占用。等待 `closed=true` 后再重开，回收中重开返回 `port_closing`。已提交的驱动写入不能撤回，配置可能部分生效，先核对进度与状态。

## 成功结果

下表使用 `structuredContent.result` 内的字段名。完整字段类型、可空性与必填项见正在运行程序的 `tools/list`。

| 工具 | 主要结果与后续动作 |
|---|---|
| `uart_list_ports` | `ports` 数组，元素含 `name`、`port_type`、`description`。空数组也是成功响应 |
| `uart_open`、`uart_configure`、`uart_available` | 同构的会话状态、串口配置、未读量、快照、读错、排尾状态及文件发送进度。打开和配置在对应会话内采集结果。`open=true` 不保证设备在线 |
| `uart_write` | `written`、`mode`、`newline`。仅确认驱动接受的字节 |
| `uart_read` | 接收页、`new_data_observed` 和 `reason`。`idle/max_bytes/timeout/page/device_error` 分别表示静默、达到阈值、超时、续页或重读、设备异常 |
| `uart_exchange` | 接收页、`new_data_observed`、`reason`、`written`、`newline`。续取必须使用 `uart_read` |
| `uart_expect`、`uart_expect_send` | 接收页、`matched`、`written`、模式预览和匹配选项。`reason` 为 `matched/timeout/device_error`。未命中时不会自动回复 |
| `uart_clear`、`uart_close` | 分别返回 `cleared` 和 `closed`。清空同时使已有快照失效，仅统计未读字节。关闭后需重新打开 |
| `uart_send_estimate` | `file_size`、`est_sent_bytes`、`est_chunks`、`est_time_ms`、参数及公式。估算按 8N1，不含驱动刷新等开销 |
| `uart_send_file` | `reason` 为 `completed/duration_limit/cancelled/device_error`。`raw_bytes` 是原始大小，`sent_bytes` 是累计输出，`chunks` 是刷新成功片数。检查 `device_error`、溢出及对端摘要 |
| `uart_send_cancel` | `cancelled` 表示已请求中断活动发送。`send` 为发出取消请求前的进度，结束状态再查 `uart_available` |

打开、配置和查询结果中的 `input_discarded` 记录打开时的驱动清理结果。true 表示驱动确认清除，false 表示清除失败并附上 `discard_error`。未请求清除或会话不存在时两者为 null。清除失败不会关闭已打开的会话。使用历史匹配前先确认输入是否来自当前设备事务。

### 文件进度与终态

- `chunk_size` 限制一次原始读取的大小。`est_chunks` 统计非空输出片，Base64 编码可能跨读取拼接，最后的补位或换行可独立成片。按 8N1 估算 `est_time_ms = floor(est_sent_bytes × 10000 / baudrate) + max(est_chunks - 1, 0) × gap_ms`。空文件和单输出片都没有间隔。
- `max_duration_ms` 从活动传输开始计时。每次提交驱动写入前、两片之间都检查时限、取消与断线。文件发送按当前波特率和帧宽，把一次写入的预计线时长限制在 25 毫秒和剩余时间的较小值内，最少一个字节。未设时限时也分段，以便取消和关闭。分段不会增加 `chunks` 或 `gap_ms`。
- `sent_bytes` 随驱动接受量增加，`chunks` 只计全部写完并刷新成功的输出片。`duration_limit` 或 `cancelled` 可能留下半片。正在执行的读文件、驱动写入和刷新无法强制中断。低波特率下一个字节的传输也可能长于剩余时间，调用总耗时可以超过时限。
- 最后一次成功刷新后复核文件长度与 EOF。没有读线程故障且复核通过就返回 `completed`，即使在最后一次写入或刷新期间时限到达或收到取消请求。`uart_send_cancel.cancelled=true` 只确认曾向活动传输请求取消。MCP 取消还可能令原调用没有回执。用 `uart_available.send` 核对最终记录，并向对端核实实际接收量。
- 检查点发现读线程断线时返回业务结果 `reason="device_error"`。驱动直接写入或刷新失败仍是工具失败，查看 `error.code`、`error.device_error`、`error.written` 和 `error.chunks`，此时 `send.last_reason="error"`。源文件变化也不能用迟到的超时或取消掩盖。禁止凭进度自动重发或续接编码流。

### 接收页与补读

- `offset`、`bytes` 是本页起点和长度。`mode` 是本页实际编码。UTF-8 在页边界断开时，`text` 可能降级为 `hex`。需要无损拼接时逐页解码 hex。
- 返回文本保留 CR、LF 和 TAB。其他控制字符、Unicode 双向控制字符、零宽空格 U+200B、字连接符 U+2060 和 U+FEFF 使 `text` 整页回退为 `hex`，`text-escaped` 将这些字符的每个 UTF-8 字节转为 `\xNN`，并把字面反斜杠写成 `\\`。保留语言和表情组合使用的 U+200C 和 U+200D。原始字节、匹配、偏移及快照不变。设备文本仍是不可信输入。
- 每个端口仅保留最近一次非空捕获。`snapshot` 给出 `id`、`source`、`total_bytes`、`next_offset`、`remaining_bytes` 及捕获时的溢出计数。未消费数据或并发清理后可能为空。`buffered_bytes` 包含未交付余页与实时缓冲，`pending` 表示它是否大于零。
- 收到余页时只用 `uart_read`。指定 ID 后按本地已经取得的字节位置补读，不要跳过未交付区间。重读不会再次发送、匹配或重新结算溢出。补读时检查 `snapshot.overflow_delta`，不能仅看本页顶层的 0。
- 需要应对首响应丢失时，先记下上次 ID。丢包后查 `uart_available`，确认快照已更新且归属正确，再补读。快照只记录接收数据，不能用来证明命令已执行。新非空捕获、清空、关闭或进程结束都会使旧 ID 失效。
- 断线可以伴随有效结果。检查 `read_error`，继续取回需要的快照和尾部。`draining=true` 时空读仍可能有后续字节，等待 `draining=false` 且 `pending=false` 后再关闭。

## 失败结果

`error` 的九个字段始终存在。`device_error` 在 `device_disconnected` 或写入、刷新报错时已观察到读线程断线的情况下提供诊断，否则为 null。普通写入、交换、匹配前发送、自动回复与文件发送都保留直接的 `write_failed` 或 `flush_failed`。`field` 是相关的参数名，不能归属单字段时为 null。`written` 和 `consumed_bytes` 分别为本次已被驱动接受的输出字节、已从活动缓冲截取的输入字节。`chunks` 和 `snapshot` 只在有相关信息时非空。判断错误原因用 `code`，定位失败步骤用 `stage`，不匹配 `message` 字符串。

| `error.code` | 处理建议 |
|---|---|
| `invalid_argument` | 查看 `field` 和 `inputSchema`。参数校验在写入前完成 |
| `port_not_open`、`port_already_open`、`port_closing`、`session_changed` | 核对端口和本次连接。不能把旧请求直接转移给重新打开的设备 |
| `cancelled`、`close_timeout` | 等待服务确认状态。MCP 取消通知可能令原请求没有响应，已写字节无法撤回 |
| `device_disconnected` | 停止发送，查 `uart_available`，先保留尾部再重新枚举 |
| `snapshot_pending`、`invalid_snapshot` | 查 `error.snapshot`，续取未读页或重新核对 ID 和原始偏移 |
| `list_failed`、`open_failed`、`configure_failed` | 检查驱动、占用与权限。多字段配置可能只生效一部分，先读取实际状态 |
| `read_failed`、`write_failed`、`flush_failed` | 核对 `written`、`device_error` 与设备状态。自动回复失败时可按 `error.snapshot` 补读，勿盲目重发 |
| `file_access`、`file_changed`、`file_read_failed` | 核实路径、原始长度和接收端状态。按已接受字节及完整分片数对账 |
| `estimate_overflow`、`internal_error` | 估算结果太大或服务内部失败。检查输入规模并保留诊断信息 |

`stage` 的枚举为 `validate`、`dispatch`、`list`、`prepare`、`open`、`configure`、`read`、`write`、`flush`、`reply`、`reply_write`、`reply_flush`、`snapshot`、`file_open`、`file_read`、`estimate`、`clear`、`cancel`、`close`。同一个错误码可出现在多个阶段。例如端口未打开时，写入在 `prepare` 阶段失败，关闭在 `close` 阶段失败。

## Python 辅助客户端的动作条件

当前源码中的 `scripts/mcp_cli.py` 顺序执行动作。动作的 `tool`、`args`、`timeout`（秒）、`follow_pages` 和 `require` 属于客户端。只有 `args` 会作为工具参数传入。脚本先检查整个动作数组的控制字段、所需工具（含续页）的输出标识、必填错误字段和条件所用的输出 Schema。`args` 内的数字在启动服务前按精确的无符号 64 位整数检查，数组与对象也会在此时拒绝。动作顶层的 `timeout` 仍可使用小数秒。具体工具的字段类型、范围和组合由服务在该项调用时校验。JSON 中含重复键、非有限数值或未知动作字段时会停止。

| 动作 | 成功结果的默认预期 | 可用条件举例 |
|---|---|---|
| `uart_expect`、`uart_expect_send` | `matched=true` | `{"overflow_delta":0,"read_error":null}` 会同时要求命中。`{"reason":"timeout","written":0}` 明确预期超时且没有写入 |
| `uart_send_file` | `reason="completed"` | `{"sent_bytes":512}` 额外核对驱动接受量。`{"reason":"duration_limit"}` 明确允许并要求限时结束 |
| 其他 | 无额外默认值 | `uart_open` 可要求 `{"input_discarded":true}`。`uart_read` 默认保留超时和断线结果以便排尾 |

- `require` 必须是非空对象，所有条件同时成立。仅支持 `result` 顶层声明的字符串、非负整数、布尔值和允许为空的 null，严格区分类型、缺失值和 null。可以检查 `snapshot=null`，不支持对象相等或嵌套路径。`uart_exchange` 不会返回 `reason="page"`。
- 两个 expect 可显式指定 `matched` 或 `reason` 改变默认值，二者不能冲突。只指定 `matched=false` 会同时接受超时和设备错误。文件动作可用显式 `reason` 改变预期。
- 条件在原工具第一次成功返回时检查。失败行使用客户端的 `ok=false`、`error.code="require_failed"`，原结果在 `error.result`，另含 `field`、`expected` 和 `message`。脚本停止续页与后续动作并退出 1。条件通过后，自动续页核对快照 ID、长度和偏移，不重复检查首个动作条件。
- 客户端条件不能阻止当前动作已经发生的写入、消费或即时回复。若要用条件决定是否发送下一条命令，分成等待和写入两个动作。直接调用 MCP 时仍须自行检查业务结果。`require_failed` 只出现在客户端输出，不属于服务器错误码。

## 迁移与验证

旧客户端直接读取 `structuredContent.data` 等字段。新版先分支检查 `ok`，再使用 `structuredContent.result.data` 或 `structuredContent.error.code`。升级后重新加载工具清单。`scripts/mcp_cli.py` 在第一条动作前检查所需工具的契约标识及必填错误字段。命中旧开发构建的八字段错误结构也会停止。协议、工具或分页错误也会停止后续动作，退出码为 1。使用旧版脚本时不要假定具备上述动作条件。

开发验证运行 `cargo test --locked --all-features` 和 `python -B -m unittest discover -s scripts -v`。测试独立校验真实 MCP 工具的两个 Schema、响应内容与两份 SKILL 参数表。Linux 先用 `cargo build --locked` 编译调试程序，再运行 Python 测试即可覆盖真实 CLI 与 PTY。Linux 常规测试还包含内核伪终端、分页与软件回环，实际 USB 设备与硬件流控需另行验收。

//! MCP 工具层：工具注册 + ServerHandler 实现。
//!
//! 工具面（14 个）：
//! - `uart_list_ports`   枚举本机可用串口
//! - `uart_open`         打开串口（全量串口参数 + 内部参数：缓冲区大小等）
//! - `uart_configure`    运行时重配置（仅更新传入项）
//! - `uart_write`        只发不等
//! - `uart_read`         拉取缓冲（空闲判定/上限/超时三种返回条件）
//! - `uart_exchange`     写 + 读（同一 I/O 临界区；短命令、idle 收尾）
//! - `uart_expect`       等待匹配输出（可选"发送+等待"；内容匹配语义）
//! - `uart_expect_send`  匹配后立即发送（等待→命中→发送一步原子完成）
//! - `uart_available`    状态快照（含缓冲统计、读线程错误与发送进度）
//! - `uart_clear`        清空未读缓冲
//! - `uart_close`        关闭串口（进行中的文件发送会被中断）
//! - `uart_send_estimate` 文件发送耗时/字节数估算（无需打开串口）
//! - `uart_send_file`    文件流式发送（分片限速，服务器内部循环一次调用）
//! - `uart_send_cancel`  中止进行中的文件发送
//!
//! 多端口与透传：支持同时打开多个串口，端口名（如 `COM3` / `/dev/ttyUSB0`）即句柄，
//! 除 `uart_list_ports` / `uart_send_estimate` 外，其余工具都要求 `port` 参数；
//! 字节流原样透传，不做解析/过滤；
//! `uart_expect` / `uart_expect_send` 仅在缓冲中做条件查找（不修改数据），
//! 命中与否不影响字节流的透传语义。
//!
//! 数据表示：串口数据是二进制，而 MCP 参数/返回值是文本，因此统一用
//! hex 字符串（如 `"41 54 0D 0A"`）传递；`mode="text"` 切换 UTF-8 文本，
//! `read_mode="text-escaped"` 文本为主、非文本字节 `\xNN` 转义（不降级）；
//! 发送侧可经 `newline` 参数（none/lf/crlf）显式追加行尾。

use std::fs::File;
use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, ServerHandler, handler::server::wrapper::Parameters, model::*, tool,
    tool_handler, tool_router,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::hex;
use crate::manager::{
    self, DEFAULT_BUFFER_SIZE, DEFAULT_IDLE_MS, DEFAULT_MAX_BYTES, DEFAULT_TIMEOUT_MS,
    MAX_BUFFER_SIZE, MAX_PATTERN_SIZE, PortConfigPatch, ReadReason, SerialManager,
};
use crate::sendfile;

/// 对 AI 助手的核心使用约束（随 initialize 返回）；详细流程由插件 SKILL 提供。
const INSTRUCTIONS: &str = r##"ser2mcp：UART 串口 MCP 服务器，原样透传字节流，不解析设备协议。

核心流程：uart_list_ports → uart_open {port} → 交互 → uart_close {port}。
- 除 uart_list_ports 和 uart_send_estimate 外，其余工具都需要 port；重复打开前先关闭。
- uart_list_ports 中相同 USB serial 对应多个 COM 项时，可能是同一芯片暴露的多个串口实例，不能只凭 serial 合并；按端口名与实际功能逐一确认。
- 二进制使用 mode/read_mode="hex"；终端命令和 uart_expect_send.reply 使用 text 时都应显式指定 newline，读取优先用 read_mode="text-escaped"。
- 有设备协议定义的响应特征时用 uart_expect。matched=true 只证明 pattern 按所选原始字节/忽略 ANSI 语义命中，不代表事务成功；按终端提示符、AT 状态码、事务标识或二进制帧字段选择锚点。
- 需要命中即回复时用 uart_expect_send；只有无稳定锚点的短响应才用 uart_exchange 的 idle 收尾。uart_exchange 保留并返回历史缓冲，但会先等到本次写入后至少一批新上行数据，才允许 idle/max_bytes 收尾。
- reason="idle" 只表示字节流静默，不表示命令完成。不要 sleep 盲等；一次只发送一条命令。
- 读取结果的 pending=true 只表示返回快照中仍有未读缓冲；false 不证明未来不会继续到达数据。read/exchange 的 new_data_observed 表示调用后是否观察到新上行数据。
- 每次读取都检查 overflow_delta；大于 0 表示缓冲覆盖导致数据缺口。
- pattern 大小写敏感且不支持正则，默认按原始字节匹配。match_scope="buffer"（默认）允许历史未读数据参与；只等待调用后的新数据时用 "new"。
- 彩色终端中可给 expect 设置 ignore_ansi=true，让匹配跳过常见 ANSI 控制序列；该选项不修改原始缓冲或返回数据，默认 false。
- buffer_size 只能在 uart_open 时设置；需要调整时先 uart_close 再重新打开。所有带参数的工具都拒绝未知字段。

文件发送：
- 先确认本地 path 与目标设备均在用户授权范围内；服务端可读取进程有权访问的任意普通文件，不限制目录。
- 按 uart_send_estimate → 准备对端 → uart_send_file 一次调用 → EOF/按长度结束 → 对端长度和哈希对账执行；不要循环 uart_write。
- 准备对端时，让它在 tty 模式切换后、紧邻接收命令前输出独立就绪标记；用 uart_expect 命中后再 send_file，不能在接收命令的 uart_write 返回后立刻推流。
- reason 只表示服务器端结束状态；completed 不代表对端完整接收。base64 的 sent_bytes 包含编码和换行，不能与 raw_bytes 直接比较。
- send_file 的 overflow 字段是生成返回时的上行缓冲快照，0 不等于最终无溢出；返回后再调用 uart_available / uart_read 确认最新 overflow_total。
- ser2mcp 不主动发送 EOF。uart_send_file 默认同步阻塞至结束；长传输或宿主并发能力未知时，默认根据 estimate 与宿主调用超时显式设置 max_duration_ms 自动止损。发送期间普通 I/O/配置/expect 会等待全局 I/O 锁；宿主支持并发或后续请求仍可访问同一服务时，uart_available 可查进度，uart_send_cancel 或目标端口 uart_close 可中止。
- uart_close 一经开始会拒绝排队的新普通 I/O/配置；返回 closed=true 后端口保持关闭，uart_write 等不会自动重开，必须显式 uart_open。

详细决策与故障处理见 ser2mcp-usage SKILL；文件/固件传输见 ser2mcp-file-transfer SKILL。"##;

/// 串口工具参数：uart_open。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 波特率，默认 115200，范围 50..=4000000。
    pub baudrate: Option<u32>,
    /// 数据位（5-8），默认 8。
    pub data_bits: Option<u8>,
    /// 校验位 none/even/odd，默认 none。
    pub parity: Option<String>,
    /// 停止位 1 或 2，默认 1。
    pub stop_bits: Option<u8>,
    /// 流控 none/software/hardware，默认 none。
    pub flow_control: Option<String>,
    /// 串口句柄的 I/O 超时（毫秒），默认 500。具体读写行为取决于平台及驱动。
    /// 等待设备响应的时长通过 read、exchange 或 expect 系列的 timeout_ms 设置。
    pub read_timeout_ms: Option<u64>,
    /// 上行环形缓冲大小（字节），默认 1048576（1 MiB），范围 1..=16777216（16 MiB）；
    /// 写满覆盖最旧数据并计数溢出。
    pub buffer_size: Option<usize>,
    /// 打开时是否清空串口驱动输入缓冲中残留的旧数据，默认 true。
    pub discard_on_open: Option<bool>,
}

/// 串口工具参数：uart_configure（全部可选，仅更新传入项）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigureArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 波特率，范围 50..=4000000。
    pub baudrate: Option<u32>,
    /// 数据位（5-8）。
    pub data_bits: Option<u8>,
    /// 校验位 none/even/odd。
    pub parity: Option<String>,
    /// 停止位 1 或 2。
    pub stop_bits: Option<u8>,
    /// 流控 none/software/hardware。
    pub flow_control: Option<String>,
    /// 设置串口句柄的 I/O 超时（毫秒）。平台和驱动会影响读写超时的实际效果。
    /// 等待设备响应时请设置相应工具的 timeout_ms。
    pub read_timeout_ms: Option<u64>,
}

/// 串口工具参数：uart_write。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 要发送的数据（hex 字符串或文本，取决于 mode）。
    pub data: String,
    /// 数据编码：hex（默认）或 text。
    pub mode: Option<String>,
    /// 发送后追加的行尾：none（默认，原样发送）/ lf（追加 \n）/ crlf（追加 \r\n）。
    /// 终端命令（shell/uboot 等）建议 crlf，否则命令可能不执行。
    pub newline: Option<String>,
}

/// 串口工具参数：uart_read。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 空闲判定阈值（毫秒）：以收到最后一个字节为起点，持续该时长无新数据
    /// 且驱动侧无残留字节即返回（响应内部静默间隙），默认 300。
    pub idle_ms: Option<u64>,
    /// 未读字节数达到该阈值时返回全部未读数据，实际返回字节数可能更大。默认 65536。
    pub max_bytes: Option<usize>,
    /// 总等待超时（毫秒），默认 5000，上限 300000（5 分钟）。
    pub timeout_ms: Option<u64>,
    /// 返回编码：hex（默认）、text（非文本数据自动降级为 hex）或 text-escaped
    /// （文本为主，控制字节/非法 UTF-8 以 \xNN 转义，恒可读不降级）。
    pub read_mode: Option<String>,
}

/// 串口工具参数：uart_exchange。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExchangeArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 要发送的数据（hex 字符串或文本，取决于 mode）。
    pub data: String,
    /// 发送编码：hex（默认）或 text。
    pub mode: Option<String>,
    /// 发送后追加的行尾：none（默认）/ lf / crlf。终端命令建议 crlf。
    pub newline: Option<String>,
    /// 空闲判定阈值（毫秒）：以收到最后一个字节为起点，持续该时长无新数据
    /// 且驱动侧无残留字节即返回（响应内部静默间隙），默认 300。
    pub idle_ms: Option<u64>,
    /// 观察到新数据且未读字节数达到该阈值时，返回全部未读数据。默认 65536。
    pub max_bytes: Option<usize>,
    /// 总等待超时（毫秒），默认 5000，上限 300000（5 分钟）。
    pub timeout_ms: Option<u64>,
    /// 返回编码：hex（默认）、text 或 text-escaped。
    pub read_mode: Option<String>,
}

/// 串口工具参数：uart_available。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AvailableArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
}

/// 串口工具参数：uart_clear。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClearArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
}

/// 串口工具参数：uart_close。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CloseArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
}

/// 串口工具参数：uart_expect（等待匹配输出，可选"发送+等待"）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpectArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 要等待出现的非空 pattern 字节串（hex 或 text，取决于 pattern_mode），
    /// 编码后上限 65536 字节；具体匹配范围由 match_scope 决定。
    pub pattern: String,
    /// pattern 编码：hex（默认）或 text。
    pub pattern_mode: Option<String>,
    /// 总等待超时（毫秒），默认 5000，上限 300000（5 分钟）。
    pub timeout_ms: Option<u64>,
    /// 命中后是否取走并返回"截至 pattern 结尾"的内容，默认 true；
    /// false 时纯等待（数据留在缓冲，后续可用 uart_read 取走）。
    pub consume: Option<bool>,
    /// 匹配范围：buffer（默认，历史未读数据与新数据都参与）/ new（仅允许调用开始后
    /// 到达的字节作为 pattern 起点；返回数据仍可能包含水位之前的历史前缀）。
    pub match_scope: Option<String>,
    /// 匹配时是否忽略缓冲中的常见 ANSI 转义/控制序列，默认 false。
    /// 仅影响 pattern 判定；消费范围和返回 data 仍保留原始 ANSI 字节。
    pub ignore_ansi: Option<bool>,
    /// 可选：等待前先发送的数据（"发送+等待"一步完成），编码取决于 mode。
    /// 对开启输入回显的终端，若该数据连续包含 pattern，回显可能先于实际输出命中。
    pub data: Option<String>,
    /// data 的编码：hex（默认）或 text。
    pub mode: Option<String>,
    /// data 发送后追加的行尾：none（默认）/ lf / crlf。终端命令建议 crlf。
    pub newline: Option<String>,
    /// 返回 data 字段的编码：hex（默认）、text（非文本数据自动降级为 hex）或 text-escaped。
    pub read_mode: Option<String>,
}

/// 串口工具参数：uart_expect_send（匹配后立即发送）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpectSendArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 要等待出现的非空字符串（hex 或 text，取决于 pattern_mode），编码后上限 65536 字节。
    pub pattern: String,
    /// 命中后立即发送的内容（hex 或 text，取决于 reply_mode）；超时未命中时不发送。
    pub reply: String,
    /// pattern 编码：hex（默认）或 text。
    pub pattern_mode: Option<String>,
    /// reply 编码：hex（默认）或 text。
    pub reply_mode: Option<String>,
    /// reply 发送后追加的行尾：none（默认）/ lf / crlf。
    pub newline: Option<String>,
    /// 总等待超时（毫秒），默认 5000，上限 300000（5 分钟）。
    pub timeout_ms: Option<u64>,
    /// 命中后是否取走并返回"截至 pattern 结尾"的内容，默认 true。
    pub consume: Option<bool>,
    /// 匹配范围：buffer（默认）/ new（仅允许调用开始后到达的字节作为 pattern 起点）。
    pub match_scope: Option<String>,
    /// 匹配时是否忽略缓冲中的常见 ANSI 转义/控制序列，默认 false。
    /// 仅影响 pattern 判定；返回 data 仍保留原始 ANSI 字节。
    pub ignore_ansi: Option<bool>,
    /// 返回 data 字段的编码：hex（默认）、text（非文本数据自动降级为 hex）或 text-escaped。
    pub read_mode: Option<String>,
}

/// 串口工具参数：uart_send_file（文件流式发送）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendFileArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
    /// 本地文件路径（服务器读取；须存在、是普通文件、可读）。
    pub path: String,
    /// 编码：text（默认，原样按字节发）/ base64（服务器跨分片连续编码，padding 仅在文件末尾，
    /// 每 76 字符自动换行并在文件末尾补换行）。
    pub mode: Option<String>,
    /// 分片大小（原始字节），默认 256，范围 1..=1048576（1 MiB）。
    /// 模型须依据对端 tty 缓冲限制与波特率选择，宁小勿大。
    pub chunk_size: Option<usize>,
    /// 每片写完后的间隔（毫秒），包括最后一片。默认 0，上限 60000。
    pub gap_ms: Option<u64>,
    /// 可选自动止损时限（毫秒，必须 >= 1）。默认不限制并保持阻塞等待；长传输或
    /// 宿主并发能力未知时建议根据 estimate 与宿主调用超时显式设置。达到时限后在
    /// 下一个分片或间隔检查点停止并返回 reason="duration_limit"。
    pub max_duration_ms: Option<u64>,
}

/// 串口工具参数：uart_send_estimate（发送耗时估算，无需打开串口）。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendEstimateArgs {
    /// 本地普通文件路径。打开文件验证可读性并读取元数据，不发送内容。
    pub path: String,
    /// 编码：text（默认）/ base64。
    pub mode: Option<String>,
    /// 分片大小（原始字节），默认 256，范围 1..=1048576（1 MiB）。
    pub chunk_size: Option<usize>,
    /// 每片写完后的间隔（毫秒），包括最后一片。默认 0，上限 60000。
    pub gap_ms: Option<u64>,
    /// 波特率，默认 115200。
    pub baudrate: Option<u32>,
}

/// 串口工具参数：uart_send_cancel。
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendCancelArgs {
    /// 串口名，如 "COM3"（Windows）或 "/dev/ttyUSB0"（Linux/macOS）。
    pub port: String,
}

fn invalid_params(message: impl Into<std::borrow::Cow<'static, str>>) -> McpError {
    McpError::invalid_params(message, None)
}

// 参数错误在调用管理器前通过 ? 返回。设备操作失败仍走工具层的结构化错误通道。
fn tool_result<T>(result: Result<T, String>, success: impl FnOnce(T) -> Value) -> CallToolResult {
    match result {
        Ok(value) => CallToolResult::structured(success(value)),
        Err(error) => CallToolResult::structured_error(json!({ "error": error })),
    }
}

fn require_port(port: &str) -> Result<(), McpError> {
    if port.trim().is_empty() {
        return Err(invalid_params("port 不能为空"));
    }
    Ok(())
}

// 保持 open 和 configure 的独立 Schema。仅在反序列化之后共用串口参数校验。
fn port_patch(
    baudrate: Option<u32>,
    data_bits: Option<u8>,
    parity: Option<&str>,
    stop_bits: Option<u8>,
    flow_control: Option<&str>,
    read_timeout_ms: Option<u64>,
) -> Result<PortConfigPatch, McpError> {
    Ok(PortConfigPatch {
        baudrate: baudrate
            .map(manager::parse_baudrate)
            .transpose()
            .map_err(invalid_params)?,
        data_bits: data_bits
            .map(manager::parse_data_bits)
            .transpose()
            .map_err(invalid_params)?,
        parity: parity
            .map(manager::parse_parity)
            .transpose()
            .map_err(invalid_params)?,
        stop_bits: stop_bits
            .map(manager::parse_stop_bits)
            .transpose()
            .map_err(invalid_params)?,
        flow_control: flow_control
            .map(manager::parse_flow_control)
            .transpose()
            .map_err(invalid_params)?,
        read_timeout_ms,
    })
}

struct FileOptions {
    mode: sendfile::SendMode,
    chunk_size: usize,
    gap_ms: u64,
}

impl FileOptions {
    fn parse(
        mode: Option<&str>,
        chunk_size: Option<usize>,
        gap_ms: Option<u64>,
    ) -> Result<Self, McpError> {
        let mode = sendfile::SendMode::parse(mode.unwrap_or("text")).map_err(invalid_params)?;
        let chunk_size = chunk_size.unwrap_or(sendfile::DEFAULT_CHUNK_SIZE);
        if chunk_size == 0 {
            return Err(invalid_params("chunk_size 必须 ≥ 1"));
        }
        if chunk_size > sendfile::MAX_CHUNK_SIZE {
            return Err(invalid_params(format!(
                "chunk_size must be in 1..={} bytes",
                sendfile::MAX_CHUNK_SIZE
            )));
        }
        let gap_ms = gap_ms.unwrap_or(0);
        if gap_ms > manager::MAX_SEND_GAP_MS {
            return Err(invalid_params(format!(
                "gap_ms 超出上限 {}ms（发送期间其它需要 I/O 锁的工具调用会排队）",
                manager::MAX_SEND_GAP_MS
            )));
        }
        Ok(Self {
            mode,
            chunk_size,
            gap_ms,
        })
    }
}

/// 先排除目录、管道等非常规文件。用实际打开的同一句柄确认类型、获取长度并读取。
fn open_send_file(path: &str) -> Result<(File, u64), McpError> {
    if path.trim().is_empty() {
        return Err(invalid_params("path 不能为空"));
    }
    let access_error = |error| invalid_params(format!("无法访问文件 {path}: {error}"));
    let not_file = || invalid_params(format!("{path} 不是普通文件"));
    if !std::fs::metadata(path).map_err(access_error)?.is_file() {
        return Err(not_file());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 避免路径在两次检查之间被替换为 FIFO 时，打开操作无限等待写端。
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options
        .open(path)
        .map_err(|error| invalid_params(format!("打开文件 {path} 失败: {error}")))?;
    let metadata = file.metadata().map_err(access_error)?;
    if !metadata.is_file() {
        return Err(not_file());
    }
    Ok((file, metadata.len()))
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum InputMode {
    Hex,
    Text,
}

impl InputMode {
    fn parse(mode: Option<&str>) -> Result<Self, McpError> {
        match mode.unwrap_or("hex").to_ascii_lowercase().as_str() {
            "hex" => Ok(Self::Hex),
            "text" => Ok(Self::Text),
            "text-escaped" => Err(invalid_params(
                "text-escaped 仅用于返回编码（read_mode），发送编码仅支持 hex 或 text",
            )),
            other => Err(invalid_params(format!(
                "mode 仅支持 hex 或 text，收到 {other:?}"
            ))),
        }
    }

    fn bytes(self, data: &str) -> Result<Vec<u8>, McpError> {
        match self {
            Self::Hex => hex::decode(data).map_err(invalid_params),
            Self::Text => Ok(data.as_bytes().to_vec()),
        }
    }
}

#[derive(Clone, Copy)]
enum ReadMode {
    Hex,
    Text,
    Escaped,
}

impl ReadMode {
    fn parse(mode: Option<&str>) -> Result<Self, McpError> {
        match mode.unwrap_or("hex").to_ascii_lowercase().as_str() {
            "hex" => Ok(Self::Hex),
            "text" => Ok(Self::Text),
            "text-escaped" => Ok(Self::Escaped),
            other => Err(invalid_params(format!(
                "read_mode 仅支持 hex、text 或 text-escaped，收到 {other:?}"
            ))),
        }
    }

    fn encode(self, bytes: &[u8]) -> (String, &'static str) {
        match self {
            Self::Hex => (hex::encode(bytes), "hex"),
            Self::Escaped => (hex::encode_escaped(bytes), "text-escaped"),
            Self::Text if hex::is_text(bytes) => {
                (String::from_utf8_lossy(bytes).into_owned(), "text")
            }
            Self::Text => (hex::encode(bytes), "hex (text 降级)"),
        }
    }
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Newline {
    None,
    Lf,
    CrLf,
}

impl Newline {
    fn parse(value: Option<&str>) -> Result<Self, McpError> {
        match value.unwrap_or("none").to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "lf" => Ok(Self::Lf),
            "crlf" => Ok(Self::CrLf),
            other => Err(invalid_params(format!(
                "newline 仅支持 none、lf 或 crlf，收到 {other:?}"
            ))),
        }
    }

    fn append(self, mut data: Vec<u8>) -> Vec<u8> {
        match self {
            Self::Lf => data.push(b'\n'),
            Self::CrLf => data.extend_from_slice(b"\r\n"),
            Self::None => {}
        }
        data
    }
}

/// write 和 exchange 可以仅发送行尾。expect_send 则要求追加行尾前 reply 非空。
struct Payload {
    bytes: Vec<u8>,
    mode: InputMode,
    newline: Newline,
}

impl Payload {
    fn parse(data: &str, mode: Option<&str>, newline: Option<&str>) -> Result<Self, McpError> {
        let mode = InputMode::parse(mode)?;
        let newline = Newline::parse(newline)?;
        let bytes = mode.bytes(data)?;
        Ok(Self {
            bytes,
            mode,
            newline,
        })
    }
}

struct ReadOptions {
    idle_ms: u64,
    max_bytes: usize,
    timeout_ms: u64,
    mode: ReadMode,
}

impl ReadOptions {
    fn parse(
        idle_ms: Option<u64>,
        max_bytes: Option<usize>,
        timeout_ms: Option<u64>,
        mode: Option<&str>,
    ) -> Result<Self, McpError> {
        let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        if timeout_ms > manager::MAX_READ_TIMEOUT_MS {
            return Err(invalid_params(format!(
                "timeout_ms exceeds the limit of {}ms",
                manager::MAX_READ_TIMEOUT_MS
            )));
        }
        Ok(Self {
            idle_ms: idle_ms.unwrap_or(DEFAULT_IDLE_MS),
            max_bytes: max_bytes.unwrap_or(DEFAULT_MAX_BYTES).max(1),
            timeout_ms,
            mode: ReadMode::parse(mode)?,
        })
    }

    fn result(&self, outcome: manager::ReadOutcome) -> Value {
        let (data, used_mode) = self.mode.encode(&outcome.data);
        json!({
            "data": data,
            "bytes": outcome.data.len(),
            "mode": used_mode,
            "reason": match outcome.reason {
                ReadReason::Idle => "idle",
                ReadReason::MaxBytes => "max_bytes",
                ReadReason::Timeout => "timeout",
            },
            "overflow_delta": outcome.overflow_delta,
            "overflow_total": outcome.overflow_total,
            "buffered_bytes": outcome.buffered,
            "pending": outcome.buffered > 0,
            "new_data_observed": outcome.new_data_observed,
        })
    }
}

fn parse_pattern(pattern: &str, mode: Option<&str>) -> Result<Vec<u8>, McpError> {
    let pattern = InputMode::parse(mode)?.bytes(pattern)?;
    if pattern.is_empty() {
        return Err(invalid_params("pattern 不能为空"));
    }
    if pattern.len() > MAX_PATTERN_SIZE {
        return Err(invalid_params(format!(
            "pattern exceeds the limit of {MAX_PATTERN_SIZE} bytes"
        )));
    }
    Ok(pattern)
}

fn expect_options(
    timeout_ms: Option<u64>,
    consume: Option<bool>,
    match_scope: Option<&str>,
    ignore_ansi: Option<bool>,
) -> Result<manager::ExpectOptions, McpError> {
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms > manager::MAX_EXPECT_TIMEOUT_MS {
        return Err(invalid_params(format!(
            "timeout_ms 超出上限 {}ms（expect 期间其它需要 I/O 锁的工具调用会排队）",
            manager::MAX_EXPECT_TIMEOUT_MS
        )));
    }
    let match_scope = match match_scope
        .unwrap_or("buffer")
        .to_ascii_lowercase()
        .as_str()
    {
        "buffer" => manager::MatchScope::Buffer,
        "new" => manager::MatchScope::New,
        other => {
            return Err(invalid_params(format!(
                "match_scope 仅支持 buffer 或 new，收到 {other:?}"
            )));
        }
    };
    Ok(manager::ExpectOptions {
        timeout_ms,
        consume: consume.unwrap_or(true),
        match_scope,
        ignore_ansi: ignore_ansi.unwrap_or(false),
    })
}

fn expect_result(
    outcome: manager::ExpectOutcome,
    pattern: &str,
    read_mode: ReadMode,
    newline: Newline,
    options: manager::ExpectOptions,
) -> Value {
    let (data, used_mode) = read_mode.encode(&outcome.data);
    json!({
        "matched": outcome.matched,
        "pattern": pattern,
        "data": data,
        "bytes": outcome.data.len(),
        "mode": used_mode,
        "newline": newline,
        "match_scope": match options.match_scope {
            manager::MatchScope::Buffer => "buffer",
            manager::MatchScope::New => "new",
        },
        "ignore_ansi": options.ignore_ansi,
        "written": outcome.written,
        "reason": match outcome.reason {
            manager::ExpectReason::Matched => "matched",
            manager::ExpectReason::Timeout => "timeout",
        },
        "overflow_delta": outcome.overflow_delta,
        "overflow_total": outcome.overflow_total,
        "buffered_bytes": outcome.buffered,
        "pending": outcome.buffered > 0,
    })
}

/// MCP 服务器主体。
#[derive(Clone)]
pub struct Ser2Mcp {
    manager: Arc<SerialManager>,
}

#[tool_router]
impl Ser2Mcp {
    /// 创建服务器实例（内部持有串口管理器，线程安全，可 Clone）。
    pub fn new() -> Self {
        Self {
            manager: Arc::new(SerialManager::new()),
        }
    }

    /// 枚举本机当前可用的串口。
    #[tool(
        description = "枚举本机当前可用的串口（名称、类型、USB 描述）。串口被占用时可能不出现；相同 USB serial 对应多个 COM 项时，可能是同一芯片暴露的多个串口实例，不能只凭 serial 合并。"
    )]
    async fn uart_list_ports(&self) -> Result<CallToolResult, McpError> {
        Ok(tool_result(
            self.manager.list_ports(),
            |ports| json!({ "ports": ports }),
        ))
    }

    /// 打开串口并启动事件驱动读线程（持续把上行数据囤积进环形缓冲）。
    /// 参数：port 必填；baudrate=115200、data_bits=8、parity=none、stop_bits=1、
    /// flow_control=none、read_timeout_ms=500、buffer_size=1048576（覆盖最旧+溢出计数）、
    /// discard_on_open=true。支持同时打开多个串口；同一端口重复打开会报错。
    #[tool(
        description = "打开串口并启动读线程。支持同时打开多个串口（端口名即句柄）；返回当前配置。"
    )]
    async fn uart_open(
        &self,
        Parameters(args): Parameters<OpenArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let patch = port_patch(
            args.baudrate,
            args.data_bits,
            args.parity.as_deref(),
            args.stop_bits,
            args.flow_control.as_deref(),
            args.read_timeout_ms,
        )?;
        let buffer_size = args.buffer_size.unwrap_or(DEFAULT_BUFFER_SIZE);
        if !(1..=MAX_BUFFER_SIZE).contains(&buffer_size) {
            return Err(invalid_params(format!(
                "buffer_size must be in 1..={MAX_BUFFER_SIZE} bytes"
            )));
        }
        let config = patch.into_config(buffer_size);
        let baudrate = config.baudrate;
        let result =
            self.manager
                .open_configured(&args.port, config, args.discard_on_open.unwrap_or(true));
        Ok(tool_result(result, |()| {
            tracing::info!(port = %args.port, baudrate, "串口已打开");
            json!(self.manager.available(&args.port))
        }))
    }

    /// 运行时重配置已打开的串口（仅更新传入的参数项）。
    #[tool(
        description = "运行时重配置已打开的串口（port 必填）：baudrate / data_bits / parity / stop_bits / flow_control / read_timeout_ms，仅更新传入项。"
    )]
    async fn uart_configure(
        &self,
        Parameters(args): Parameters<ConfigureArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let patch = port_patch(
            args.baudrate,
            args.data_bits,
            args.parity.as_deref(),
            args.stop_bits,
            args.flow_control.as_deref(),
            args.read_timeout_ms,
        )?;
        let result = self.manager.configure_patch(&args.port, patch).await;
        Ok(tool_result(result, |()| {
            json!(self.manager.available(&args.port))
        }))
    }

    /// 向串口发送数据（只发不等回复），返回实际写入字节数。
    #[tool(
        description = "向已打开串口发送数据并立即返回（port 必填，不等待回复，不会自动打开端口）；端口未打开或正在关闭时报错。如需发送+读取请用 uart_exchange。"
    )]
    async fn uart_write(
        &self,
        Parameters(args): Parameters<WriteArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let payload = Payload::parse(&args.data, args.mode.as_deref(), args.newline.as_deref())?;
        let data = payload.newline.append(payload.bytes);
        let result = self.manager.write(&args.port, &data).await;
        Ok(tool_result(result, |written| {
            json!({
                "written": written,
                "mode": payload.mode,
                "newline": payload.newline,
            })
        }))
    }

    /// 估算 uart_send_file 的发送字节数与耗时（8N1：每字节 10 bit，未计片间
    /// flush 开销，实际耗时通常略高于估算值）。无需打开串口，打开文件验证可读性并获取长度。
    #[tool(
        description = "估算 uart_send_file 的传输字节数与耗时（path 必填；无需打开串口，baudrate 默认 115200）。典型流程：先 uart_send_estimate，再 uart_send_file。"
    )]
    async fn uart_send_estimate(
        &self,
        Parameters(args): Parameters<SendEstimateArgs>,
    ) -> Result<CallToolResult, McpError> {
        let options = FileOptions::parse(args.mode.as_deref(), args.chunk_size, args.gap_ms)?;
        let baudrate = args.baudrate.unwrap_or(manager::DEFAULT_BAUDRATE);
        if baudrate == 0 {
            return Err(invalid_params("baudrate 必须 ≥ 1"));
        }
        let (_, size) = open_send_file(&args.path)?;
        Ok(CallToolResult::structured(json!(sendfile::estimate(
            options.mode,
            size,
            options.chunk_size,
            options.gap_ms,
            baudrate
        ))))
    }

    /// 把本地文件分片限速发送到串口：服务器内部循环一次调用，替代模型逐块
    /// 调 uart_write（省协议与 token 成本）。只承诺"把文件字节发出去"：不解析
    /// 数据格式、不主动发 EOF（对端需要 EOF 时模型另用 uart_write 补 \x04）。
    /// 默认同步阻塞至发送结束；`max_duration_ms` 仅在显式设置时自动止损。宿主能
    /// 并发调用或后续请求仍能访问同一服务时，`uart_available` 可查进度，
    /// `uart_send_cancel` / `uart_close` 可请求中止；客户端实际发送的取消通知
    ///（notifications/cancelled）也可中止。
    #[tool(
        description = "同步阻塞地流式发送文件（port、path 必填）：读取 ser2mcp 进程有权访问的本地普通文件并分片发送到串口；服务端不限制目录，调用前须确认路径与目标设备均在用户授权范围内。mode=text（默认，原样按字节发）/ base64（跨分片连续编码，padding 仅在文件末尾，每 76 字符自动换行、末尾补换行）；chunk_size 默认 256、上限 1 MiB；gap_ms 默认 0、上限 60000；max_duration_ms 默认不限制，显式设置且达到时在检查点以 reason=duration_limit 停止。只发字节、不解析、不主动发 EOF。返回 reason/raw_bytes/sent_bytes/chunks/elapsed_ms/overflow/device_error 统计；reason 只表示服务器端结束状态，端到端完整性须用对端字节数与解码后哈希确认。overflow 是生成返回时的上行缓冲快照，返回后须用 uart_available / uart_read 再确认最新 overflow_total。宿主允许并发或后续请求仍能访问同一服务时，可用 uart_available 查进度、uart_send_cancel 或 uart_close 请求中止。"
    )]
    async fn uart_send_file(
        &self,
        Parameters(args): Parameters<SendFileArgs>,
        cancel_token: CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let options = FileOptions::parse(args.mode.as_deref(), args.chunk_size, args.gap_ms)?;
        if args.max_duration_ms == Some(0) {
            return Err(invalid_params(
                "max_duration_ms 必须 >= 1；不需要时限时请省略该参数",
            ));
        }
        let (file, total_bytes) = open_send_file(&args.path)?;
        let chunks = sendfile::ChunkIter::new(file, options.mode, options.chunk_size, total_bytes);
        let result = self
            .manager
            .send_file(
                &args.port,
                chunks,
                total_bytes,
                options.gap_ms,
                args.max_duration_ms,
                Some(&cancel_token),
            )
            .await;
        Ok(tool_result(result, |outcome| {
            json!({
                "reason": outcome.reason,
                "raw_bytes": outcome.raw_bytes,
                "sent_bytes": outcome.sent_bytes,
                "chunks": outcome.chunks,
                "elapsed_ms": outcome.elapsed_ms,
                "overflow_delta": outcome.overflow_delta,
                "overflow_total": outcome.overflow_total,
                "device_error": outcome.device_error,
                "mode": options.mode.as_str(),
                "chunk_size": options.chunk_size,
                "gap_ms": options.gap_ms,
                "max_duration_ms": args.max_duration_ms,
            })
        }))
    }

    /// 请求中止当前 uart_send_file 传输（无传输时为 no-op）。适用于宿主允许并发，
    /// 或前一次会话/任务已停止等待但服务端传输仍在继续的情况。发送循环在下一个
    /// 检查点退出，通常最多再完成当前一片；返回调用前的发送状态快照供判断。
    #[tool(
        description = "请求中止当前 uart_send_file 文件发送（port 必填；无传输时为 no-op）。适用于宿主允许并发，或后续会话仍能访问正在发送的同一 ser2mcp 服务；返回调用前的发送状态快照。"
    )]
    async fn uart_send_cancel(
        &self,
        Parameters(args): Parameters<SendCancelArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        Ok(tool_result(
            self.manager.cancel_send(&args.port),
            |snapshot| {
                json!({
                    "cancelled": snapshot.active,
                    "send": snapshot,
                })
            },
        ))
    }

    /// 拉取串口上行缓冲：空闲判定（收到最后一个字节后持续 idle_ms 无新数据
    /// 且驱动侧无残留字节）、未读字节数达 max_bytes、或总等待超时 timeout_ms
    /// 三者之一满足时返回全部未读数据。
    /// 返回值含 overflow_delta/overflow_total（缓冲溢出被覆盖丢弃的字节数，>0 表示数据有缺口）。
    #[tool(
        description = "读取串口上行缓冲（port 必填；后台持续囤积，按需拉取）。返回 data、bytes、reason（idle/max_bytes/timeout）、new_data_observed、pending 快照及溢出统计；pending=false 不保证未来无新数据。"
    )]
    async fn uart_read(
        &self,
        Parameters(args): Parameters<ReadArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let options = ReadOptions::parse(
            args.idle_ms,
            args.max_bytes,
            args.timeout_ms,
            args.read_mode.as_deref(),
        )?;
        let result = self
            .manager
            .read(
                &args.port,
                options.idle_ms,
                options.max_bytes,
                options.timeout_ms,
            )
            .await;
        Ok(tool_result(result, |outcome| options.result(outcome)))
    }

    /// 一步完成"发送 + 读取"：先写数据，再按 uart_read 的语义拉取回复；写入与读取
    /// 持有同一全局 I/O 临界区，不会被其它工具调用插入。调用前的历史缓冲
    /// 仍会返回，但只有观察到本次写入后的新上行数据，才允许 idle/max_bytes 收尾。
    /// 适合短命令/无锚点场景（如 AT 查询）；长命令（存在中间静默期）改用 uart_expect。
    #[tool(
        description = "发送数据并等待回复（port 必填；写入与读取在同一 I/O 临界区完成）。历史缓冲仍会返回，但不能单独触发 idle/max_bytes；收尾前至少等到一批写入后的新上行数据。适合短命令；返回 written、data、reason、new_data_observed、pending 快照及溢出统计。"
    )]
    async fn uart_exchange(
        &self,
        Parameters(args): Parameters<ExchangeArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let payload = Payload::parse(&args.data, args.mode.as_deref(), args.newline.as_deref())?;
        let data = payload.newline.append(payload.bytes);
        let options = ReadOptions::parse(
            args.idle_ms,
            args.max_bytes,
            args.timeout_ms,
            args.read_mode.as_deref(),
        )?;
        let result = self
            .manager
            .exchange(
                &args.port,
                &data,
                options.idle_ms,
                options.max_bytes,
                options.timeout_ms,
            )
            .await;
        Ok(tool_result(result, |(written, outcome)| {
            let mut response = options.result(outcome);
            response["written"] = json!(written);
            response["newline"] = json!(payload.newline);
            response
        }))
    }

    /// 等待串口输出中出现指定 pattern（内容匹配，替代 AI 侧 sleep+盲发 的时序编排）。
    /// 可选 `data` 实现"发送+等待"一步完成；命中（或超时）后返回。
    /// `matched=true` 只表示 pattern 按所选原始字节/忽略 ANSI 语义命中，
    /// 不解释设备协议语义。
    /// 默认 `match_scope=buffer`；`new` 只允许调用后新字节触发匹配。对开启输入回显
    /// 的终端，命令回显可能提前命中，应关闭回显或使用输入中不连续出现的输出锚点。
    /// `consume=true`（默认）时取走并返回"截至 pattern 结尾"的内容，pattern 之后
    /// 的字节留在缓冲；`consume=false` 时纯等待、数据不消费（可用 uart_read 取走诊断）。
    #[tool(
        description = "等待串口输出中出现指定 pattern（port、pattern 必填；可选 data 实现\"发送+等待\"）。默认按原始字节匹配；ignore_ansi=true 时匹配跳过常见 ANSI 控制序列，但消费和返回仍保留原始字节。matched 只证明所选语义下命中，不代表设备事务成功。match_scope=buffer（默认）匹配历史未读与新数据；new 只允许调用后到达的字节作为 pattern 起点，但 consume 返回仍可能含历史前缀。consume=true（默认）时返回截至 pattern 末个可见字节的内容。回显终端应避免让输入连续包含只应由实际输出产生的锚点；AT、无回显 MCU 和二进制协议应使用各自的状态码、事务标识或帧字段。"
    )]
    async fn uart_expect(
        &self,
        Parameters(args): Parameters<ExpectArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let pattern = parse_pattern(&args.pattern, args.pattern_mode.as_deref())?;
        let options = expect_options(
            args.timeout_ms,
            args.consume,
            args.match_scope.as_deref(),
            args.ignore_ansi,
        )?;
        let read_mode = ReadMode::parse(args.read_mode.as_deref())?;
        let newline = Newline::parse(args.newline.as_deref())?;
        // 仅当用户提供 data 时，mode 才参与校验。
        let send = args
            .data
            .as_deref()
            .map(|data| {
                InputMode::parse(args.mode.as_deref())?
                    .bytes(data)
                    .map(|bytes| newline.append(bytes))
            })
            .transpose()?;
        let result = self
            .manager
            .expect(&args.port, send.as_deref(), &pattern, options)
            .await;
        Ok(tool_result(result, |outcome| {
            expect_result(outcome, &args.pattern, read_mode, newline, options)
        }))
    }

    /// 等待串口输出中出现指定 pattern，命中后在同一临界区内**立即**发送 `reply`
    /// （等待→命中→发送一步原子完成，消除"expect 返回 → 再调 write"的往返延迟，
    /// 适合 bootdelay 抢窗口等时序敏感场景）。`newline` 作用于 reply；
    /// 超时未命中时不发送 reply。等待未来事件时可用 `match_scope=new`，避免历史
    /// pattern 触发旧事件对应的 reply。
    #[tool(
        description = "等待串口输出中出现指定 pattern 后立即发送 reply（port、pattern、reply 必填；newline 可给 reply 追加行尾；超时未命中不发送）。默认按原始字节匹配；ignore_ansi=true 时匹配跳过常见 ANSI 控制序列，但返回保留原始字节。match_scope=buffer（默认）允许历史未读数据命中；等待未来事件时用 new，避免旧 pattern 触发 reply。matched 只证明所选语义下命中，不代表设备事务成功。返回 matched、written、data 及溢出统计。"
    )]
    async fn uart_expect_send(
        &self,
        Parameters(args): Parameters<ExpectSendArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let pattern = parse_pattern(&args.pattern, args.pattern_mode.as_deref())?;
        let reply = Payload::parse(
            &args.reply,
            args.reply_mode.as_deref(),
            args.newline.as_deref(),
        )?;
        if reply.bytes.is_empty() {
            return Err(invalid_params("reply 不能为空"));
        }
        let data = reply.newline.append(reply.bytes);
        let options = expect_options(
            args.timeout_ms,
            args.consume,
            args.match_scope.as_deref(),
            args.ignore_ansi,
        )?;
        let read_mode = ReadMode::parse(args.read_mode.as_deref())?;
        let result = self
            .manager
            .expect_send(&args.port, &pattern, &data, options)
            .await;
        Ok(tool_result(result, |outcome| {
            expect_result(outcome, &args.pattern, read_mode, reply.newline, options)
        }))
    }

    /// 查询串口状态：是否打开、当前配置、缓冲未读字节数、累计溢出字节数、
    /// 读线程错误、文件发送进度（send 字段）等。
    #[tool(
        description = "查询指定串口的运行状态与缓冲统计（port 必填；open、配置、buffered_bytes、overflow_total、read_error、send 发送进度）。"
    )]
    async fn uart_available(
        &self,
        Parameters(args): Parameters<AvailableArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        Ok(CallToolResult::structured(json!(
            self.manager.available(&args.port)
        )))
    }

    /// 清空缓冲中未读取的上行数据。
    #[tool(description = "清空指定串口环形缓冲中未读取的上行数据（port 必填），返回清掉的字节数。")]
    async fn uart_clear(
        &self,
        Parameters(args): Parameters<ClearArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        Ok(tool_result(
            self.manager.clear(&args.port),
            |cleared| json!({ "cleared": cleared }),
        ))
    }

    /// 关闭串口：若目标端口正在发送文件，先请求取消并等待发送退出（最长 30 秒），
    /// 再停止并回收读线程、释放端口句柄。
    #[tool(
        description = "关闭指定串口并释放端口（port 必填；后续可重新 uart_open）。关闭一经开始会拒绝排队的新普通 I/O/配置；目标端口正在 uart_send_file 时会先请求取消并等待其退出（最长 30 秒），再关闭端口。"
    )]
    async fn uart_close(
        &self,
        Parameters(args): Parameters<CloseArgs>,
    ) -> Result<CallToolResult, McpError> {
        require_port(&args.port)?;
        let result = self.manager.close(&args.port).await;
        Ok(tool_result(result, |()| json!({ "closed": true })))
    }
}

#[tool_handler]
impl ServerHandler for Ser2Mcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("ser2mcp", env!("CARGO_PKG_VERSION")))
            .with_protocol_version(ProtocolVersion::V_2024_11_05)
            .with_instructions(INSTRUCTIONS.to_string())
    }
}

impl Default for Ser2Mcp {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_distinguish_missing_configuration_from_open_defaults() {
        let patch = port_patch(None, None, None, None, None, None).unwrap();
        assert!(patch.baudrate.is_none() && patch.read_timeout_ms.is_none());
        let config = patch.into_config(DEFAULT_BUFFER_SIZE);
        assert_eq!((config.baudrate, config.read_timeout_ms), (115_200, 500));
        assert_eq!(config.buffer_size, 1 << 20);

        let read = ReadOptions::parse(None, None, None, None).unwrap();
        assert_eq!(
            (read.idle_ms, read.max_bytes, read.timeout_ms),
            (300, 65_536, 5_000)
        );
        assert!(matches!(read.mode, ReadMode::Hex));
        let options = expect_options(None, None, None, None).unwrap();
        assert_eq!(options.match_scope, manager::MatchScope::Buffer);
        assert!(options.consume && !options.ignore_ansi);
        assert_eq!(options.timeout_ms, 5_000);
        let file = FileOptions::parse(None, None, None).unwrap();
        assert_eq!(
            (file.mode, file.chunk_size, file.gap_ms),
            (sendfile::SendMode::Text, 256, 0)
        );
    }

    #[test]
    fn read_result_preserves_fallback_mode_and_snapshot() {
        let read = ReadOptions::parse(Some(0), Some(0), Some(0), Some("TeXt")).unwrap();
        assert_eq!((read.idle_ms, read.max_bytes, read.timeout_ms), (0, 1, 0));
        let outcome = manager::ReadOutcome {
            data: vec![0xff, 0x41],
            reason: ReadReason::MaxBytes,
            overflow_delta: 2,
            overflow_total: 9,
            buffered: 3,
            new_data_observed: false,
        };
        assert_eq!(
            read.result(outcome),
            json!({
                "bytes": 2, "data": "FF 41", "mode": "hex (text 降级)",
                "reason": "max_bytes", "overflow_delta": 2, "overflow_total": 9,
                "buffered_bytes": 3, "pending": true, "new_data_observed": false,
            })
        );
    }

    #[test]
    fn expect_result_preserves_raw_data_and_normalizes_labels() {
        let options = expect_options(Some(0), None, Some("NEW"), Some(true)).unwrap();
        let read_mode = ReadMode::parse(Some("TEXT-ESCAPED")).unwrap();
        let newline = Newline::parse(Some("CrLf")).unwrap();
        let outcome = manager::ExpectOutcome {
            matched: true,
            data: b"\x1b[31mOK".to_vec(),
            written: 3,
            reason: manager::ExpectReason::Matched,
            overflow_delta: 0,
            overflow_total: 2,
            buffered: 0,
        };
        assert_eq!(
            expect_result(outcome, "OK", read_mode, newline, options),
            json!({
                "matched": true, "pattern": "OK", "data": "\\x1B[31mOK", "bytes": 7,
                "mode": "text-escaped", "newline": "crlf", "match_scope": "new",
                "ignore_ansi": true, "written": 3, "reason": "matched",
                "overflow_delta": 0, "overflow_total": 2, "buffered_bytes": 0, "pending": false,
            })
        );
    }

    #[test]
    fn open_file_uses_metadata_from_readable_handle() {
        use std::io::Read;
        let (mut file, size) = open_send_file("Cargo.toml").unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(size, contents.len() as u64);
        assert_eq!(contents.as_slice(), include_bytes!("../Cargo.toml"));
        assert!(open_send_file(" ").is_err());
        assert!(open_send_file(".").is_err());
    }

    #[tokio::test]
    async fn validation_order_and_optional_expect_data() {
        let server = Ser2Mcp::new();
        let write = serde_json::from_value(json!({
            "port": "mock", "data": "ZZ", "newline": "CR",
        }))
        .unwrap();
        let error = server.uart_write(Parameters(write)).await.unwrap_err();
        assert!(error.message.contains("newline"));

        // 没有 data 时，mode 不决定任何写入。参数验证通过后应当收到端口未打开的工具错误。
        let expect = serde_json::from_value(json!({
            "port": "mock", "pattern": "41", "mode": "unused",
        }))
        .unwrap();
        let result = server.uart_expect(Parameters(expect)).await.unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(
            result.structured_content.unwrap()["error"]
                .as_str()
                .unwrap()
                .contains("未打开")
        );

        // reply 的非空约束先于超时参数校验，并且行尾本身不能代替 reply。
        let reply = serde_json::from_value(json!({
            "port": "mock", "pattern": "41", "reply": "", "newline": "lf", "timeout_ms": 300_001,
        }))
        .unwrap();
        let error = server
            .uart_expect_send(Parameters(reply))
            .await
            .unwrap_err();
        assert_eq!(error.message, "reply 不能为空");
    }
}

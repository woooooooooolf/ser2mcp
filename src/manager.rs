//! 串口管理器：打开/配置/事件驱动读线程/写/读取/期待匹配/文件发送（uart_send_file 系列）。
//! 每次打开拥有独立的 FIFO 队列，端口名只用于查找当前连接。
//! 状态查询、清缓冲与发送取消不排队。关闭会先中止本连接的等待者。
//!
//! 架构：
//! ```text
//! 上行：串口 ──► 事件驱动读线程(生产者) ──► RingBuf(有界环形缓冲) ──► uart_read/uart_exchange/uart_expect(消费者)
//! 下行：uart_write / uart_send_file ──► 写句柄（本连接内循环写 + flush）──► 串口
//! ```
//! - 读线程只做“读串口 → 写缓冲”，退出时发布读错，唤醒等待者。
//! - 普通读取和匹配共享一个可重读快照，后续数据仍进入活动环形缓冲。
//! - 缓冲写满后覆盖最旧数据并累计溢出计数，数据缺口可被上层检测；
//! - 同一连接内的读写、交换、配置、匹配与文件发送有序执行。关闭一经开始，后续
//!   排队的普通 I/O/配置及仍在等输入的请求会中止，已提交的驱动写入不能撤回；
//! - available/clear/cancel 不进入队列，可在文件发送期间查询、清缓冲或请求取消；
//! - 文件发送在片间及片内每次驱动写入前检查可选时限、取消标志（uart_send_cancel / uart_close）、
//!   客户端取消令牌、端口是否仍打开、读线程致命错误（设备物理断开等）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::ring::RingBuf;
pub use crate::ring::{MAX_BUFFER_SIZE, MAX_PATTERN_SIZE};
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};

mod delivery;
mod driver;
use driver::Driver;
mod error;
pub use error::{ErrorCode, ErrorStage, IoError};
#[cfg(test)]
pub(crate) mod mock;
use delivery::Delivery;
pub use delivery::{DEFAULT_PAGE_BYTES, MAX_PAGE_BYTES, PageSize, ReceivePage, SnapshotInfo};
mod receive;
mod request;
pub use request::PortRequest;
pub(crate) use request::blocking;
use request::{Operation, RequestControl};
use tokio_util::sync::CancellationToken;
mod session;
#[cfg(test)]
mod tests;
mod transfer;

use crate::reader::{ReaderStatus, ReaderThread};
pub(crate) use session::PortConfigPatch;
use transfer::SendState;

type PortHandle = Arc<Mutex<Box<dyn Driver>>>;

/// 支持的最小波特率。
pub const MIN_BAUDRATE: u32 = 50;
/// 支持的最大波特率。
pub const MAX_BAUDRATE: u32 = 4_000_000;
/// 默认波特率（115200）。
pub const DEFAULT_BAUDRATE: u32 = 115200;
/// 串口驱动超时的默认配置值（毫秒）。不同平台的读写句柄设置不完全相同。
/// 命令响应等待时间由 read/exchange/expect 的 timeout_ms 控制。
pub const DEFAULT_READ_TIMEOUT_MS: u64 = 500;
/// 默认上行环形缓冲大小（1 MiB），写满覆盖最旧数据并计数溢出。
pub const DEFAULT_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
/// 默认空闲判定阈值（毫秒）：收到最后一个字节后持续该时长无新数据
/// 且驱动侧无残留字节，视为一次响应结束。
pub const DEFAULT_IDLE_MS: u64 = 300;
/// 默认单次拉取触发上限（64 KiB）：未读字节数达到该值立即返回。
pub const DEFAULT_MAX_BYTES: usize = 64 * 1024;
/// 默认总等待超时（毫秒）。
pub const DEFAULT_TIMEOUT_MS: u64 = 5000;
/// 读取/交换工具允许的最大总等待时间（毫秒，5 分钟）。
pub const MAX_READ_TIMEOUT_MS: u64 = 300_000;
/// `uart_expect` / `uart_expect_send` 的 `timeout_ms` 上限（毫秒，5 分钟）。
///
/// 限制匹配占用本连接队列的时间。其它串口仍可独立工作。
pub const MAX_EXPECT_TIMEOUT_MS: u64 = MAX_READ_TIMEOUT_MS;
/// `uart_send_file` 的 `gap_ms` 上限（毫秒，1 分钟）。
///
/// 文件发送独占本连接的普通 I/O，限制过长的片间等待。
pub const MAX_SEND_GAP_MS: u64 = 60_000;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 规范化后的串口运行时配置。
#[derive(Debug, Clone)]
pub struct PortConfig {
    /// 波特率（bps）。
    pub baudrate: u32,
    /// 数据位（5-8）。
    pub data_bits: DataBits,
    /// 校验位。
    pub parity: Parity,
    /// 停止位（1 或 2）。
    pub stop_bits: StopBits,
    /// 流控方式。
    pub flow_control: FlowControl,
    /// 用户配置的串口超时（毫秒），实际读写行为与平台有关。
    pub read_timeout_ms: u64,
    /// 上行环形缓冲大小（字节）。
    pub buffer_size: usize,
}

impl Default for PortConfig {
    fn default() -> Self {
        Self {
            baudrate: DEFAULT_BAUDRATE,
            data_bits: DataBits::Eight,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow_control: FlowControl::None,
            read_timeout_ms: DEFAULT_READ_TIMEOUT_MS,
            buffer_size: DEFAULT_BUFFER_SIZE,
        }
    }
}

/// 解析校验：数据位（5-8）。
pub fn parse_data_bits(v: u8) -> Result<DataBits, String> {
    match v {
        5 => Ok(DataBits::Five),
        6 => Ok(DataBits::Six),
        7 => Ok(DataBits::Seven),
        8 => Ok(DataBits::Eight),
        _ => Err(format!("data_bits 仅支持 5-8，收到 {v}")),
    }
}

/// 解析校验：停止位（1 或 2）。
pub fn parse_stop_bits(v: u8) -> Result<StopBits, String> {
    match v {
        1 => Ok(StopBits::One),
        2 => Ok(StopBits::Two),
        _ => Err(format!("stop_bits 仅支持 1 或 2，收到 {v}")),
    }
}

/// 解析校验：波特率（合理范围 50-4,000,000）。
pub fn parse_baudrate(v: u32) -> Result<u32, String> {
    if !(MIN_BAUDRATE..=MAX_BAUDRATE).contains(&v) {
        return Err(format!("baudrate 超出合理范围 (50-4,000,000)，收到 {v}"));
    }
    Ok(v)
}

/// 串口信息（`uart_list_ports` 返回值）。
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PortInfo {
    /// 串口名，如 `COM3`（Windows）或 `/dev/ttyUSB0`（Linux/macOS）。
    pub name: String,
    /// 端口类型：`usb` / `bluetooth` / `pci` / `unknown`。
    #[schemars(extend("enum" = ["usb", "bluetooth", "pci", "unknown"]))]
    pub port_type: String,
    /// 人类可读描述（USB 设备为 vid/pid/序列号/产品名）。
    pub description: String,
}

/// 读取结果（`uart_read` / `uart_exchange` 返回值）。
#[derive(Debug)]
pub struct ReadOutcome {
    /// 本次返回的一页数据与快照位置。
    pub page: ReceivePage,
    /// 返回原因（idle / max_bytes / timeout / page / device_error）。
    pub reason: ReadReason,
    /// 读线程致命错误。即使断开，仍可取回快照及活动缓冲中的尾数据。
    pub read_error: Option<String>,
    /// 已观察到挂断，读线程仍在排空驱动尾字节。此时空缓冲并非最终状态。
    pub draining: bool,
    /// 本次调用开始（`uart_exchange` 为写入开始）后，是否观察到新的上行数据。
    ///
    /// 返回数据仍可能包含调用前的历史缓冲；本字段只描述是否出现过新的读线程写入。
    pub new_data_observed: bool,
}

/// 读取返回原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadReason {
    /// 续取或复读历史快照，没有等待设备。
    Page,
    /// 读线程异常退出，已停止等待。
    DeviceError,
    /// 空闲判定：有未读数据且持续 idle_ms 无新字节。
    Idle,
    /// 未读字节数达到 max_bytes 上限（防缓冲堆积）。
    MaxBytes,
    /// 达到 timeout_ms 总超时（无数据或持续有数据但未空闲）。
    Timeout,
}

/// 单次 read/exchange 的收尾条件。
#[derive(Debug, Clone, Copy)]
struct ReadLimits {
    idle_ms: u64,
    max_bytes: usize,
    timeout_ms: u64,
    /// exchange 需要观察到调用后新的上行写入；普通 read 不设门槛。
    require_revision_after: Option<u64>,
}

/// 期待匹配结果（`uart_expect` / `uart_expect_send` 返回值）。
#[derive(Debug)]
pub struct ExpectOutcome {
    /// 是否在截止时间前匹配到完整 pattern，第一页不一定包含标记。
    pub matched: bool,
    /// 截获的前缀按页交付。未命中或不消费时本页为空。
    pub page: ReceivePage,
    /// 读线程致命错误。断开会中止仍在等待的自动回复。
    pub read_error: Option<String>,
    /// 已观察到挂断，读线程仍在排空驱动尾字节。此时空缓冲并非最终状态。
    pub draining: bool,
    /// 本次调用实际写入的字节数（`uart_expect` 传 `data` 时 / `uart_expect_send` 的
    /// `reply`；超时未命中时不发送 reply，该字段为发送侧的字节数）。
    pub written: usize,
    /// 返回原因（matched / timeout / device_error）。
    pub reason: ExpectReason,
}

/// `uart_expect` 系列允许参与匹配的缓冲范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchScope {
    /// 当前未读缓冲和调用后新到达的数据都参与匹配（兼容现有行为）。
    Buffer,
    /// 只允许调用开始后新到达的字节作为 pattern 起点。
    New,
}

/// `uart_expect` / `uart_expect_send` 的匹配与消费选项。
#[derive(Debug, Clone, Copy)]
pub struct ExpectOptions {
    /// 总等待超时（毫秒）。
    pub timeout_ms: u64,
    /// 命中后是否截取至 pattern 末尾并按页交付。
    pub consume: bool,
    /// 允许参与匹配的缓冲范围。
    pub match_scope: MatchScope,
    /// 匹配时是否忽略常见 ANSI 控制序列；原始缓冲与返回数据不变。
    pub ignore_ansi: bool,
}

/// 期待匹配返回原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExpectReason {
    /// 读线程异常退出，保留尚未消费的尾部。
    DeviceError,
    /// 在超时前匹配到 pattern。
    Matched,
    /// 达到 timeout_ms 总超时仍未匹配（数据不消费，留在缓冲供诊断）。
    Timeout,
}

/// 运行时状态快照（`uart_available` 返回值）。
#[derive(Debug, Default, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AvailableInfo {
    /// 串口是否已打开。
    pub open: bool,
    /// 已打开的串口名（未打开时为 `None`）。
    pub port: Option<String>,
    /// 当前波特率。
    #[schemars(range(min = MIN_BAUDRATE, max = MAX_BAUDRATE))]
    pub baudrate: Option<u32>,
    /// 当前数据位（5-8）。
    #[schemars(range(min = 5, max = 8))]
    pub data_bits: Option<u8>,
    /// 当前校验位（none/even/odd）。
    #[schemars(extend("enum" = ["none", "even", "odd", null]))]
    pub parity: Option<String>,
    /// 当前停止位（1 或 2）。
    #[schemars(range(min = 1, max = 2))]
    pub stop_bits: Option<u8>,
    /// 当前流控（none/software/hardware）。
    #[schemars(extend("enum" = ["none", "software", "hardware", null]))]
    pub flow_control: Option<String>,
    /// 已配置的驱动超时（毫秒）。Windows 写总超时常量取该值，读兜底最多 100 毫秒。
    #[schemars(range(min = 0, max = MAX_READ_TIMEOUT_MS))]
    pub read_timeout_ms: Option<u64>,
    /// 环形缓冲容量（字节）。
    #[schemars(range(min = 1, max = MAX_BUFFER_SIZE))]
    pub buffer_size: Option<usize>,
    /// 打开时驱动是否确认已清除输入。未要求清除或会话未打开时为空。
    pub input_discarded: Option<bool>,
    /// 驱动清除失败时的诊断信息。关闭时清除记录。
    pub discard_error: Option<String>,
    /// 最近一次非空接收快照，已读完仍可按 ID 和偏移重读。
    pub snapshot: Option<SnapshotInfo>,
    /// 快照未交付字节数与活动缓冲未读字节数之和。
    #[schemars(range(max = 2 * MAX_BUFFER_SIZE))]
    pub buffered_bytes: usize,
    /// 当前是否存在未读缓冲数据（`buffered_bytes > 0` 的便捷快照）。
    pub pending: bool,
    /// 累计溢出字节数（缓冲写满被覆盖丢弃）。
    pub overflow_total: u64,
    /// 读线程的致命错误（端口被拔等），正常时为 `None`。
    pub read_error: Option<String>,
    /// 已观察到挂断，读线程仍在排空驱动尾字节。此时空缓冲并非最终状态。
    pub draining: bool,
    /// 文件发送状态（`uart_send_file` 进行中/最近一次结果）。
    pub send: SendProgress,
}

/// 文件发送的进度快照（`uart_available` 的 `send` 字段）。
#[derive(Debug, Clone, Default, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendProgress {
    /// 是否正在发送文件。
    pub active: bool,
    /// 最近一次发送的结束原因：completed / duration_limit / cancelled / device_error / error；
    /// 无发送记录时为 `None`。
    #[schemars(extend("enum" = ["completed", "duration_limit", "cancelled", "device_error", "error", null]))]
    pub last_reason: Option<String>,
    /// 驱动已接受的字节数（含失败片中的短写，base64 模式含换行），不保证对端收到。
    pub sent_bytes: u64,
    /// 本次发送的原始文件字节数（base64 模式为编码前字节数）。
    pub total_bytes: u64,
    /// 完整写入并刷新成功的非空输出片数，片内驱动调用不另计。
    pub chunks: u64,
}
/// `uart_send_file` 的返回统计。
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendFileOutcome {
    /// 结束原因：completed（输出已刷新且源文件结尾检查通过）/ duration_limit（显式时限
    /// 到达）/ cancelled（被 `uart_send_cancel`、`uart_close` 或客户端取消通知
    /// 中止）/ device_error（读线程致命错误，如串口设备物理断开）。
    #[schemars(extend("enum" = ["completed", "duration_limit", "cancelled", "device_error"]))]
    pub reason: String,
    /// 原始文件字节数（base64 模式下为编码前字节数）。
    pub raw_bytes: u64,
    /// 驱动已接受的输出字节数，含未完成片的已写部分及 Base64 换行。
    pub sent_bytes: u64,
    /// 完整写入并刷新成功的非空输出片数，片内驱动调用不另计。
    pub chunks: u64,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 本次发送开始到返回快照之间，读线程已写入环形缓冲的溢出增量。
    /// 串口驱动或线路中尚未搬入缓冲的上行字节可能让后续累计值继续增长。
    pub overflow_delta: u64,
    /// 生成返回快照时，环形缓冲的累计溢出字节数。
    pub overflow_total: u64,
    /// 读线程致命错误（`reason="device_error"` 时非空；正常为 `None`）。
    pub device_error: Option<String>,
}

/// 每次打开新建。请求只绑定本代队列，不持有驱动或读线程。
#[derive(Default)]
struct SessionQueue {
    io: Arc<tokio::sync::Mutex<()>>,
    closing: AtomicUsize,
}

struct ActivePort {
    // 先停止并回收读线程，再释放最后的写入句柄。
    _reader: Option<ReaderThread>,
    port: PortHandle,
    state: PortState,
    session: Arc<SessionQueue>,
    // 同一次关闭唤醒所有已绑定的普通请求。撤销关闭后，新请求使用新的令牌。
    interrupt: CancellationToken,
}

/// 捕获本次打开的配置和状态引用，释放端口表锁后才访问交付锁与环形缓冲。
/// 此视图既不占用 I/O 队列，也不延长驱动句柄的寿命。
#[derive(Clone)]
struct PortState {
    // 只在发布或采样时加锁，绝不跨越驱动调用。
    config: Arc<Mutex<PortConfig>>,
    port_name: String,
    buffer: Arc<RingBuf>,
    read_error: ReaderStatus,
    discard: Option<Result<(), String>>,
    delivery: Arc<Mutex<Delivery>>,
    send: Arc<SendState>,
}

impl PortState {
    fn snapshot(&self) -> AvailableInfo {
        let delivery = self.delivery.lock().unwrap();
        let (read_error, draining) = self.read_error.snapshot();
        let (live, overflow_total) = self.buffer.stats();
        let buffered = live + delivery.remaining();
        let cfg = self.config.lock().unwrap();
        AvailableInfo {
            open: true,
            input_discarded: self.discard.as_ref().map(Result::is_ok),
            discard_error: self
                .discard
                .as_ref()
                .and_then(|r| r.as_ref().err())
                .cloned(),
            port: Some(self.port_name.clone()),
            baudrate: Some(cfg.baudrate),
            data_bits: Some(data_bits_to_u8(cfg.data_bits)),
            parity: Some(
                match cfg.parity {
                    Parity::None => "none",
                    Parity::Even => "even",
                    Parity::Odd => "odd",
                }
                .into(),
            ),
            stop_bits: Some(stop_bits_to_u8(cfg.stop_bits)),
            flow_control: Some(
                match cfg.flow_control {
                    FlowControl::None => "none",
                    FlowControl::Hardware => "hardware",
                    FlowControl::Software => "software",
                }
                .into(),
            ),
            read_timeout_ms: Some(cfg.read_timeout_ms),
            buffer_size: Some(cfg.buffer_size),
            snapshot: delivery.info(),
            buffered_bytes: buffered,
            pending: buffered > 0,
            overflow_total,
            read_error,
            draining,
            send: self.send.snapshot(),
        }
    }
}

impl ActivePort {
    /// 关闭开始后，不允许排队的普通 I/O/配置在最终释放句柄前继续执行。
    fn ensure_io_allowed(&self) -> Result<(), IoError> {
        if self.session.closing.load(Ordering::SeqCst) != 0 {
            Err(IoError::new(
                ErrorCode::PortClosing,
                ErrorStage::Prepare,
                format!(
                    "端口 {} 正在关闭，拒绝新的 I/O；请等待 uart_close 返回后再按需 uart_open",
                    self.state.port_name
                ),
            )
            .with_field("port"))
        } else {
            Ok(())
        }
    }
}

/// 同名连接的注册与回收在一张表内交接。驱动初始化和析构期间只保留名字。
#[derive(Default)]
struct Registry {
    active: HashMap<String, ActivePort>,
    transitions: HashMap<String, session::Transition>,
}

/// 串口管理器。端口表只用于按名称查找、绑定及发布连接。
#[derive(Default)]
pub struct SerialManager {
    registry: Arc<Mutex<Registry>>,
}

impl SerialManager {
    /// 创建串口管理器（默认关闭状态）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 枚举本机可用串口。
    pub fn list_ports(&self) -> Result<Vec<PortInfo>, IoError> {
        let ports = serialport::available_ports().map_err(|e| {
            IoError::new(
                ErrorCode::ListFailed,
                ErrorStage::List,
                format!("枚举串口失败: {e}"),
            )
        })?;
        Ok(ports
            .into_iter()
            .map(|p| PortInfo {
                name: p.port_name,
                port_type: match &p.port_type {
                    serialport::SerialPortType::UsbPort(_info) => "usb".into(),
                    serialport::SerialPortType::BluetoothPort => "bluetooth".into(),
                    serialport::SerialPortType::PciPort => "pci".into(),
                    serialport::SerialPortType::Unknown => "unknown".into(),
                },
                description: match &p.port_type {
                    serialport::SerialPortType::UsbPort(info) => format!(
                        "vid={:04x} pid={:04x} serial={} product={}",
                        info.vid,
                        info.pid,
                        info.serial_number.as_deref().unwrap_or(""),
                        info.product.as_deref().unwrap_or("")
                    ),
                    _ => String::new(),
                },
            })
            .collect())
    }

    fn state(&self, name: &str) -> Option<PortState> {
        self.registry
            .lock()
            .unwrap()
            .active
            .get(name)
            .map(|port| port.state.clone())
    }

    /// 同步查询当前连接。不会等待串口驱动或普通 I/O 队列。
    pub fn available(&self, port_name: &str) -> AvailableInfo {
        self.state(port_name)
            .map(|state| state.snapshot())
            .unwrap_or_default()
    }

    /// 在分派任务之前绑定本代状态，避免慢查询在同名重开之后才查表。
    pub async fn available_async(&self, name: &str) -> Result<AvailableInfo, IoError> {
        let Some(state) = self.state(name) else {
            return Ok(AvailableInfo::default());
        };
        blocking(ErrorStage::Snapshot, move || Ok(state.snapshot())).await
    }
}

impl Registry {
    fn unavailable(&self, name: &str) -> IoError {
        if matches!(
            self.transitions.get(name),
            Some(session::Transition::Closing)
        ) {
            return IoError::new(
                ErrorCode::PortClosing,
                ErrorStage::Prepare,
                format!("端口 {name} 正在回收，请等待关闭完成"),
            )
            .with_field("port");
        }
        let message = if self.transitions.contains_key(name) {
            format!("端口 {name} 正在打开，请等待 uart_open 完成")
        } else {
            format!("端口 {name} 未打开，请先调用 uart_open")
        };
        IoError::new(ErrorCode::PortNotOpen, ErrorStage::Prepare, message).with_field("port")
    }
}

fn session_changed(name: &str) -> IoError {
    IoError::new(
        ErrorCode::SessionChanged,
        ErrorStage::Prepare,
        format!("端口 {name} 已重新打开，拒绝在新连接上执行旧请求"),
    )
    .with_field("port")
}

fn data_bits_to_u8(v: DataBits) -> u8 {
    match v {
        DataBits::Five => 5,
        DataBits::Six => 6,
        DataBits::Seven => 7,
        DataBits::Eight => 8,
    }
}

fn stop_bits_to_u8(v: StopBits) -> u8 {
    match v {
        StopBits::One => 1,
        StopBits::Two => 2,
    }
}

/// 调用方持有当前连接的独占许可。短写后复查停止原因，仅累计驱动明确接受的字节数。
fn write_locked(
    port: &PortHandle,
    data: &[u8],
    check: impl Fn() -> Result<(), IoError>,
) -> Result<usize, IoError> {
    let mut port = port.lock().unwrap();
    let mut accepted = 0;
    while accepted < data.len() {
        check().map_err(|e| e.at(ErrorStage::Write).after_write(accepted))?;
        accepted +=
            write_some(port.as_mut(), &data[accepted..]).map_err(|e| e.after_write(accepted))?;
    }
    flush_driver(port.as_mut()).map_err(|e| e.after_write(accepted))?;
    Ok(accepted)
}

// 普通命令和文件共用单次系统调用的诊断，进度和终态由各自的调用方结算。
fn write_some(port: &mut dyn SerialPort, data: &[u8]) -> Result<usize, IoError> {
    let failed = |message| IoError::new(ErrorCode::WriteFailed, ErrorStage::Write, message);
    match port.write(data) {
        Ok(0) => Err(failed("写入失败: 串口返回 0 字节".into())),
        Ok(n) => Ok(n),
        Err(error) => Err(failed(format!("写入失败: {error}"))),
    }
}

fn flush_driver(port: &mut dyn SerialPort) -> Result<(), IoError> {
    port.flush().map_err(|error| {
        IoError::new(
            ErrorCode::FlushFailed,
            ErrorStage::Flush,
            format!("flush 失败: {error}"),
        )
    })
}

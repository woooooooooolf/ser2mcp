//! 输入类型同时决定 JSON Schema、默认值与反序列化。跨字段规则集中在 contract 中应用。
use super::contract::{Arguments, Rule, invalid};
use crate::manager::{self, IoError, PortConfigPatch};
use crate::sendfile::{self, SendMode};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, de};
use std::borrow::Cow;

// 每个数字字段的存储类型、范围、默认值只声明一次。驱动调用不会看到截断后的数字。
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(transparent)]
pub(super) struct Limit<T, const MIN: u64, const MAX: u64, const DEFAULT: u64>(pub T);

impl<T: TryFrom<u64>, const MIN: u64, const MAX: u64, const DEFAULT: u64> Default
    for Limit<T, MIN, MAX, DEFAULT>
{
    fn default() -> Self {
        const {
            assert!(MIN <= DEFAULT && DEFAULT <= MAX);
        }
        Self(T::try_from(DEFAULT).ok().expect("默认值须可由字段类型表示"))
    }
}

impl<'de, T: TryFrom<u64>, const MIN: u64, const MAX: u64, const DEFAULT: u64> Deserialize<'de>
    for Limit<T, MIN, MAX, DEFAULT>
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // stdio 在构造 Value 前精确归一化数值。其他入口传入的 f64
        // 已无法还原原始有效位，只允许安全范围内的整数值。
        let number = serde_json::Number::deserialize(d)?;
        let n = if let Some(n) = number.as_u64() {
            n
        } else if let Some(n) = number.as_f64()
            && (0.0..(1u64 << 53) as f64).contains(&n)
            && n.fract() == 0.0
        {
            n as u64
        } else {
            return Err(de::Error::custom("需要可表示的非负整数"));
        };
        if !(MIN..=MAX).contains(&n) {
            return Err(de::Error::custom(format!(
                "必须为 {MIN} 到 {MAX} 之间的整数"
            )));
        }
        T::try_from(n)
            .map(Self)
            .map_err(|_| de::Error::custom("整数超出此平台可表示的范围"))
    }
}

impl<T, const MIN: u64, const MAX: u64, const DEFAULT: u64> JsonSchema
    for Limit<T, MIN, MAX, DEFAULT>
{
    fn schema_name() -> Cow<'static, str> {
        format!("Integer_{MIN}_{MAX}_{DEFAULT}").into()
    }
    fn inline_schema() -> bool {
        true
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({"type":"integer","minimum":MIN,"maximum":MAX})
    }
}

type Baudrate = Limit<
    u32,
    { manager::MIN_BAUDRATE as u64 },
    { manager::MAX_BAUDRATE as u64 },
    { manager::DEFAULT_BAUDRATE as u64 },
>;
type DataBits = Limit<u8, 5, 8, 8>;
type StopBits = Limit<u8, 1, 2, 1>;
type DriverTimeout =
    Limit<u64, 0, { manager::MAX_READ_TIMEOUT_MS }, { manager::DEFAULT_READ_TIMEOUT_MS }>;
type Idle = Limit<u64, 0, { manager::MAX_READ_TIMEOUT_MS }, { manager::DEFAULT_IDLE_MS }>;
type Timeout = Limit<u64, 0, { manager::MAX_READ_TIMEOUT_MS }, { manager::DEFAULT_TIMEOUT_MS }>;
type Capacity =
    Limit<usize, 1, { manager::MAX_BUFFER_SIZE as u64 }, { manager::DEFAULT_BUFFER_SIZE as u64 }>;
type Trigger =
    Limit<usize, 1, { manager::MAX_BUFFER_SIZE as u64 }, { manager::DEFAULT_MAX_BYTES as u64 }>;
type Offset = Limit<usize, 0, { manager::MAX_BUFFER_SIZE as u64 - 1 }, 0>;
type Chunk =
    Limit<usize, 1, { sendfile::MAX_CHUNK_SIZE as u64 }, { sendfile::DEFAULT_CHUNK_SIZE as u64 }>;
type Gap = Limit<u64, 0, { manager::MAX_SEND_GAP_MS }, 0>;
type DurationLimit = Limit<u64, 1, { u64::MAX }, 1>;
type RawSize = Limit<u64, 0, { u64::MAX }, 0>;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub(super) enum InputMode {
    #[default]
    Hex,
    Text,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(inline)]
pub(super) enum ReadMode {
    #[default]
    Hex,
    Text,
    TextEscaped,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub(super) enum Newline {
    #[default]
    None,
    Lf,
    CrLf,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub(super) enum Scope {
    #[default]
    Buffer,
    New,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub(super) enum Parity {
    #[default]
    None,
    Even,
    Odd,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub(super) enum FlowControl {
    #[default]
    None,
    Software,
    Hardware,
}

impl From<Parity> for serialport::Parity {
    fn from(v: Parity) -> Self {
        match v {
            Parity::None => Self::None,
            Parity::Even => Self::Even,
            Parity::Odd => Self::Odd,
        }
    }
}
impl From<FlowControl> for serialport::FlowControl {
    fn from(v: FlowControl) -> Self {
        match v {
            FlowControl::None => Self::None,
            FlowControl::Software => Self::Software,
            FlowControl::Hardware => Self::Hardware,
        }
    }
}
impl From<Scope> for manager::MatchScope {
    fn from(v: Scope) -> Self {
        match v {
            Scope::Buffer => Self::Buffer,
            Scope::New => Self::New,
        }
    }
}

impl InputMode {
    fn decode(self, field: &str, value: &str) -> Result<Vec<u8>, IoError> {
        match self {
            Self::Hex => crate::hex::decode(value).map_err(|e| invalid(field, e)),
            Self::Text => Ok(value.as_bytes().to_vec()),
        }
    }

    pub fn pattern(self, value: &str) -> Result<Vec<u8>, IoError> {
        let raw = self.decode("pattern", value)?;
        if raw.is_empty() || raw.len() > manager::MAX_PATTERN_SIZE {
            return Err(invalid(
                "pattern",
                format!("解码后需要 1 到 {} 字节", manager::MAX_PATTERN_SIZE),
            ));
        }
        Ok(raw)
    }

    pub fn payload(self, field: &str, value: &str, newline: Newline) -> Result<Vec<u8>, IoError> {
        let mut raw = self.decode(field, value)?;
        if raw.is_empty() && (field == "reply" || newline == Newline::None) {
            return Err(invalid(field, "有效载荷不能为空"));
        }
        match newline {
            Newline::None => {}
            Newline::Lf => raw.push(b'\n'),
            Newline::CrLf => raw.extend_from_slice(b"\r\n"),
        }
        Ok(raw)
    }
}

fn enabled() -> bool {
    true
}
fn text_file() -> SendMode {
    SendMode::Text
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EmptyArgs {}
impl Arguments for EmptyArgs {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PortArgs {
    /// 串口名，后续调用须使用同一名称。
    pub port: String,
}
impl Arguments for PortArgs {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OpenArgs {
    /// 串口名，例如 COM3 或 /dev/ttyUSB0。
    pub port: String,
    #[serde(default)]
    pub baudrate: Baudrate,
    #[serde(default)]
    pub data_bits: DataBits,
    #[serde(default)]
    pub parity: Parity,
    #[serde(default)]
    pub stop_bits: StopBits,
    #[serde(default)]
    pub flow_control: FlowControl,
    /// 驱动超时毫秒数。Windows 写总超时常量取该值，读兜底取该值和 100 的较小者。0 表示立即读且不设写总时限。等待响应另用 timeout_ms。
    #[serde(default)]
    pub read_timeout_ms: DriverTimeout,
    /// 实时环形缓冲容量。另保留至多同等大小的可重读快照。
    #[serde(default)]
    pub buffer_size: Capacity,
    /// 打开时尝试清空驱动残留输入，检查 input_discarded 和 discard_error。
    #[serde(default = "enabled")]
    pub discard_on_open: bool,
}
impl Arguments for OpenArgs {}

impl OpenArgs {
    pub fn config(&self) -> Result<manager::PortConfig, IoError> {
        Ok(manager::PortConfig {
            baudrate: self.baudrate.0,
            data_bits: manager::parse_data_bits(self.data_bits.0)
                .map_err(|e| invalid("data_bits", e))?,
            parity: self.parity.into(),
            stop_bits: manager::parse_stop_bits(self.stop_bits.0)
                .map_err(|e| invalid("stop_bits", e))?,
            flow_control: self.flow_control.into(),
            read_timeout_ms: self.read_timeout_ms.0,
            buffer_size: self.buffer_size.0,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigureArgs {
    pub port: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Baudrate")]
    pub baudrate: Option<Baudrate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "DataBits")]
    pub data_bits: Option<DataBits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Parity")]
    pub parity: Option<Parity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "StopBits")]
    pub stop_bits: Option<StopBits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "FlowControl")]
    pub flow_control: Option<FlowControl>,
    /// 驱动超时毫秒数。Windows 写总超时常量取该值，读兜底取该值和 100 的较小者。0 表示立即读且不设写总时限。等待响应另用 timeout_ms。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "DriverTimeout")]
    pub read_timeout_ms: Option<DriverTimeout>,
}
impl Arguments for ConfigureArgs {
    const RULES: &'static [Rule] = &[Rule::MinProperties(2)];
}

impl ConfigureArgs {
    pub fn patch(&self) -> Result<PortConfigPatch, IoError> {
        Ok(PortConfigPatch {
            baudrate: self.baudrate.map(|v| v.0),
            data_bits: self
                .data_bits
                .map(|v| manager::parse_data_bits(v.0))
                .transpose()
                .map_err(|e| invalid("data_bits", e))?,
            parity: self.parity.map(Into::into),
            stop_bits: self
                .stop_bits
                .map(|v| manager::parse_stop_bits(v.0))
                .transpose()
                .map_err(|e| invalid("stop_bits", e))?,
            flow_control: self.flow_control.map(Into::into),
            read_timeout_ms: self.read_timeout_ms.map(|v| v.0),
        })
    }
}

type PageBytes =
    Limit<usize, 1, { manager::MAX_PAGE_BYTES as u64 }, { manager::DEFAULT_PAGE_BYTES as u64 }>;
impl PageBytes {
    pub fn page_size(self) -> manager::PageSize {
        manager::PageSize::try_from(self.0).expect("页大小由同一组常量校验")
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WriteArgs {
    pub port: String,
    /// 十六进制字节或 UTF-8 文本。只有显式发送行尾时才可留空。
    pub data: String,
    #[serde(default)]
    pub mode: InputMode,
    #[serde(default)]
    pub newline: Newline,
}
impl Arguments for WriteArgs {
    const RULES: &'static [Rule] = &[Rule::Payload];
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadArgs {
    pub port: String,
    /// 实时读取时判定静默的毫秒数，默认 300。
    #[serde(default)]
    pub idle_ms: Idle,
    /// 实时读取的就绪阈值，默认 65536，和单页大小相互独立。
    #[serde(default)]
    pub max_bytes: Trigger,
    /// 实时读取超时毫秒数，默认 5000。指定快照时省略等待参数。
    #[serde(default)]
    pub timeout_ms: Timeout,
    #[serde(default)]
    pub read_mode: ReadMode,
    /// 每页原始字节数上限。
    #[serde(default)]
    pub limit_bytes: PageBytes,
    /// 指定快照时同时传 offset，省略等待参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub snapshot_id: Option<String>,
    /// 原始字节偏移，不能跳过尚未交付的区间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Offset")]
    pub offset: Option<Offset>,
}

impl Arguments for ReadArgs {
    const RULES: &'static [Rule] = &[
        Rule::Requires("snapshot_id", "offset"),
        Rule::Requires("offset", "snapshot_id"),
        Rule::Excludes("snapshot_id", &["idle_ms", "max_bytes", "timeout_ms"]),
    ];
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ExchangeArgs {
    pub port: String,
    pub data: String,
    #[serde(default)]
    pub mode: InputMode,
    #[serde(default)]
    pub newline: Newline,
    #[serde(default)]
    pub idle_ms: Idle,
    /// 观察到新输入后才可能触发收尾。
    #[serde(default)]
    pub max_bytes: Trigger,
    #[serde(default)]
    pub timeout_ms: Timeout,
    #[serde(default)]
    pub read_mode: ReadMode,
    /// 每页原始字节数上限，余页只用 uart_read 取回。
    #[serde(default)]
    pub limit_bytes: PageBytes,
}
impl Arguments for ExchangeArgs {
    const RULES: &'static [Rule] = &[Rule::Payload];
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectArgs {
    pub port: String,
    /// 按字节匹配，解码后须能放入缓冲，最多 65536 字节。
    #[schemars(length(min = 1))]
    pub pattern: String,
    #[serde(default)]
    pub pattern_mode: InputMode,
    #[serde(default)]
    pub timeout_ms: Timeout,
    /// 命中时截取到标记末尾并按页返回。false 会保留标记。
    #[serde(default = "enabled")]
    pub consume: bool,
    #[serde(default)]
    pub match_scope: Scope,
    #[serde(default)]
    pub ignore_ansi: bool,
    /// 可选的先发数据，提供时默认 mode=hex、newline=none。省略时不要传 mode 和 newline。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub data: Option<String>,
    #[serde(default)]
    pub mode: InputMode,
    #[serde(default)]
    pub newline: Newline,
    #[serde(default)]
    pub read_mode: ReadMode,
    #[serde(default)]
    pub limit_bytes: PageBytes,
}
impl Arguments for ExpectArgs {
    const RULES: &'static [Rule] = &[
        Rule::Requires("mode", "data"),
        Rule::Requires("newline", "data"),
        Rule::Payload,
    ];
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectSendArgs {
    pub port: String,
    /// 按字节匹配，解码后须能放入缓冲，最多 65536 字节。
    #[schemars(length(min = 1))]
    pub pattern: String,
    /// 自动回复在附加行尾前必须非空。
    #[schemars(length(min = 1))]
    pub reply: String,
    #[serde(default)]
    pub pattern_mode: InputMode,
    #[serde(default)]
    pub reply_mode: InputMode,
    #[serde(default)]
    pub newline: Newline,
    #[serde(default)]
    pub timeout_ms: Timeout,
    #[serde(default = "enabled")]
    pub consume: bool,
    #[serde(default)]
    pub match_scope: Scope,
    #[serde(default)]
    pub ignore_ansi: bool,
    #[serde(default)]
    pub read_mode: ReadMode,
    #[serde(default)]
    pub limit_bytes: PageBytes,
}
impl Arguments for ExpectSendArgs {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SendFileArgs {
    pub port: String,
    /// 服务器进程可读的普通文件，需确认路径与目标设备已获用户授权。
    pub path: String,
    /// 传估算的 file_size，base64 也使用编码前的原始长度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "RawSize")]
    pub expected_raw_bytes: Option<RawSize>,
    /// text 原样发送文件字节，base64 连续编码并按行折行。
    #[serde(default = "text_file")]
    pub mode: SendMode,
    #[serde(default)]
    pub chunk_size: Chunk,
    /// 相邻两个非空输出片之间的间隔。最后一片之后不等待。
    #[serde(default)]
    pub gap_ms: Gap,
    /// 从开始传输计时。到期后不再提交新的写入，无法强制中断在途驱动调用或文件读取。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "DurationLimit")]
    pub max_duration_ms: Option<DurationLimit>,
}
impl Arguments for SendFileArgs {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SendEstimateArgs {
    pub path: String,
    #[serde(default = "text_file")]
    pub mode: SendMode,
    #[serde(default)]
    pub chunk_size: Chunk,
    /// 相邻非空输出片之间的等待毫秒数，末片之后不计等待。
    #[serde(default)]
    pub gap_ms: Gap,
    #[serde(default)]
    pub baudrate: Baudrate,
}
impl Arguments for SendEstimateArgs {}

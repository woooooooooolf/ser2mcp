//! 错误代码表示原因，阶段表示发生位置。显示文字可独立调整。
use super::SnapshotInfo;

/// 工具执行失败的机器可读原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 参数不合法。
    InvalidArgument,
    /// 端口未打开。
    PortNotOpen,
    /// 端口已打开。
    PortAlreadyOpen,
    /// 正在关闭或旧请求已被关闭操作中止。
    PortClosing,
    /// 同名端口已换代。
    SessionChanged,
    /// 请求已取消。
    Cancelled,
    /// 检测到设备断开或读线程已退出。
    DeviceDisconnected,
    /// 上次快照仍有未读页。
    SnapshotPending,
    /// 快照已失效或偏移不合法。
    InvalidSnapshot,
    /// 枚举失败。
    ListFailed,
    /// 打开端口或初始化读线程失败。
    OpenFailed,
    /// 驱动配置失败，可能已部分生效。
    ConfigureFailed,
    /// 关闭时等待传输退出超时。
    CloseTimeout,
    /// 串口读取或查询失败。
    ReadFailed,
    /// 写入失败。
    WriteFailed,
    /// 刷新失败。
    FlushFailed,
    /// 源文件无法访问。
    FileAccess,
    /// 源文件长度与约定不符。
    FileChanged,
    /// 读取文件失败。
    FileReadFailed,
    /// 文件发送量或预计耗时超出可表示范围。
    EstimateOverflow,
    /// 服务内部错误。
    InternalError,
}

/// 工具失败的操作阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorStage {
    /// 参数校验。
    Validate,
    /// 会话绑定或排队。
    Prepare,
    /// 枚举端口。
    List,
    /// 打开端口。
    Open,
    /// 配置端口。
    Configure,
    /// 关闭端口。
    Close,
    /// 接收或匹配。
    Read,
    /// 写入串口。
    Write,
    /// 刷新串口。
    Flush,
    /// 匹配后准备回复。
    Reply,
    /// 写入回复。
    ReplyWrite,
    /// 刷新回复。
    ReplyFlush,
    /// 检查或读取快照。
    Snapshot,
    /// 估算文件发送量和耗时。
    Estimate,
    /// 打开文件。
    FileOpen,
    /// 读取文件。
    FileRead,
    /// 清空缓冲。
    Clear,
    /// 取消发送。
    Cancel,
    /// 工具分派。
    Dispatch,
}

/// 有副作用的操作失败时保留明确的进度，不能据此假定对端已收到数据。
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IoError {
    /// 机器可读的错误原因。
    pub code: ErrorCode,
    /// 失败发生的操作阶段。
    pub stage: ErrorStage,
    /// 面向用户的错误说明。
    pub message: String,
    /// 关联的参数名，无法定位到单个字段时为空。
    pub field: Option<String>,
    /// 本次操作中驱动明确接受的字节数，文件发送时为累计输出量。
    pub written: u64,
    /// 已从上行缓冲取走的原始字节数。
    pub consumed_bytes: usize,
    /// 传输过程中已成功刷新的分片数。
    pub chunks: Option<u64>,
    /// 需要续读或核对的快照。
    pub snapshot: Option<Box<SnapshotInfo>>,
    /// 失败结算时已知的读线程断线诊断，不替代写入或刷新的直接错误。
    pub device_error: Option<String>,
}

impl IoError {
    /// 创建尚未写入、尚未消费数据的错误。
    pub fn new(code: ErrorCode, stage: ErrorStage, message: impl Into<String>) -> Self {
        Self {
            code,
            stage,
            message: message.into(),
            field: None,
            written: 0,
            consumed_bytes: 0,
            chunks: None,
            snapshot: None,
            device_error: None,
        }
    }

    /// 标明与本错误关联的输入字段。
    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub(super) fn at(mut self, stage: ErrorStage) -> Self {
        self.stage = stage;
        self
    }

    pub(super) fn after_write(mut self, accepted: usize) -> Self {
        self.written = accepted as u64;
        self.message = format!(
            "{}（本次写入驱动已接受 {accepted} 字节，对端接收状态未知）",
            self.message
        );
        self
    }

    pub(super) fn read(mut self, written: usize) -> Self {
        self.written = written as u64;
        if written > 0 {
            self.message = format!(
                "{}（此前驱动已接受 {written} 字节，对端状态未知，请先核对，勿盲目重发）",
                self.message
            );
        }
        self.at(ErrorStage::Read)
    }
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IoError {}

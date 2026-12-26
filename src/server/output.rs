//! 各工具的成功结果。这里的 Serialize 实现和 tools/list 中的输出 Schema 来自同一组类型。
use super::input::{InputMode, Newline, ReadMode, Scope};
use crate::{hex, manager, sendfile::SendMode};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Ports {
    pub ports: Vec<manager::PortInfo>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Written {
    pub written: usize,
    pub mode: InputMode,
    pub newline: Newline,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Cleared {
    pub cleared: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Closed {
    #[schemars(extend("const"=true))]
    pub closed: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Cancelled {
    /// 请求取消时是否存在活动发送。
    pub cancelled: bool,
    /// 取消请求之前的进度，最终进度用 uart_available 查询。
    pub send: manager::SendProgress,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SentFile {
    #[serde(flatten)]
    pub transfer: manager::SendFileOutcome,
    pub mode: SendMode,
    #[schemars(range(min=1,max=crate::sendfile::MAX_CHUNK_SIZE))]
    pub chunk_size: usize,
    /// 相邻非空输出片之间的等待毫秒数。末片之后不等待。
    #[schemars(range(max=manager::MAX_SEND_GAP_MS))]
    pub gap_ms: u64,
    #[schemars(range(min = 1))]
    pub max_duration_ms: Option<u64>,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Page {
    data: String,
    /// 本页的实际编码。text 遇到无效 UTF-8、双向控制等不可显示字符时返回 hex。
    mode: ReadMode,
    #[schemars(range(max = manager::MAX_PAGE_BYTES))]
    bytes: usize,
    #[schemars(range(max=manager::MAX_BUFFER_SIZE-1))]
    offset: usize,
    snapshot: Option<manager::SnapshotInfo>,
    overflow_delta: u64,
    overflow_total: u64,
    #[schemars(range(max=2*manager::MAX_BUFFER_SIZE))]
    buffered_bytes: usize,
    pending: bool,
    read_error: Option<String>,
    draining: bool,
}

impl Page {
    fn new(
        page: manager::ReceivePage,
        mode: ReadMode,
        read_error: Option<String>,
        draining: bool,
    ) -> Self {
        let bytes = page.data.len();
        let (data, mode) = match mode {
            ReadMode::Text if hex::is_text(&page.data) => (
                String::from_utf8(page.data).expect("is_text 已确认 UTF-8"),
                ReadMode::Text,
            ),
            ReadMode::TextEscaped => (hex::encode_escaped(&page.data), ReadMode::TextEscaped),
            _ => (hex::encode(&page.data), ReadMode::Hex),
        };
        Self {
            data,
            mode,
            bytes,
            offset: page.offset,
            snapshot: page.snapshot,
            overflow_delta: page.overflow_delta,
            overflow_total: page.overflow_total,
            buffered_bytes: page.buffered,
            pending: page.buffered > 0,
            read_error,
            draining,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Read {
    #[serde(flatten)]
    page: Page,
    reason: manager::ReadReason,
    new_data_observed: bool,
}

impl Read {
    pub fn new(out: manager::ReadOutcome, mode: ReadMode) -> Self {
        Self {
            page: Page::new(out.page, mode, out.read_error, out.draining),
            reason: out.reason,
            new_data_observed: out.new_data_observed,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Exchanged {
    #[serde(flatten)]
    pub received: Read,
    pub written: usize,
    pub newline: Newline,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Expected {
    #[serde(flatten)]
    page: Page,
    matched: bool,
    #[schemars(length(max = 256))]
    pattern: String,
    #[schemars(range(min=1,max=manager::MAX_PATTERN_SIZE))]
    pattern_bytes: usize,
    pattern_truncated: bool,
    newline: Newline,
    match_scope: Scope,
    ignore_ansi: bool,
    written: usize,
    reason: manager::ExpectReason,
}

impl Expected {
    pub fn new(
        out: manager::ExpectOutcome,
        mut pattern: String,
        pattern_bytes: usize,
        mode: ReadMode,
        newline: Newline,
        scope: Scope,
        ignore_ansi: bool,
    ) -> Self {
        // 输入允许大量分隔符，不能把整条请求再写回两份 JSON。
        let truncated = pattern.len() > 256;
        if truncated {
            let mut end = 256;
            while !pattern.is_char_boundary(end) {
                end -= 1;
            }
            pattern.truncate(end);
        }
        Self {
            page: Page::new(out.page, mode, out.read_error, out.draining),
            matched: out.matched,
            pattern,
            pattern_bytes,
            pattern_truncated: truncated,
            newline,
            match_scope: scope,
            ignore_ansi,
            written: out.written,
            reason: out.reason,
        }
    }
}

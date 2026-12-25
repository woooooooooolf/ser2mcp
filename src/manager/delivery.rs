//! 会话内保留最近一次非空接收。分页只对已截获的字节寻址，不重新匹配或访问驱动。
//! 获取锁的次序为 delivery → ring。与 uart_clear 互斥，读线程只需要 ring 锁。
use super::*;
use std::sync::atomic::AtomicU64;

/// 单页默认返回的原始字节数。
pub const DEFAULT_PAGE_BYTES: usize = 8 * 1024;
/// 1 MiB 最坏约产生 12 MiB 双份 JSON，给 rmcp 默认 16 MiB 行限制留出余量。
pub const MAX_PAGE_BYTES: usize = 1024 * 1024;

/// 以原始字节计的返回上限。独立于收尾阈值 max_bytes。
#[derive(Clone, Copy, Debug)]
pub struct PageSize(usize);

impl Default for PageSize {
    fn default() -> Self {
        Self(DEFAULT_PAGE_BYTES)
    }
}

impl TryFrom<usize> for PageSize {
    type Error = String;

    fn try_from(n: usize) -> Result<Self, Self::Error> {
        if !(1..=MAX_PAGE_BYTES).contains(&n) {
            return Err(format!(
                "limit_bytes 必须在 1..={MAX_PAGE_BYTES} 字节范围内"
            ));
        }
        Ok(Self(n))
    }
}

/// 最近一次非空接收快照。next_offset 表示服务端已经返回过的连续前缀长度。
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnapshotInfo {
    /// 仅在本次服务进程与当前连接内使用。关闭、清空、下一次非空捕获使旧 ID 失效。
    #[schemars(length(min = 1))]
    pub id: String,
    /// 截获本批数据的工具名。
    #[schemars(extend("enum" = ["uart_read", "uart_exchange", "uart_expect", "uart_expect_send"]))]
    pub source: &'static str,
    /// 本快照的原始字节数。
    #[schemars(range(min=1,max=MAX_BUFFER_SIZE))]
    pub total_bytes: usize,
    /// 继续读取时的原始字节偏移。复读旧页不会回退这个位置。
    #[schemars(range(min=0,max=MAX_BUFFER_SIZE))]
    pub next_offset: usize,
    /// 本快照中尚未返回的字节数，不含后续到达的串口数据。
    #[schemars(range(min=0,max=MAX_BUFFER_SIZE))]
    pub remaining_bytes: usize,
    /// 本次捕获时的覆盖增量，供首响应丢失后核对。不能按页累加。
    pub overflow_delta: u64,
    /// 本次捕获时的累计覆盖量，与实时 overflow_total 分开。
    pub overflow_total: u64,
}

/// 读取或命中匹配后返回的一页。没有消费数据时 snapshot 为空。
#[derive(Debug)]
pub struct ReceivePage {
    /// 本页原始字节。
    pub data: Vec<u8>,
    /// 本页第一个字节在快照中的位置。
    pub offset: usize,
    /// 本页所属快照，供安全续取或重读。
    pub snapshot: Option<SnapshotInfo>,
    /// 未返回的快照余量与活动环形缓冲未读量之和。
    pub buffered: usize,
    /// 本次接收的覆盖增量。续取与重读不会再次结算。
    pub overflow_delta: u64,
    /// 环形缓冲自本次打开以来的累计覆盖字节数。
    pub overflow_total: u64,
}

#[derive(Default)]
pub(super) struct Delivery {
    last_overflow: u64,
    saved: Option<Saved>,
}

struct Saved {
    info: SnapshotInfo,
    bytes: Vec<u8>,
}

impl Saved {
    fn new(source: &'static str, bytes: Vec<u8>, overflow_delta: u64, overflow_total: u64) -> Self {
        // 进程内单调编号，重开同名端口也不会把旧 ID 分配给新快照。
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let total = bytes.len();
        Self {
            info: SnapshotInfo {
                id: format!(
                    "{}-{}",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed)
                ),
                source,
                total_bytes: total,
                next_offset: 0,
                remaining_bytes: total,
                overflow_delta,
                overflow_total,
            },
            bytes,
        }
    }

    fn page(
        &mut self,
        offset: usize,
        size: PageSize,
        live: usize,
        overflow_total: u64,
    ) -> ReceivePage {
        let end = (offset + size.0).min(self.bytes.len());
        self.info.next_offset = self.info.next_offset.max(end);
        self.info.remaining_bytes = self.bytes.len() - self.info.next_offset;
        ReceivePage {
            data: self.bytes[offset..end].to_vec(),
            offset,
            snapshot: Some(self.info.clone()),
            buffered: self.info.remaining_bytes + live,
            overflow_delta: 0,
            overflow_total,
        }
    }
}

impl Delivery {
    pub(super) fn info(&self) -> Option<SnapshotInfo> {
        self.saved.as_ref().map(|saved| saved.info.clone())
    }

    pub(super) fn remaining(&self) -> usize {
        self.saved
            .as_ref()
            .map_or(0, |saved| saved.info.remaining_bytes)
    }

    pub(super) fn clear(
        &mut self,
        ring: &RingBuf,
        stopped: impl FnOnce() -> bool,
    ) -> Option<usize> {
        let live = ring.clear_if(stopped)?;
        let unread = self.remaining();
        self.saved = None;
        Some(unread + live)
    }

    pub(super) fn require_drained(&self) -> Result<(), IoError> {
        if self.remaining() == 0 {
            return Ok(());
        }
        Err(IoError {
            snapshot: self.info().map(Box::new),
            ..IoError::new(
                ErrorCode::SnapshotPending,
                ErrorStage::Snapshot,
                "上次接收仍有未读页，请用 uart_read 续取，或确认允许丢弃后 uart_clear。本次未写入",
            )
        })
    }

    /// 无显式位置时优先续页，已读完则允许开始新的接收。显式读取永不回退到实时串口。
    pub(super) fn resume(
        &mut self,
        ring: &RingBuf,
        size: PageSize,
        cursor: Option<(&str, usize)>,
    ) -> Result<Option<ReceivePage>, IoError> {
        let (saved, offset) = match (self.saved.as_mut(), cursor) {
            (Some(saved), Some((id, offset)))
                if saved.info.id == id
                    && offset < saved.bytes.len()
                    && offset <= saved.info.next_offset =>
            {
                (saved, offset)
            }
            (current, Some((id, _))) => {
                let field = if current.is_some_and(|saved| saved.info.id == id) {
                    "offset"
                } else {
                    "snapshot_id"
                };
                return Err(IoError {
                    snapshot: self.info().map(Box::new),
                    ..IoError::new(
                        ErrorCode::InvalidSnapshot,
                        ErrorStage::Snapshot,
                        "快照已失效或偏移越界，不能跳过未读字节。请用 uart_available 核对当前快照",
                    )
                    .with_field(field)
                });
            }
            (Some(saved), None) if saved.info.remaining_bytes > 0 => {
                let offset = saved.info.next_offset;
                (saved, offset)
            }
            (_, None) => return Ok(None),
        };
        let (live, total) = ring.stats();
        Ok(Some(saved.page(offset, size, live, total)))
    }

    /// 只有实际截获非空数据才会替换可复读快照并推进溢出基线。
    pub(super) fn capture(
        &mut self,
        source: &'static str,
        data: Vec<u8>,
        size: PageSize,
        live: usize,
        total: u64,
    ) -> ReceivePage {
        if data.is_empty() {
            return self.empty(live, total);
        }
        debug_assert_eq!(self.remaining(), 0);
        let delta = total.saturating_sub(self.last_overflow);
        let saved = self.saved.insert(Saved::new(source, data, delta, total));
        let mut page = saved.page(0, size, live, total);
        page.overflow_delta = delta;
        self.last_overflow = total;
        page
    }

    pub(super) fn empty(&self, live: usize, total: u64) -> ReceivePage {
        ReceivePage {
            data: Vec::new(),
            offset: 0,
            snapshot: None,
            buffered: self.remaining() + live,
            overflow_delta: total.saturating_sub(self.last_overflow),
            overflow_total: total,
        }
    }

    // 回复过程中只有显式 clear 可使正在交付的快照失效，不能在结果中返回悬空 ID。
    pub(super) fn refresh(&self, page: &mut ReceivePage, live: usize) {
        if page.snapshot.is_some() && self.saved.is_none() {
            page.snapshot = None;
        }
        page.buffered = self.remaining() + live;
    }

    // 匹配后回复失败，调用方只收到错误，所有已截获的字节仍应可读。
    // 并发 clear 可能已显式丢弃快照，此时不能重新发布。
    pub(super) fn undelivered(&mut self, page: &ReceivePage) -> Option<SnapshotInfo> {
        let saved = self.saved.as_mut()?;
        if saved.info.id != page.snapshot.as_ref()?.id {
            return None;
        }
        saved.info.next_offset = 0;
        saved.info.remaining_bytes = saved.bytes.len();
        Some(saved.info.clone())
    }
}

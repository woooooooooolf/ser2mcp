//! 有界环形缓冲：串口上行数据的囤积区。
//!
//! 事件驱动读线程（生产者）持续 push，AI 侧工具调用（消费者）按需 take_all 取走，
//! 或经 find_and_take 做"等待匹配输出"（`uart_expect` 系列）的条件查找与消费。
//! 缓冲有上限；写满后**覆盖最旧数据**（串口调试场景最新数据通常最重要），
//! 并累计 `overflow_total` 计数，使数据缺口可被上层检测而非静默丢失。
//!
//! 并发模型：`RingBuf` 内部用 `std::sync::Mutex` 保护环形区，
//! 写入后通过 `tokio::sync::Notify` 唤醒等待中的读取者。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// 环形缓冲允许的最大容量，避免外部参数导致进程级 OOM。
pub const MAX_BUFFER_SIZE: usize = 16 * 1024 * 1024;
/// 条件匹配允许的最大 pattern 大小，避免搜索占用过多 CPU。
pub const MAX_PATTERN_SIZE: usize = 64 * 1024;

/// 环形缓冲（线程安全包装）。
#[derive(Debug)]
pub struct RingBuf {
    // 缓存匹配失败时仅保留身份。缓冲释放后，复用相同地址的新缓冲也不会误用缓存。
    identity: Arc<()>,
    inner: Mutex<RingBuffer>,
    notify: Notify,
}

impl RingBuf {
    /// 创建指定容量的环形缓冲；容量会限制在 1..=`MAX_BUFFER_SIZE`。
    pub fn new(capacity: usize) -> Arc<Self> {
        let capacity = capacity.clamp(1, MAX_BUFFER_SIZE);
        Arc::new(Self {
            identity: Arc::new(()),
            inner: Mutex::new(RingBuffer::new(capacity)),
            notify: Notify::new(),
        })
    }

    /// 写入数据。满则覆盖最旧数据并累计溢出计数，随后唤醒等待者。
    pub fn push(&self, data: &[u8]) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.push(data);
        }
        self.notify.notify_one();
    }

    /// 取走全部未读数据，返回数据与**累计**溢出字节数。
    pub fn take_all(&self) -> (Vec<u8>, u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.take_all()
    }

    /// 同一快照中的未读长度、写入版本与最近一次写入的间隔。
    pub(crate) fn read_snapshot(&self) -> (usize, u64, Duration) {
        let inner = self.inner.lock().unwrap();
        (inner.len, inner.write_revision, inner.last_write.elapsed())
    }

    /// 条件满足时复核快照，超时时传 None 获取最新快照。取消与消费的分界在缓冲锁内。
    pub(crate) fn take_for_read(
        &self,
        snapshot: Option<(usize, u64)>,
        stopped: impl FnOnce() -> bool,
    ) -> Option<(Vec<u8>, u64, u64)> {
        let mut inner = self.inner.lock().unwrap();
        if snapshot.is_some_and(|(len, revision)| {
            len == 0 || inner.len != len || inner.write_revision != revision
        }) || stopped()
        {
            return None;
        }
        let (data, overflow) = inner.take_all();
        Some((data, overflow, inner.write_revision))
    }

    /// 实际存储容量，按原始字节计。
    pub(crate) fn capacity(&self) -> usize {
        self.inner.lock().unwrap().capacity
    }

    /// 当前未读字节数与累计溢出字节数。
    pub fn stats(&self) -> (usize, u64) {
        let inner = self.inner.lock().unwrap();
        (inner.len, inner.overflow_total)
    }

    /// 当前未读字节数、累计溢出字节数和单调写入版本。
    ///
    /// 每次非空 [`Self::push`] 都会推进版本；消费者可据此区分调用前已有的历史
    /// 缓冲与调用后新到达的上行数据，而无需丢弃历史内容。
    pub fn stats_with_revision(&self) -> (usize, u64, u64) {
        let inner = self.inner.lock().unwrap();
        (inner.len, inner.overflow_total, inner.write_revision)
    }

    /// 下一个写入字节的单调位置。
    ///
    /// 位置按收到的原始字节数推进，不受消费、清空或覆盖影响。调用方可在一次操作
    /// 开始时记录水位，随后只允许水位之后开始的 pattern 触发匹配。
    pub fn write_position(&self) -> u64 {
        let inner = self.inner.lock().unwrap();
        inner.write_position
    }

    /// 在未读区中查找 pattern 首次出现的位置（相对未读区起点的偏移），未命中返回 `None`。
    ///
    /// 用于 `uart_expect` 的内容匹配：跨多次 `push` 分片到达的 pattern
    /// （读线程单次 `read()` 可能只搬入几个字节）也能命中；环形 wrap 由内部展开处理。
    /// 空 pattern 定义为命中在偏移 0（调用方应先行拦截空模式）。
    ///
    /// 生产路径在同一临界区内完成查找与消费；
    /// 本方法为独立的只读查找 API，供测试与组合使用。
    pub fn find(&self, pattern: &[u8]) -> Option<usize> {
        self.find_and_take(pattern, false).0
    }

    /// 在未读区中查找 pattern；命中且 `consume=true` 时在同一临界区内原子取走
    /// "截至 pattern 结尾"的内容（读线程无法在查找与取走之间插入覆盖）。
    ///
    /// 返回 `(命中偏移, 取走的数据, 累计溢出计数)`；未命中时取走的数据为空。
    pub fn find_and_take(&self, pattern: &[u8], consume: bool) -> (Option<usize>, Vec<u8>, u64) {
        self.find_and_take_from(pattern, consume, None)
    }

    /// 在未读区中查找 pattern，可选限制 pattern 的起始字节不得早于单调写入位置
    /// `min_position`。限制只影响匹配候选；`consume=true` 时仍按 FIFO 语义取走
    /// 未读区起点至 pattern 结尾，因此返回内容可能包含水位之前的历史前缀。
    pub fn find_and_take_from(
        &self,
        pattern: &[u8],
        consume: bool,
        min_position: Option<u64>,
    ) -> (Option<usize>, Vec<u8>, u64) {
        let mut prepared = PreparedPattern::new(pattern, false, min_position);
        self.find_and_take_prepared(&mut prepared, consume)
    }

    /// 忽略缓冲中的 ANSI 转义/控制序列后查找可见字节 pattern。
    ///
    /// ANSI 处理只影响匹配候选，不修改原始缓冲：`consume=true` 时仍按 FIFO
    /// 语义取走未读区起点至“最后一个匹配可见字节”的全部原始数据，返回内容
    /// 因而保留 ANSI 字节。`min_position` 与 [`Self::find_and_take_from`] 相同，
    /// 可限制 pattern 的首个可见字节不得早于调用时水位。
    pub fn find_and_take_ignoring_ansi(
        &self,
        pattern: &[u8],
        consume: bool,
        min_position: Option<u64>,
    ) -> (Option<usize>, Vec<u8>, u64) {
        let mut prepared = PreparedPattern::new(pattern, true, min_position);
        self.find_and_take_prepared(&mut prepared, consume)
    }

    /// 同一轮 expect 的多次查找共用 KMP 前缀表，命中与消费仍在同一临界区。
    pub(crate) fn find_and_take_prepared(
        &self,
        prepared: &mut PreparedPattern<'_>,
        consume: bool,
    ) -> (Option<usize>, Vec<u8>, u64) {
        self.find_and_take_before(prepared, consume, None, || false)
    }

    /// 截止时间在缓冲锁内检查。即使等待锁或查找期间到期，也不能消费数据或触发回复。
    pub(crate) fn find_and_take_before(
        &self,
        prepared: &mut PreparedPattern<'_>,
        consume: bool,
        deadline: Option<Instant>,
        stopped: impl Fn() -> bool,
    ) -> (Option<usize>, Vec<u8>, u64) {
        let mut inner = self.inner.lock().unwrap();
        let expired = || stopped() || deadline.is_some_and(|limit| Instant::now() >= limit);
        if expired() {
            return (None, Vec::new(), inner.overflow_total);
        }
        // 清空和消费会使长度减小，写入（包括满缓冲覆盖）一定推进版本。
        // 不同缓冲可能有相同的长度和版本，缓存只对上次检查的缓冲有效。
        let unchanged = prepared
            .last_miss
            .as_ref()
            .is_some_and(|(id, len, revision)| {
                Arc::ptr_eq(&self.identity, id)
                    && inner.len == *len
                    && inner.write_revision == *revision
            });
        if unchanged {
            return (None, Vec::new(), inner.overflow_total);
        }

        let Some((start, end)) = prepared.search(&inner) else {
            prepared.last_miss = Some((self.identity.clone(), inner.len, inner.write_revision));
            return (None, Vec::new(), inner.overflow_total);
        };
        prepared.last_miss = None;
        if expired() {
            return (None, Vec::new(), inner.overflow_total);
        }
        let data = if consume {
            inner.take_prefix(end)
        } else {
            Vec::new()
        };
        (Some(start), data, inner.overflow_total)
    }

    /// 取走未读区前 n 字节（超出当前未读长度时取走全部），返回数据与**累计**溢出字节数。
    ///
    /// 供 `uart_expect` 的 `consume=true` 语义使用：命中后取走"截至 pattern 结尾"的内容，
    /// pattern 之后的字节保留在缓冲中，后续 `uart_read` 仍可取走。
    ///
    /// 本方法为独立的消费 API，供测试与组合使用。
    pub fn take_prefix(&self, n: usize) -> (Vec<u8>, u64) {
        let mut inner = self.inner.lock().unwrap();
        let out = inner.take_prefix(n);
        (out, inner.overflow_total)
    }

    /// 清空未读数据（溢出计数保留）。
    pub fn clear(&self) {
        self.clear_if(|| false);
    }

    /// 在同一次加锁下检查取消并返回实际丢弃的字节数。
    pub(crate) fn clear_if(&self, stopped: impl FnOnce() -> bool) -> Option<usize> {
        let mut inner = self.inner.lock().unwrap();
        if stopped() {
            return None;
        }
        Some(std::mem::take(&mut inner.len))
    }

    /// 等待下一次写入（或超时由调用方负责）。
    pub fn notified(&self) -> impl Future<Output = ()> + '_ {
        self.notify.notified()
    }

    /// 距最近一次写入经过的时间（用于空闲判定）。
    pub fn last_write_age(&self) -> Duration {
        self.read_snapshot().2
    }
}

/// 环形缓冲核心（无锁，由外部 Mutex 保护）。
#[derive(Debug)]
struct RingBuffer {
    data: Vec<u8>,
    /// 写游标（下一个写入位置）。
    head: usize,
    /// 当前有效字节数。
    len: usize,
    capacity: usize,
    /// 累计被覆盖丢弃的字节数。
    overflow_total: u64,
    /// 最近一次写入时间（用于空闲判定）。
    last_write: Instant,
    /// 每次非空写入推进一次的单调版本（自然回绕时 wrapping 比较仍可判断变化）。
    write_revision: u64,
    /// 下一个写入字节的单调位置；消费、清空和覆盖均不回退。
    write_position: u64,
}

impl RingBuffer {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            data: vec![0u8; capacity],
            head: 0,
            len: 0,
            capacity,
            overflow_total: 0,
            last_write: Instant::now(),
            write_revision: 0,
            write_position: 0,
        }
    }

    /// 逻辑读游标（有效区起点）。
    fn tail(&self) -> usize {
        (self.head + self.capacity - self.len) % self.capacity
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let n = data.len();
        // 原未读数 + 本次写入数 = 保留数 + 被覆盖数。大块写入时旧未读区会全部被覆盖。
        let dropped = (self.len + n).saturating_sub(self.capacity);
        self.overflow_total += dropped as u64;
        self.len = self.len.saturating_sub(dropped);
        self.write_at_head(&data[n.saturating_sub(self.capacity)..]);
        self.last_write = Instant::now();
        self.write_revision = self.write_revision.wrapping_add(1);
        // u64 足以覆盖任何现实串口寿命；饱和可避免理论上的整数回绕把新数据
        // 错认成历史数据。
        self.write_position = self.write_position.saturating_add(n as u64);
    }

    /// 在 head 处写入 data（要求 len + data.len() <= capacity）。
    fn write_at_head(&mut self, data: &[u8]) {
        let n = data.len();
        let first = (self.capacity - self.head).min(n);
        self.data[self.head..self.head + first].copy_from_slice(&data[..first]);
        if first < n {
            self.data[..n - first].copy_from_slice(&data[first..]);
        }
        self.head = (self.head + n) % self.capacity;
        self.len += n;
    }

    fn take_all(&mut self) -> (Vec<u8>, u64) {
        (self.take_prefix(self.len), self.overflow_total)
    }

    fn take_prefix(&mut self, n: usize) -> Vec<u8> {
        let n = n.min(self.len);
        if n == 0 {
            return Vec::new();
        }
        let tail = self.tail();
        let first = (self.capacity - tail).min(n);
        let mut out = Vec::with_capacity(n);
        out.extend_from_slice(&self.data[tail..tail + first]);
        if first < n {
            out.extend_from_slice(&self.data[..n - first]);
        }
        self.len -= n;
        out
    }
}

/// 单次 expect 的搜索状态。模式和水位固定，未命中时记住同一缓冲的状态。
pub(crate) struct PreparedPattern<'a> {
    pattern: Cow<'a, [u8]>,
    prefix: Vec<usize>,
    ignore_ansi: bool,
    min_position: Option<u64>,
    end_position: Option<u64>,
    last_miss: Option<(Arc<()>, usize, u64)>,
    visible_positions: VecDeque<usize>,
}

impl<'a> PreparedPattern<'a> {
    pub(crate) fn new(
        pattern: impl Into<Cow<'a, [u8]>>,
        ignore_ansi: bool,
        min_position: Option<u64>,
    ) -> Self {
        let pattern = pattern.into();
        // 公开的 RingBuf API 也可能直接收到超长模式，不为它分配前缀表。
        let len = if pattern.len() <= MAX_PATTERN_SIZE {
            pattern.len()
        } else {
            0
        };
        let mut prefix = vec![0; len];
        let mut matched = 0;
        for i in 1..len {
            while matched > 0 && pattern[i] != pattern[matched] {
                matched = prefix[matched - 1];
            }
            if pattern[i] == pattern[matched] {
                matched += 1;
            }
            prefix[i] = matched;
        }

        Self {
            pattern,
            prefix,
            ignore_ansi,
            min_position,
            end_position: None,
            last_miss: None,
            visible_positions: VecDeque::with_capacity(if ignore_ansi { len } else { 0 }),
        }
    }

    /// 零超时只检查探测时已有的字节。绝对上界在环绕覆盖和 clear 后仍有效。
    pub(crate) fn before(mut self, end: u64) -> Self {
        self.end_position = Some(end);
        self.last_miss = None;
        self
    }

    /// 返回原始字节在当前未读区中的半开区间。
    fn search(&mut self, inner: &RingBuffer) -> Option<(usize, usize)> {
        let buffer_start = inner.write_position.saturating_sub(inner.len as u64);
        let relative =
            |position: u64| position.saturating_sub(buffer_start).min(inner.len as u64) as usize;
        let start = self.min_position.map_or(0, relative);
        let end = self.end_position.map_or(inner.len, relative);
        let len = self.pattern.len();
        if len == 0 {
            return Some((start, start));
        }
        if len > MAX_PATTERN_SIZE || len > end.saturating_sub(start) {
            return None;
        }

        let tail = inner.tail();
        let first = (inner.capacity - tail).min(inner.len);
        let byte_at = |index: usize| {
            if index < first {
                inner.data[tail + index]
            } else {
                inner.data[index - first]
            }
        };
        let mut matched = 0;
        if !self.ignore_ansi {
            for pos in start..end {
                if self.advance(&mut matched, byte_at(pos)) {
                    return Some((pos + 1 - len, pos + 1));
                }
            }
            return None;
        }

        // ANSI 从未读区起点解析，水位可能位于跨块控制序列或 UTF-8 字符内部。
        let mut state = AnsiState::Ground;
        let mut utf8_end = 0;
        self.visible_positions.clear();
        for pos in 0..end {
            let byte = byte_at(pos);
            let visible = if pos < utf8_end {
                // 合法字符的续字节不可当作独立 C1，也不能提前结束 OSC/DCS。
                matches!(state, AnsiState::Ground)
            } else {
                if (0xc2..=0xf4).contains(&byte) {
                    utf8_end = pos + utf8_width(byte, pos, end, byte_at);
                }
                state.visible(byte)
            };
            if !visible || pos < start {
                continue;
            }
            if self.visible_positions.len() == len {
                self.visible_positions.pop_front();
            }
            self.visible_positions.push_back(pos);
            if self.advance(&mut matched, byte) {
                return Some((self.visible_positions[0], pos + 1));
            }
        }
        None
    }

    /// KMP 仅处理参与比较的字节。调用方负责映射回原始位置。
    fn advance(&self, matched: &mut usize, byte: u8) -> bool {
        while *matched > 0 && byte != self.pattern[*matched] {
            *matched = self.prefix[*matched - 1];
        }
        if byte == self.pattern[*matched] {
            *matched += 1;
        }
        *matched == self.pattern.len()
    }
}

/// 只对可能的多字节首字节调用。跨环形边界最多复制 4 字节，拒绝截断和非法编码。
fn utf8_width(first: u8, pos: usize, len: usize, byte_at: impl Fn(usize) -> u8) -> usize {
    let width = first.leading_ones() as usize;
    if pos + width > len {
        return 0;
    }
    let mut bytes = [first; 4];
    for (offset, byte) in bytes[1..width].iter_mut().enumerate() {
        *byte = byte_at(pos + 1 + offset);
    }
    if std::str::from_utf8(&bytes[..width]).is_ok() {
        width
    } else {
        0
    }
}

/// ANSI 匹配扫描状态。这里处理终端常见的 CSI、OSC 及由 ST 结束的字符串类
/// 控制序列；其它两字节 ESC 序列也作为不可见控制序列跳过。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnsiState {
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    OscEscape,
    StString,
    StStringEscape,
}

impl AnsiState {
    /// 推进 ANSI 状态，返回该字节是否参与可见文本匹配。
    fn visible(&mut self, byte: u8) -> bool {
        use AnsiState::*;
        *self = match (*self, byte) {
            (Ground, 0x1b) => Escape,
            (Ground, 0x9b) => Csi,
            (Ground, 0x9d) => Osc,
            (Ground, 0x90 | 0x98 | 0x9e | 0x9f) => StString,
            (Ground, 0x80..=0x9f) => Ground,
            (Ground, _) => return true,

            (Escape, b'[') => Csi,
            (Escape, b']') => Osc,
            (Escape, b'P' | b'X' | b'^' | b'_') => StString,
            (Escape | EscapeIntermediate | Csi, 0x1b) => Escape,
            (Escape, 0x20..=0x2f) => EscapeIntermediate,
            (Escape, _) => Ground,
            (EscapeIntermediate, 0x30..=0x7e) => Ground,
            (EscapeIntermediate, _) => EscapeIntermediate,
            (Csi, 0x40..=0x7e) => Ground,
            (Csi, _) => Csi,

            (Osc, 0x07 | 0x9c) => Ground,
            (Osc | OscEscape, 0x1b) => OscEscape,
            (OscEscape | StStringEscape, b'\\') => Ground,
            (Osc | OscEscape, _) => Osc,
            (StString, 0x9c) => Ground,
            (StString | StStringEscape, 0x1b) => StStringEscape,
            (StString | StStringEscape, _) => StString,
        };
        false
    }
}

#[cfg(test)]
mod benchmark;
#[cfg(test)]
mod differential;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_search_preserves_buffer_and_allows_a_later_match() {
        let buffer = RingBuf::new(16);
        buffer.push(b"READY");
        let mut prepared = PreparedPattern::new(b"READY", false, None);
        let miss = buffer.find_and_take_before(&mut prepared, true, Some(Instant::now()), || false);
        assert_eq!(miss, (None, Vec::new(), 0));
        assert_eq!(buffer.stats(), (5, 0));
        assert_eq!(
            buffer.find_and_take_prepared(&mut prepared, true).1,
            b"READY"
        );
    }

    #[test]
    fn basic_push_take() {
        let rb = RingBuf::new(8);
        assert_eq!(rb.stats_with_revision(), (0, 0, 0));
        rb.push(b"AB");
        assert_eq!(rb.stats_with_revision(), (2, 0, 1));
        rb.push(b"CD");
        assert_eq!(rb.stats_with_revision(), (4, 0, 2));
        let (data, overflow) = rb.take_all();
        assert_eq!(data, b"ABCD");
        assert_eq!(overflow, 0);
        // 取走后为空
        let (data2, _) = rb.take_all();
        assert!(data2.is_empty());
        // 消费不推进写入版本，便于 exchange 区分历史数据和新上行数据。
        assert_eq!(rb.stats_with_revision(), (0, 0, 2));
    }

    #[test]
    fn empty_push_does_not_advance_revision() {
        let rb = RingBuf::new(8);
        rb.push(b"");
        assert_eq!(rb.stats_with_revision(), (0, 0, 0));
        assert_eq!(rb.write_position(), 0);
        rb.push(b"x");
        assert_eq!(rb.stats_with_revision(), (1, 0, 1));
        assert_eq!(rb.write_position(), 1);
        rb.clear();
        assert_eq!(rb.stats_with_revision(), (0, 0, 1));
        assert_eq!(rb.write_position(), 1);
    }

    #[test]
    fn wrap_around() {
        let rb = RingBuf::new(4);
        rb.push(b"AB");
        rb.push(b"CD"); // head 回到 0，环形跨越
        rb.push(b"EF"); // 覆盖 AB
        let (data, overflow) = rb.take_all();
        assert_eq!(data, b"CDEF");
        assert_eq!(overflow, 2);
    }

    #[test]
    fn overflow_counting() {
        let rb = RingBuf::new(4);
        rb.push(b"1234");
        rb.push(b"5678"); // 全部覆盖
        let (data, overflow) = rb.take_all();
        assert_eq!(data, b"5678");
        assert_eq!(overflow, 4);

        // 累计语义
        rb.push(b"XY");
        let (data2, overflow2) = rb.take_all();
        assert_eq!(data2, b"XY");
        assert_eq!(overflow2, 4);
    }

    #[test]
    fn single_push_larger_than_capacity() {
        let rb = RingBuf::new(4);
        rb.push(b"abcdefghij"); // 10 > 4：保留最后 4 字节
        let (data, overflow) = rb.take_all();
        assert_eq!(data, b"ghij");
        assert_eq!(overflow, 6);
    }

    #[test]
    fn stats_and_clear() {
        let rb = RingBuf::new(8);
        rb.push(b"hello");
        let (bytes, overflow) = rb.stats();
        assert_eq!(bytes, 5);
        assert_eq!(overflow, 0);
        rb.clear();
        let (bytes, _) = rb.stats();
        assert_eq!(bytes, 0);
        let (data, _) = rb.take_all();
        assert!(data.is_empty());
    }

    #[test]
    fn find_and_take_atomic_consume() {
        let rb = RingBuf::new(64);
        rb.push(b"U-Boot 2024.01\nZynq> ");
        // consume=true：命中并取走"截至 pattern 结尾"的内容
        let (pos, data, overflow) = rb.find_and_take(b"Zynq> ", true);
        assert_eq!(pos, Some(15));
        assert_eq!(data, b"U-Boot 2024.01\nZynq> ");
        assert_eq!(overflow, 0);
        // pattern 之后的剩余数据仍可读
        rb.push(b"version\n");
        let (rest, _) = rb.take_all();
        assert_eq!(rest, b"version\n");
        // consume=false：命中但不消费
        rb.push(b"Hit any key to stop");
        let (pos2, data2, _) = rb.find_and_take(b"any key", false);
        assert_eq!(pos2, Some(4));
        assert!(data2.is_empty());
        let (rest2, _) = rb.take_all();
        assert_eq!(rest2, b"Hit any key to stop");
        // 未命中：数据不消费
        let (pos3, data3, _) = rb.find_and_take(b"Zynq> ", true);
        assert_eq!(pos3, None);
        assert!(data3.is_empty());
        // 跨 wrap 的原子消费
        let rb2 = RingBuf::new(8);
        rb2.push(b"ABCD");
        rb2.push(b"EFGH");
        rb2.take_prefix(4); // 剩 EFGH？见下：head=0 len=8 → 取走 ABCD，head=0 len=4
        rb2.push(b"XY"); // 逻辑 EFGHXY（跨 wrap）
        let (pos4, data4, _) = rb2.find_and_take(b"GHX", true);
        assert_eq!(pos4, Some(2));
        assert_eq!(data4, b"EFGHX");
        let (rest3, _) = rb2.take_all();
        assert_eq!(rest3, b"Y");
    }

    #[tokio::test]
    async fn notify_wakes_reader() {
        let rb = RingBuf::new(8);
        let rb2 = rb.clone();
        let t = tokio::spawn(async move {
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                rb2.notified().await;
            })
            .await
            .expect("notify 应在超时前唤醒");
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        rb.push(b"x");
        t.await.unwrap();
    }

    #[test]
    fn find_basic() {
        let rb = RingBuf::new(16);
        // 空缓冲
        assert_eq!(rb.find(b"AB"), None);
        rb.push(b"hello world");
        assert_eq!(rb.find(b"hello"), Some(0));
        assert_eq!(rb.find(b"world"), Some(6));
        assert_eq!(rb.find(b"lo wo"), Some(3));
        // 未命中
        assert_eq!(rb.find(b"zzz"), None);
        // pattern 比未读区长
        assert_eq!(rb.find(b"hello world!"), None);
        // 空 pattern：定义为命中偏移 0
        assert_eq!(rb.find(b""), Some(0));
    }

    #[test]
    fn find_crosses_push_boundary() {
        // pattern 分两次 push 到达（模拟读线程分批搬入）
        let rb = RingBuf::new(64);
        rb.push(b"Hit any key");
        rb.push(b" to stop autoboot");
        assert_eq!(rb.find(b"key to"), Some(8));
        // pattern 完全由第二次 push 提供
        assert_eq!(rb.find(b"autoboot"), Some(20));
        // 跨两次 push 且 pattern 较长
        rb.push(b"\r\nZynq> ");
        assert_eq!(rb.find(b"autoboot\r\nZynq"), Some(20));
    }

    #[test]
    fn find_across_wrap() {
        let rb = RingBuf::new(8);
        rb.push(b"ABCD"); // head=4 len=4
        rb.push(b"EFGH"); // head=0 len=8（满）
        rb.take_prefix(4); // 取走 ABCD → head=0 len=4
        rb.push(b"XY"); // head=2 len=6：物理 data[0..2]=XY + data[4..8]=EFGH
        // 逻辑序跨 wrap：EFGH(4..8) + XY(0..2) = "EFGHXY"
        assert_eq!(rb.find(b"EFGH"), Some(0));
        assert_eq!(rb.find(b"XY"), Some(4));
        assert_eq!(rb.find(b"GHX"), Some(2)); // pattern 跨 wrap 边界
        assert_eq!(rb.find(b"AB"), None);
        // 跨 wrap 且跨 push 边界
        rb.push(b"Z"); // head=3 len=7：逻辑 EFGHXYZ
        assert_eq!(rb.find(b"XYZ"), Some(4));
        assert_eq!(rb.find(b"HXY"), Some(3));
    }

    #[test]
    fn find_after_overflow_eviction() {
        let rb = RingBuf::new(4);
        rb.push(b"1234");
        rb.push(b"5678"); // 全部覆盖
        assert_eq!(rb.find(b"12"), None);
        assert_eq!(rb.find(b"5678"), Some(0));
    }

    #[test]
    fn find_from_position_ignores_history_and_cross_boundary_match() {
        let rb = RingBuf::new(32);
        rb.push(b"OLD-MARK|AB");
        let watermark = rb.write_position();

        // 历史中的完整 pattern 不得命中；边界两侧的 AB + CD 也不得拼接命中。
        let (pos, data, _) = rb.find_and_take_from(b"OLD-MARK", true, Some(watermark));
        assert_eq!(pos, None);
        assert!(data.is_empty());
        rb.push(b"CD|NEW-MARK");
        let (pos, data, _) = rb.find_and_take_from(b"ABCD", true, Some(watermark));
        assert_eq!(pos, None);
        assert!(data.is_empty());

        // 新数据中的 pattern 可以命中；FIFO 消费仍返回水位之前的历史前缀。
        let (pos, data, _) = rb.find_and_take_from(b"NEW-MARK", true, Some(watermark));
        assert_eq!(pos, Some(14));
        assert_eq!(data, b"OLD-MARK|ABCD|NEW-MARK");
    }

    #[test]
    fn find_from_position_survives_overflow_and_clear() {
        let rb = RingBuf::new(8);
        rb.push(b"history");
        let watermark = rb.write_position();
        rb.push(b"xxTARGET"); // 历史和新数据前缀被覆盖，只保留 xxTARGET。
        let (pos, _, overflow) = rb.find_and_take_from(b"TARGET", false, Some(watermark));
        assert_eq!(pos, Some(2));
        assert_eq!(overflow, 7);

        rb.clear();
        let watermark = rb.write_position();
        rb.push(b"TARGET");
        let (pos, data, _) = rb.find_and_take_from(b"TARGET", true, Some(watermark));
        assert_eq!(pos, Some(0));
        assert_eq!(data, b"TARGET");
    }

    #[test]
    fn find_ignoring_ansi_matches_visible_text_and_preserves_raw_bytes() {
        let rb = RingBuf::new(128);
        let raw = b"\x1b[31mAB\x1b[0m\x1b[32mCD\x1b[0m\n";
        rb.push(raw);

        // 原始字节匹配保持默认行为，不会跨颜色控制序列拼接。
        assert_eq!(rb.find(b"ABCD"), None);
        let (pos, data, overflow) = rb.find_and_take_ignoring_ansi(b"ABCD", true, None);
        assert_eq!(pos, Some(5));
        assert_eq!(data, b"\x1b[31mAB\x1b[0m\x1b[32mCD");
        assert_eq!(overflow, 0);
        // pattern 末字节之后的 reset/newline 仍按 FIFO 语义留给后续读取。
        assert_eq!(rb.take_all().0, b"\x1b[0m\n");
    }

    #[test]
    fn find_ignoring_ansi_skips_osc_and_st_strings() {
        let rb = RingBuf::new(256);
        rb.push(b"A\x1b]0;window-title\x07B\x1bPprivate-data\x1b\\C");
        let (pos, data, _) = rb.find_and_take_ignoring_ansi(b"ABC", true, None);
        assert_eq!(pos, Some(0));
        assert_eq!(data, b"A\x1b]0;window-title\x07B\x1bPprivate-data\x1b\\C");
    }

    #[test]
    fn find_ignoring_ansi_across_ring_wrap() {
        let rb = RingBuf::new(16);
        rb.push(b"0123456789");
        rb.take_all(); // 让后续 ANSI 数据跨物理环形边界。
        rb.push(b"\x1b[31mAB\x1b[0mCD");
        let (pos, data, _) = rb.find_and_take_ignoring_ansi(b"ABCD", true, None);
        assert_eq!(pos, Some(5));
        assert_eq!(data, b"\x1b[31mAB\x1b[0mCD");
    }

    #[test]
    fn find_ignoring_ansi_respects_new_data_watermark() {
        let rb = RingBuf::new(128);
        rb.push(b"\x1b[31mAB\x1b[0m");
        let watermark = rb.write_position();
        rb.push(b"\x1b[32mCD\x1b[0m");

        // `new` 不允许历史 AB 与新 CD 跨水位组成一次可见匹配。
        let (pos, data, _) = rb.find_and_take_ignoring_ansi(b"ABCD", true, Some(watermark));
        assert_eq!(pos, None);
        assert!(data.is_empty());

        // 新数据自己的 pattern 可命中，消费仍包含历史原始前缀。
        let (pos, data, _) = rb.find_and_take_ignoring_ansi(b"CD", true, Some(watermark));
        assert_eq!(pos, Some(16));
        assert_eq!(data, b"\x1b[31mAB\x1b[0m\x1b[32mCD");
    }

    #[test]
    fn take_prefix_basic() {
        let rb = RingBuf::new(16);
        rb.push(b"hello world");
        // 取走 0 字节
        let (empty, overflow) = rb.take_prefix(0);
        assert!(empty.is_empty());
        assert_eq!(overflow, 0);
        // 取走部分（截至 pattern 结尾）
        let (data, overflow) = rb.take_prefix(5);
        assert_eq!(data, b"hello");
        assert_eq!(overflow, 0);
        // 剩余数据仍在缓冲，且偏移相对新起点（剩余为 " world"）
        assert_eq!(rb.find(b"world"), Some(1));
        let (rest, _) = rb.take_all();
        assert_eq!(rest, b" world");
        // 取走超过未读长度 → 取走全部
        let rb2 = RingBuf::new(8);
        rb2.push(b"AB");
        let (all, _) = rb2.take_prefix(100);
        assert_eq!(all, b"AB");
    }

    #[test]
    fn take_prefix_across_wrap() {
        let rb = RingBuf::new(8);
        rb.push(b"ABCD"); // head=4 len=4
        rb.push(b"EFGH"); // head=0 len=8（满）
        rb.take_prefix(4); // 取走 ABCD → head=0 len=4
        rb.push(b"XY"); // head=2 len=6：物理 data[0..2]=XY + data[4..8]=EFGH
        // 逻辑序 wrap：EFGH(4..8) + XY(0..2)
        let (data, _) = rb.take_prefix(5); // 取走 EFGHX，跨 wrap
        assert_eq!(data, b"EFGHX");
        let (rest, _) = rb.take_all();
        assert_eq!(rest, b"Y");
        // 取走全部（n >= len）也应正确（上一段已消费 "Y"）
        rb.push(b"AB"); // head=2→write 2 字节，head=4 len=2
        let (all, _) = rb.take_prefix(100);
        assert_eq!(all, b"AB");
    }

    #[test]
    fn overflow_counts_old_and_incoming_bytes_for_all_small_capacities() {
        for capacity in 1..=16 {
            for initial in 0..=capacity {
                for incoming in 0..=2 * capacity {
                    let rb = RingBuf::new(capacity);
                    let stream: Vec<_> = (0..(initial + incoming) as u8).collect();
                    rb.push(&stream[..initial]);
                    rb.push(&stream[initial..]);
                    let dropped = stream.len().saturating_sub(capacity);
                    let (data, loss) = rb.take_all();
                    assert_eq!(data, &stream[dropped..]);
                    assert_eq!(
                        loss, dropped as u64,
                        "capacity={capacity}, initial={initial}, incoming={incoming}"
                    );
                }
            }
        }
        let rb = RingBuf::new(4);
        rb.push(b"AB");
        rb.push(b"123456");
        rb.push(b"78901");
        assert_eq!(rb.take_all(), (b"8901".to_vec(), 9));
    }

    #[test]
    fn ansi_preserves_utf8_across_chunks_ring_wrap_and_watermark() {
        let rb = RingBuf::new(64);
        rb.push(&[b'-'; 63]);
        rb.clear();
        let raw = "成 READY \x1b[31m中🚀文\x1b[0m!";
        // “成” 的 0x90、🚀 的 0x9F 既跨读块，也可能落在写入水位之后。
        rb.push(&raw.as_bytes()[..1]);
        let watermark = rb.write_position();
        for byte in &raw.as_bytes()[1..] {
            rb.push(std::slice::from_ref(byte));
        }
        let (pos, _, _) = rb.find_and_take_ignoring_ansi("成".as_bytes(), false, Some(watermark));
        assert_eq!(pos, None);
        let (pos, data, _) =
            rb.find_and_take_ignoring_ansi("READY 中🚀文".as_bytes(), true, Some(watermark));
        assert_eq!(pos, Some(4));
        assert_eq!(data, "成 READY \x1b[31m中🚀文".as_bytes());
        assert_eq!(rb.take_all().0, b"\x1b[0m!");
    }

    #[test]
    fn ansi_distinguishes_standalone_c1_and_utf8_inside_control_strings() {
        let rb = RingBuf::new(128);
        // “东” 的 UTF-8 末字节是 0x9C，不能提前终止 OSC 或 DCS。
        rb.push(b"A\x9b31mB\x9d");
        rb.push("东".as_bytes());
        rb.push(b"hidden\x9cC\x90");
        rb.push("东".as_bytes());
        rb.push(b"hidden\x1b\\D");
        assert_eq!(
            rb.find_and_take_ignoring_ansi(b"hidden", false, None).0,
            None
        );
        assert_eq!(
            rb.find_and_take_ignoring_ansi(b"ABCD", false, None).0,
            Some(0)
        );
    }

    #[test]
    fn cancellation_during_search_or_before_drain_preserves_rx() {
        let rb = RingBuf::new(16);
        rb.push(b"READY");
        let mut prepared = PreparedPattern::new(b"READY", false, None);
        let checks = std::cell::Cell::new(0);
        let found = rb.find_and_take_before(&mut prepared, true, None, || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        });
        assert_eq!(found, (None, vec![], 0));
        assert!(rb.take_for_read(None, || true).is_none());
        assert!(rb.take_for_read(Some((5, 1)), || true).is_none());
        assert_eq!(rb.take_all().0, b"READY");
    }

    #[test]
    fn read_snapshot_rejects_clears_replacements_and_overwrites() {
        let rb = RingBuf::new(4);
        assert!(rb.take_for_read(Some((0, 0)), || false).is_none());
        rb.push(b"ABCD");
        let (len, revision, _) = rb.read_snapshot();
        assert_eq!(rb.clear_if(|| false).unwrap(), 4);
        assert_eq!(rb.clear_if(|| false).unwrap(), 0);
        assert!(rb.take_for_read(Some((len, revision)), || false).is_none());
        rb.push(b"EFGH");
        assert!(rb.take_for_read(Some((len, revision)), || false).is_none());

        let (len, revision, _) = rb.read_snapshot();
        rb.push(b"I");
        assert!(rb.take_for_read(Some((len, revision)), || false).is_none());
        let (len, revision, _) = rb.read_snapshot();
        assert_eq!(
            rb.take_for_read(Some((len, revision)), || false),
            Some((b"FGHI".to_vec(), 1, revision))
        );

        rb.push(b"J");
        assert_eq!(
            rb.take_for_read(None, || false).unwrap(),
            (b"J".to_vec(), 1, revision + 1)
        );
        assert_eq!(
            rb.take_for_read(None, || false).unwrap(),
            (vec![], 1, revision + 1)
        );
    }

    #[test]
    fn prepared_match_rechecks_after_consumption_clear_and_overflow() {
        let rb = RingBuf::new(5);
        let mut query = PreparedPattern::new(b"OK", true, None);
        rb.push(b"\x1b]0OK"); // 未结束的 OSC 隐藏 OK。
        for _ in 0..2 {
            assert_eq!(rb.find_and_take_prepared(&mut query, true).0, None);
        }
        rb.take_prefix(3);
        // 消费只改变长度，写入版本不变。
        assert_eq!(rb.find_and_take_prepared(&mut query, false).0, Some(0));
        rb.clear();
        rb.push(b"01234");
        assert_eq!(rb.find_and_take_prepared(&mut query, true).0, None);
        rb.push(b"OK"); // 覆盖时长度不变，写入版本改变。
        assert_eq!(
            rb.find_and_take_prepared(&mut query, true),
            (Some(3), b"234OK".to_vec(), 2)
        );
        assert_eq!(rb.find_and_take_prepared(&mut query, true).0, None);
    }

    #[test]
    fn prepared_miss_is_local_to_the_buffer() {
        let first = RingBuf::new(4);
        let second = RingBuf::new(4);
        first.push(b"NO");
        second.push(b"OK");
        let mut query = PreparedPattern::new(b"OK", false, None);
        assert_eq!(first.find_and_take_prepared(&mut query, true).0, None);
        assert_eq!(second.find_and_take_prepared(&mut query, true).0, Some(0));
    }

    #[test]
    fn prepared_ansi_match_reparses_incomplete_utf8_and_rejects_invalid_sequences() {
        let rb = RingBuf::new(32);
        let mut query = PreparedPattern::new("中文".as_bytes(), true, None);
        rb.push(b"old:\xe4\xb8\xad\xe6\x96");
        assert_eq!(rb.find_and_take_prepared(&mut query, true).0, None);
        rb.push(b"\x87!");
        assert_eq!(
            rb.find_and_take_prepared(&mut query, true),
            (Some(4), "old:中文".as_bytes().to_vec(), 0)
        );

        // F4 9B 80 80 超出 Unicode 范围，9B 仍按独立 CSI 处理。
        rb.clear();
        rb.push(b"\xf4\x9b\x80\x8031mOK");
        assert_eq!(rb.find_and_take_ignoring_ansi(b"31m", false, None).0, None);
        assert_eq!(
            rb.find_and_take_ignoring_ansi(b"OK", false, None).0,
            Some(7)
        );
    }

    #[test]
    fn prepared_kmp_tracks_overlapping_prefixes_and_visible_offsets() {
        for ignore_ansi in [false, true] {
            let rb = RingBuf::new(64);
            let mut query = PreparedPattern::new(b"ABABX", ignore_ansi, None);
            rb.push(b"ABAB");
            assert_eq!(rb.find_and_take_prepared(&mut query, true).0, None);
            if ignore_ansi {
                rb.push(b"\x1b[34m");
            }
            rb.push(b"ABX!");
            let (pos, data, loss) = rb.find_and_take_prepared(&mut query, true);
            assert_eq!(pos, Some(2));
            assert_eq!(loss, 0);
            assert_eq!(
                data,
                if ignore_ansi {
                    &b"ABAB\x1b[34mABX"[..]
                } else {
                    b"ABABABX"
                }
            );
            assert_eq!(rb.take_all().0, b"!");
        }
    }
}

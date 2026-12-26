//! 每个 expect 独立维护搜索进度。环形下标只在持锁的本次扫描中有效，
//! 跨扫描保存模 2^64 的字节位置，顺序比较一律使用本次窗口内的偏移。仅未命中的完整检查可作为下一次的起点。
use super::{MAX_PATTERN_SIZE, RingBuffer};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

/// 常规扫描锁内预算。只有完整的 UTF-8 字符边界才可以交还锁。
pub(super) const SCAN_BYTES: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Scan {
    Hit(usize, usize),
    Miss,
    More,
    Stopped,
}

pub(crate) struct PreparedPattern<'a> {
    kmp: Kmp<'a>,
    min_position: Option<u64>,
    end_position: Option<u64>,
    miss: Option<Miss>,
    ansi: Option<AnsiHistory>,
    #[cfg(test)]
    pub(super) inspected: u64,
}

struct Kmp<'a> {
    pattern: Cow<'a, [u8]>,
    prefix: Vec<usize>,
}

/// 上一次检查的区间为 [origin, end)。末尾有不完整的 UTF-8 字符时，next 可以早于 end。
struct Miss {
    identity: Arc<()>,
    origin: u64,
    end: u64,
    cursor: Cursor,
}

#[derive(Clone, Copy)]
struct Cursor {
    next: u64,
    matched: usize,
    state: AnsiState,
}

/// 上次可见字节的原始位置，以及丢失前缀后能否从保留区起点独立解析。
#[derive(Default)]
struct AnsiHistory {
    positions: VecDeque<u64>,
    // 每个环形槽一位。标记扫描此字节前处于控制序列中，或此处是 UTF-8 续字节。
    // 仅用于仍处于上次稳定扫描区间的槽；已被写入覆盖的位置绝不沿用。
    needs_context: Vec<u64>,
}

/// 调用期间持有环形缓冲锁，所有偏移均相对于本次未读区。
#[derive(Clone, Copy)]
struct Window<'a> {
    data: &'a [u8],
    tail: usize,
    origin: u64,
    start: usize,
    end: usize,
}

impl<'a> Window<'a> {
    fn new(inner: &'a RingBuffer, min: Option<u64>, end: Option<u64>) -> Self {
        // 水位与当前写入位置的距离小于半个计数空间时，有符号差唯一确定先后。
        // 未来水位落在窗口末尾，已被取走或覆盖的水位落在起点。先裁剪再转 usize。
        let clip = |position| {
            let age = inner.write_position.wrapping_sub(position) as i64;
            inner.len - age.clamp(0, inner.len as i64) as usize
        };
        Self {
            data: &inner.data,
            tail: inner.tail(),
            origin: inner.write_position.wrapping_sub(inner.len as u64),
            start: min.map_or(0, clip),
            end: end.map_or(inner.len, clip),
        }
    }

    fn position(self, offset: usize) -> u64 {
        self.origin.wrapping_add(offset as u64)
    }

    // 与裁剪水位不同，缓存里的旧位置一旦不再属于本窗口就必须丢弃。
    // 可保留的距离最多为环容量，允许 end 作为下一个待扫描位置。
    fn offset(self, position: u64) -> Option<usize> {
        let offset = position.wrapping_sub(self.origin);
        (offset <= self.end as u64).then_some(offset as usize)
    }

    fn slot(self, pos: usize) -> usize {
        let index = self.tail + pos;
        if index < self.data.len() {
            index
        } else {
            index - self.data.len()
        }
    }

    fn byte(self, pos: usize) -> u8 {
        self.data[self.slot(pos)]
    }
}

impl AnsiHistory {
    fn restart(&mut self, capacity: usize) {
        self.positions.clear();
        self.needs_context.resize(capacity.div_ceil(64), 0);
    }

    fn record(&mut self, slot: usize, dependent: bool) {
        let mask = 1 << (slot % 64);
        let word = &mut self.needs_context[slot / 64];
        if dependent {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    fn can_resume(&self, slot: usize) -> bool {
        self.needs_context[slot / 64] & (1 << (slot % 64)) == 0
    }

    fn project(
        &mut self,
        view: Window<'_>,
        pos: usize,
        byte: u8,
        state: &mut AnsiState,
        utf8_end: &mut usize,
    ) -> bool {
        let continuation = pos < *utf8_end;
        self.record(view.slot(pos), continuation || *state != AnsiState::Ground);
        if continuation {
            // 合法字符的续字节不能作为独立 C1，也不能结束 OSC/DCS。
            return *state == AnsiState::Ground;
        }
        if (0xc2..=0xf4).contains(&byte) {
            *utf8_end = pos + utf8_width(byte, pos, view.end, |i| view.byte(i));
        }
        state.visible(byte)
    }

    /// 发生覆盖后，如果新首字节落在控制序列中，先从新的 Ground 重放一小段。
    /// 找到新旧解析都处于 Ground 的位置后，可见字节重新一致。继续检查可能从
    /// 改变过的前缀开始的候选，直至 KMP 的最长候选也完全落入公共后缀。
    /// 重放期间发现命中、遇到长控制串或无法证明一致时，交回完整查找决定最早命中位置。
    fn common_suffix(
        &mut self,
        view: Window<'_>,
        next: usize,
        kmp: &Kmp<'_>,
    ) -> (Option<usize>, usize) {
        const REPLAY_LIMIT: usize = 4096;
        let limit = next.min(REPLAY_LIMIT);
        let mut state = AnsiState::Ground;
        let mut utf8_end = 0;
        let mut matched = 0;
        let mut common = None;
        let mut shared_visible = 0;
        for pos in 0..limit {
            if common.is_none()
                && state == AnsiState::Ground
                && pos >= utf8_end
                && self.can_resume(view.slot(pos))
            {
                common = Some(pos);
            }
            if common.is_some() && matched <= shared_visible {
                // 保留从公共起点开始的字节，不能按当前重放位置截掉跨界候选。
                return (common, pos);
            }
            let byte = view.byte(pos);
            if self.project(view, pos, byte, &mut state, &mut utf8_end) && pos >= view.start {
                if kmp.advance(&mut matched, byte) {
                    return (None, pos + 1);
                }
                shared_visible += usize::from(common.is_some());
            }
        }
        (None, limit)
    }
}

impl<'a> PreparedPattern<'a> {
    pub(crate) fn new(
        pattern: impl Into<Cow<'a, [u8]>>,
        ignore_ansi: bool,
        min_position: Option<u64>,
    ) -> Self {
        Self {
            kmp: Kmp::new(pattern.into()),
            ansi: ignore_ansi.then(AnsiHistory::default),
            min_position,
            end_position: None,
            miss: None,
            #[cfg(test)]
            inspected: 0,
        }
    }

    /// 零超时只检查探测时已有的字节。换上界时不能复用旧的 UTF-8 边界或未命中结论。
    pub(crate) fn before(mut self, end: u64) -> Self {
        self.end_position = Some(end);
        self.miss = None;
        self
    }

    #[inline]
    fn count_scan(&mut self, _bytes: usize) {
        // 仅测试构建统计实际检查的原始位置数。按区间累加，避免在探针的热循环中逐字节计数。
        #[cfg(test)]
        {
            self.inspected += _bytes as u64;
        }
    }

    /// 每次扫描稳定的一段。只有 Hit 暴露相对偏移，必须在本次持锁期间消费。
    pub(super) fn search(
        &mut self,
        identity: &Arc<()>,
        inner: &RingBuffer,
        may_pause: bool,
        stopped: impl Fn() -> bool,
    ) -> Scan {
        let view = Window::new(inner, self.min_position, self.end_position);
        let len = self.kmp.pattern.len();
        if len == 0 {
            return Scan::Hit(view.start, view.start);
        }
        if len > MAX_PATTERN_SIZE || view.end.saturating_sub(view.start) < len {
            self.miss = None;
            return Scan::Miss;
        }

        let previous = self
            .miss
            .take()
            .filter(|m| Arc::ptr_eq(identity, &m.identity));
        // 连续两次观察到同一区间，即使末尾字符不完整也无需重试。
        if previous
            .as_ref()
            .is_some_and(|m| (m.origin, m.end) == (view.origin, view.position(view.end)))
        {
            self.miss = previous;
            return Scan::Miss;
        }
        let mut cursor = self.resume(previous, view);
        let from = view.offset(cursor.next).expect("游标已按当前窗口复核");
        let to = view.end;
        let mut utf8_end = from;
        let mut tentative = None;

        let mut scanned = to;
        for pos in from..to {
            if pos >= from + SCAN_BYTES && pos >= utf8_end && tentative.is_none() && may_pause {
                scanned = pos;
                break;
            }
            // 即便最后一轮不再让锁，长扫描中仍复核取消和截止。
            if !may_pause && pos != from && pos % SCAN_BYTES == 0 && stopped() {
                self.count_scan(pos - from);
                return Scan::Stopped;
            }
            let byte = view.byte(pos);
            if let Some(ansi) = &mut self.ansi {
                // 尾部最多 3 字节可能被新数据补成合法字符。按当前输入照常检查，
                // 仅在未命中时撤销这几步，避免误认独立 C1 控制码。
                if tentative.is_none()
                    && (0xc2..=0xf4).contains(&byte)
                    && pos + byte.leading_ones() as usize > to
                {
                    cursor.next = view.position(pos);
                    tentative = Some((cursor, ansi.positions.len()));
                }
                if !ansi.project(view, pos, byte, &mut cursor.state, &mut utf8_end)
                    || pos < view.start
                {
                    continue;
                }
                let position = view.position(pos);
                if tentative.is_none() && ansi.positions.len() == len {
                    ansi.positions.pop_front();
                }
                ansi.positions.push_back(position);
            }
            if self.kmp.advance(&mut cursor.matched, byte) {
                let first = match &self.ansi {
                    Some(ansi) => view
                        .offset(ansi.positions[ansi.positions.len() - len])
                        .expect("可见位置已按当前窗口复核"),
                    None => pos + 1 - len,
                };
                self.count_scan(pos + 1 - from);
                return Scan::Hit(first, pos + 1);
            }
        }

        self.count_scan(scanned - from);
        let checked_end = view.position(scanned);
        cursor.next = checked_end;
        if let (Some((saved, count)), Some(ansi)) = (tentative, &mut self.ansi) {
            cursor = saved;
            ansi.positions.truncate(count);
        }
        self.miss = Some(Miss {
            identity: identity.clone(),
            origin: view.origin,
            end: checked_end,
            cursor,
        });
        if scanned < to { Scan::More } else { Scan::Miss }
    }

    fn resume(&mut self, previous: Option<Miss>, view: Window<'_>) -> Cursor {
        if let Some(miss) = previous
            && let Some(next) = view.offset(miss.cursor.next)
        {
            let mut cursor = miss.cursor;
            if view.origin == miss.origin {
                return cursor;
            }
            if next > 0 {
                let (suffix, checked) = match &mut self.ansi {
                    Some(ansi) => ansi.common_suffix(view, next, &self.kmp),
                    None => (Some(0), 0),
                };
                self.count_scan(checked);
                if let Some(suffix) = suffix {
                    let retained =
                        if let Some(ansi) = &mut self.ansi {
                            while ansi.positions.front().is_some_and(|&p| {
                                view.offset(p).is_none_or(|offset| offset < suffix)
                            }) {
                                ansi.positions.pop_front();
                            }
                            ansi.positions.len()
                        } else {
                            next - suffix
                        };
                    // 已丢弃的前缀不能参与命中。按 KMP 失配链接退到仍完整保留的最长后缀。
                    while cursor.matched > retained {
                        cursor.matched = self.kmp.prefix[cursor.matched - 1];
                    }
                    return cursor;
                }
            }
        }
        let next = if let Some(ansi) = &mut self.ansi {
            ansi.restart(view.data.len());
            view.origin
        } else {
            view.position(view.start)
        };
        Cursor {
            next,
            matched: 0,
            state: AnsiState::Ground,
        }
    }
}

impl<'a> Kmp<'a> {
    fn new(pattern: Cow<'a, [u8]>) -> Self {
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

        Self { pattern, prefix }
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
pub(super) enum AnsiState {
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
    pub(super) fn visible(&mut self, byte: u8) -> bool {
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

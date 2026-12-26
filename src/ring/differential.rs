//! 差分测试。参考端维护连续的 FIFO，每次完整构造可见字节及原始位置，朴素比较所有窗口。
//! 只共享 ANSI 单字节转移，不使用环形下标、生产 UTF-8 辅助函数或匹配缓存。
use super::{AnsiState, PreparedPattern, RingBuf};
use std::sync::Arc;

struct Stream {
    ring: Arc<RingBuf>,
    capacity: usize,
    unread: Vec<u8>,
    // 参考模型使用从零起算的线性坐标；只在进出被测接口时平移起点。
    initial: u64,
    written: u64,
    lost: u64,
}

impl Stream {
    fn new(capacity: usize) -> Self {
        Self::at(capacity, 0)
    }

    fn at(capacity: usize, initial: u64) -> Self {
        let ring = RingBuf::new(capacity);
        ring.inner.lock().unwrap().write_position = initial;
        Self {
            ring,
            initial,
            capacity,
            unread: Vec::new(),
            written: 0,
            lost: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.ring.push(bytes);
        self.written += bytes.len() as u64;
        self.unread.extend_from_slice(bytes);
        let excess = self.unread.len().saturating_sub(self.capacity);
        self.unread.drain(..excess);
        self.lost += excess as u64;
    }

    fn take(&mut self, n: usize) {
        let taken = self
            .unread
            .drain(..n.min(self.unread.len()))
            .collect::<Vec<_>>();
        assert_eq!(self.ring.take_prefix(n), (taken, self.lost));
    }

    fn drain(&mut self) {
        assert_eq!(
            self.ring.take_all(),
            (std::mem::take(&mut self.unread), self.lost)
        );
    }

    fn clear(&mut self) {
        self.ring.clear();
        self.unread.clear();
    }
}

#[derive(Debug, Clone, Copy)]
struct Query<'a> {
    needle: &'a [u8],
    ansi: bool,
    min: Option<u64>,
    end: Option<u64>,
}

impl<'a> Query<'a> {
    fn prepare(self) -> PreparedPattern<'a> {
        let p = PreparedPattern::new(self.needle, self.ansi, self.min);
        if let Some(end) = self.end {
            p.before(end)
        } else {
            p
        }
    }

    fn reference(self, stream: &Stream) -> Option<(usize, usize)> {
        let base = stream.written - stream.unread.len() as u64;
        let start = self.min.unwrap_or(0).clamp(base, stream.written) - base;
        let end = self
            .end
            .unwrap_or(stream.written)
            .clamp(base, stream.written)
            - base;
        if self.needle.is_empty() {
            return Some((start as usize, start as usize));
        }

        // before 以后的字节不能用于补全字符。下界之前的字节仍会影响 ANSI 状态。
        let mut state = AnsiState::Ground;
        let projection: Vec<_> = stream.unread[..end as usize]
            .utf8_chunks()
            .flat_map(|chunk| {
                let valid = chunk.valid().bytes().map(|b| (b, b & 0xc0 == 0x80));
                let invalid = chunk.invalid().iter().map(|&b| (b, false));
                valid.chain(invalid)
            })
            .enumerate()
            .filter_map(|(pos, (byte, continuation))| {
                let visible = !self.ansi
                    || if continuation {
                        state == AnsiState::Ground
                    } else {
                        state.visible(byte)
                    };
                (visible && pos >= start as usize).then_some((pos, byte))
            })
            .collect();
        let window = projection
            .windows(self.needle.len())
            .find(|w| w.iter().map(|&(_, b)| b).eq(self.needle.iter().copied()))?;
        Some((window[0].0, window[window.len() - 1].0 + 1))
    }

    fn compare(self, stream: &mut Stream, p: &mut PreparedPattern<'_>, consume: bool) {
        let hit = self.reference(stream);
        let offset = hit.map(|(first, _)| first);
        // 对同一版本反复查找，覆盖缓存命中、缓存未命中以及只读命中后的首次消费。
        for take in [false, consume] {
            let expected = match hit {
                Some((_, end)) if take => stream.unread.drain(..end).collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            let actual = stream.ring.find_and_take_before(p, take, None, || false);
            assert_eq!(
                actual,
                (offset, expected, stream.lost),
                "{self:?}, capacity={}, written={}, consume={take}",
                stream.capacity,
                stream.written
            );
            assert_eq!(stream.ring.stats(), (stream.unread.len(), stream.lost));
            assert_eq!(
                stream.ring.write_position(),
                stream.initial.wrapping_add(stream.written)
            );
        }
    }
}

#[test]
fn every_split_respects_the_same_visible_projection_and_raw_boundaries() {
    let cases: &[(&[u8], &[u8])] = &[
        (b"ABABABABXtail", b"ABABX"),
        (b"A\x1b[31mBA\x9b0mBXtail", b"ABABX"),
        (b"A\x1b]title\x07B\x1bPdata\x1b\\C!", b"ABC"),
        (b"A\x9dB\x1b\\B\x90C\x9cC", b"BC"),
        (b"A\xe2\x9b\x84READY", b"\x9b\x84R"),
        (b"A\xe2\x9d\x84READY", b"READY"),
        (b"A\xf0\x9f\x9c\x80READY", b"\x9c\x80R"),
        (b"A\x1b]\xc2\x9cB\x07C", b"AC"),
        (b"\x9d\xf0\x9c\xa0\x80\x07X", b"\xa0"),
        (b"\x90\xe2\x9c\x80HIDDEN\x9cOK", b"OK"),
        (b"\xe2\x9b31mOK\xed\xa0\x80!", b"OK"),
        (b"\xf4\x90\x80\x80HIDDEN\x9cOK", b"OK"),
        (b"\x1b$BREADY\x1b[", b"READY"),
        (b"abc", b""),
    ];
    for &(bytes, needle) in cases {
        for split in 0..=bytes.len() {
            let base = split as u64;
            let cut = base + split as u64;
            for (min, end) in [
                (None, None),
                (Some(cut), None),
                (None, Some(cut)),
                (Some(base + 1), Some(cut)),
            ] {
                for ansi in [false, true] {
                    let q = Query {
                        needle,
                        ansi,
                        min,
                        end,
                    };
                    let mut p = q.prepare();
                    // 移动物理起点，让多字节字符、控制序列和匹配窗口跨环尾。
                    let mut s = Stream::new(bytes.len() + 1);
                    s.push(&bytes[..split]);
                    s.drain();
                    s.push(&bytes[..split]);
                    q.compare(&mut s, &mut p, false);
                    s.push(&bytes[split..]);
                    q.compare(&mut s, &mut p, true);
                    q.compare(&mut s, &mut p, false);
                    s.drain();
                }
            }
        }
    }
}

#[test]
fn every_partition_preserves_overlapping_matches_across_ansi_and_utf8() {
    let bytes = b"AA\x1b[0mA\xe2\x9b\x84!";
    let q = Query {
        needle: b"AA\xe2\x9b\x84",
        ansi: true,
        min: None,
        end: None,
    };
    // 每个内部边界各有拆分或合并两种选择，包括逐字节到达。
    for mask in 0..(1usize << (bytes.len() - 1)) {
        let mut s = Stream::new(bytes.len());
        let mut p = q.prepare();
        let mut from = 0;
        for end in 1..=bytes.len() {
            if end == bytes.len() || mask & (1 << (end - 1)) != 0 {
                s.push(&bytes[from..end]);
                q.compare(&mut s, &mut p, end == bytes.len());
                from = end;
            }
        }
        s.drain();
    }
}

#[test]
fn prepared_query_rechecks_identity_bounds_and_a_new_unread_origin() {
    let mut q = Query {
        needle: b"READY",
        ansi: true,
        min: None,
        end: None,
    };
    let mut p = q.prepare();
    let mut a = Stream::new(7);
    let mut b = Stream::new(7);
    // 同长度、同写入版本，第二个缓冲却应命中。
    a.push(b"\x1b]READY");
    b.push(b"..READY");
    q.compare(&mut a, &mut p, false);
    q.compare(&mut b, &mut p, false);
    for end in [6, 7, 3, 100] {
        q.end = Some(end);
        p = p.before(end);
        q.compare(&mut b, &mut p, false);
    }
    q.compare(&mut a, &mut p, false);
    a.push(b".."); // 覆盖 OSC 开头后，原来隐藏的内容成为第一处匹配。
    q.compare(&mut a, &mut p, true);
    a.clear();
    a.push(b"\x9dREADY");
    q.compare(&mut a, &mut p, false);
    a.take(1);
    q.compare(&mut a, &mut p, true);
    a.drain();
    b.drain();
}

#[test]
fn mixed_fifo_edits_match_a_fresh_linear_scan_after_each_step() {
    // 同一串操作在普通位置和即将回绕的位置都必须与线性模型一致。
    for initial in [0, u64::MAX - 13] {
        mixed_trace(initial);
    }
}

fn mixed_trace(initial: u64) {
    let pieces: &[&[u8]] = &[
        b"ABABABA",
        b"AABAAB",
        b"\x1b[31m",
        b"\x1b]A\x07",
        b"\x9dB\x9c",
        b"\x1bPAB\x1b\\",
        b"\xf0\x9f\x9c\x80",
        b"\xe2\x9b\x84",
        b"\xe2\x9d",
        b"\xc0\x80\x9b0m",
        b"\x1b(B",
        b"\x9cA",
        b"BBB",
        b"ABA",
        b"A",
        b"",
    ];
    let mut seed = 0x3e97_8a1b_u32;
    let mut pick = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % n
    };
    for cap in [1, 3, 7, 16, 31, 64] {
        for needle in [
            b"A".as_slice(),
            b"ABA",
            b"AAB",
            b"ABABA",
            b"\x9c",
            b"\x9b\x84",
            b"\x1b[",
        ] {
            for ansi in [false, true] {
                for min in [None, Some(11)] {
                    let mut q = Query {
                        needle,
                        ansi,
                        min,
                        end: None,
                    };
                    let mut p =
                        PreparedPattern::new(needle, ansi, min.map(|v| initial.wrapping_add(v)));
                    let mut s = Stream::at(cap, initial);
                    for _ in 0..96 {
                        match pick(20) {
                            0 => s.clear(),
                            1 => s.take(pick(cap + 2)),
                            2 => s.drain(),
                            3 => {
                                let end = s.written.saturating_sub(pick(cap) as u64)
                                    + pick(cap + 4) as u64;
                                q.end = Some(end);
                                p = p.before(initial.wrapping_add(end));
                            }
                            _ => {
                                let piece = pieces[pick(pieces.len())];
                                let split = pick(piece.len() + 1);
                                s.push(&piece[..split]);
                                q.compare(&mut s, &mut p, false);
                                s.push(&piece[split..]);
                            }
                        }
                        q.compare(&mut s, &mut p, pick(3) == 0);
                    }
                    s.drain();
                }
            }
        }
    }
}

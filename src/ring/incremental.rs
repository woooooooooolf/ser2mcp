//! 用扫描位置数检查复杂度，不依赖机器速度、线程调度或墙钟阈值。
use super::*;
use std::cell::Cell;

fn miss(ring: &RingBuf, pattern: &mut PreparedPattern<'_>) {
    assert_eq!(ring.find_and_take_prepared(pattern, false).0, None);
    let work = pattern.inspected;
    assert_eq!(ring.find_and_take_prepared(pattern, true).0, None);
    assert_eq!(pattern.inspected, work, "未变化的缓冲不能重复扫描");
}

#[test]
fn each_append_only_visits_the_new_span_even_at_capacity() {
    for ansi in [false, true] {
        for capacity in [1024 * 1024, 4096] {
            let ring = RingBuf::new(capacity);
            let mut pattern = PreparedPattern::new(b"READY", ansi, None);
            let mut block = [b'A'; 256];
            block[..6].copy_from_slice(b"\x1b[32mX");
            for step in 1..=4096 {
                ring.push(&block);
                miss(&ring, &mut pattern);
                assert_eq!(pattern.inspected, step * 256, "步骤 {step} 重扫了旧前缀");
            }
            ring.push(b"READY");
            let (at, bytes, loss) = ring.find_and_take_prepared(&mut pattern, true);
            assert_eq!(at, Some(capacity - 5));
            assert!(bytes.ends_with(b"READY"));
            assert_eq!(loss, 1024 * 1024 + 5 - capacity as u64);
            assert_eq!(pattern.inspected, 1024 * 1024 + 5);
        }
    }
}

#[test]
fn partial_utf8_only_revisits_the_unstable_suffix() {
    let ring = RingBuf::new(1024);
    let mut pattern = PreparedPattern::new(b"\x9c\x80!", true, None);
    ring.push(&[b'x'; 512]);
    miss(&ring, &mut pattern);
    for (step, (b, work)) in [(0xf0, 1), (0x9f, 2), (0x9c, 3), (0x80, 4)]
        .into_iter()
        .enumerate()
    {
        let prior = pattern.inspected;
        ring.push(&[b]);
        miss(&ring, &mut pattern);
        assert_eq!(pattern.inspected - prior, work, "UTF-8 字节 {step}");
    }
    ring.push(b"!");
    let (at, bytes, _) = ring.find_and_take_prepared(&mut pattern, true);
    assert_eq!(at, Some(514));
    assert_eq!(bytes.len(), 517);
}

#[test]
fn eviction_keeps_only_an_unbroken_suffix() {
    for ansi in [false, true] {
        let ring = RingBuf::new(6);
        let mut pattern = PreparedPattern::new(b"ABABX", ansi, None);
        ring.push(b"xxABAB");
        miss(&ring, &mut pattern);
        ring.push(b"ABX!");
        let (at, data, lost) = ring.find_and_take_prepared(&mut pattern, true);
        assert_eq!((at, data, lost), (Some(0), b"ABABX".to_vec(), 4));
        assert_eq!(ring.take_all().0, b"!");
        assert_eq!(pattern.inspected, 9);

        ring.push(b"xxABAB");
        miss(&ring, &mut pattern);
        ring.take_prefix(3);
        ring.push(b"X++");
        miss(&ring, &mut pattern);
        assert_eq!(ring.take_all().0, b"BABX++");
    }
}

#[test]
fn ansi_needs_a_fresh_origin_after_losing_escape_or_utf8_lead() {
    for (bytes, needle, expected) in [
        (&b"\x9dREADY"[..], &b"READY"[..], true),
        (&b"\xf0\x9d\x80\x80READY"[..], &b"READY!"[..], false),
    ] {
        let ring = RingBuf::new(bytes.len());
        let mut pattern = PreparedPattern::new(needle, true, None);
        ring.push(bytes);
        miss(&ring, &mut pattern);
        ring.push(b"!");
        let (at, _, lost) = ring.find_and_take_prepared(&mut pattern, true);
        assert_eq!(at.is_some(), expected);
        assert_eq!(lost, 1);
        assert!(pattern.inspected > bytes.len() as u64 + 1);
    }
}

#[test]
fn stopped_mid_scan_never_commits_or_caches_a_partial_miss() {
    for ansi in [false, true] {
        let ring = RingBuf::new(96 * 1024);
        let mut pattern = PreparedPattern::new(b"MARK", ansi, None);
        ring.push(&[b'.'; 64 * 1024]);
        ring.push(b"MARK!");
        let checks = Cell::new(0);
        let interrupted = ring.find_and_take_before(&mut pattern, true, None, || {
            checks.set(checks.get() + 1);
            checks.get() >= 2
        });
        assert_eq!(interrupted, (None, vec![], 0));
        assert!(pattern.inspected > 0 && pattern.inspected < 64 * 1024);
        let (at, bytes, _) = ring.find_and_take_prepared(&mut pattern, true);
        assert_eq!(at, Some(64 * 1024));
        assert!(bytes.ends_with(b"MARK"));
        assert_eq!(ring.take_all().0, b"!");
    }
}

#[test]
fn saturated_positions_do_not_turn_a_changed_ring_into_a_cached_miss() {
    let ring = RingBuf::new(4);
    ring.inner.lock().unwrap().write_position = u64::MAX - 4;
    let mut pattern = PreparedPattern::new(b"YES", true, None);
    ring.push(b"NO..");
    assert_eq!(ring.find_and_take_prepared(&mut pattern, false).0, None);
    ring.push(b"YES!");
    assert_eq!(ring.find_and_take_prepared(&mut pattern, true).0, Some(0));
}

#[test]
fn rolling_into_the_middle_of_a_color_code_rechecks_only_the_changed_prefix() {
    // 新起点每次落在 ESC [ 32 m 的 '[' 上。重新解释 '[32m' 后，两端的解析状态均为 Ground。
    let ring = RingBuf::new(4096 - 4);
    let mut pattern = PreparedPattern::new(b"READY", true, None);
    let mut bytes = [b'x'; 256];
    bytes[..8].copy_from_slice(b"RX \x1b[32m");
    for _ in 0..1024 {
        ring.push(&bytes);
        miss(&ring, &mut pattern);
    }
    assert!(
        pattern.inspected <= 1024 * (256 + 4),
        "实际检查 {} 个位置",
        pattern.inspected
    );
}

#[test]
fn new_visible_prefix_can_complete_a_match_across_a_recovered_boundary() {
    // 删掉 ESC 后，原来不可见的 [32m 可以参与命中。若丢掉新的 KMP 前缀就会漏报。
    for needle in [&b"[32mOK"[..], b"32mO", b"mOK", b"32m"] {
        let ring = RingBuf::new(80);
        let mut pattern = PreparedPattern::new(needle, true, None);
        ring.push(b"\x1b[32mOK......");
        miss(&ring, &mut pattern);
        ring.take_prefix(1);
        let (pos, data, _) = ring.find_and_take_prepared(&mut pattern, true);
        let expected = b"[32mOK"
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        assert_eq!(pos, Some(expected));
        assert_eq!(data, &b"[32mOK"[..expected + needle.len()]);
    }
}

fn pause_after_first_slice(ring: &RingBuf, pattern: &mut PreparedPattern<'_>) {
    let inner = ring.inner.lock().unwrap();
    assert_eq!(
        pattern.search(&ring.identity, &inner, true, || false),
        Scan::More
    );
}

#[test]
fn slicing_preserves_crossing_matches_and_raw_offsets_after_writes() {
    for ansi in [false, true] {
        let ring = RingBuf::new(SCAN_BYTES + 6);
        let mut pattern = PreparedPattern::new(b"ABCD", ansi, None);
        ring.push(&vec![b'x'; SCAN_BYTES - 2]);
        ring.push(b"ABCDtail");
        pause_after_first_slice(&ring, &mut pattern);
        // 模拟让锁期间入环并覆盖若干无关字节。
        ring.push(b"late");
        let (at, captured, lost) = ring.find_and_take_prepared(&mut pattern, true);
        assert_eq!(at, Some(SCAN_BYTES - 6));
        assert!(captured.ends_with(b"ABCD"));
        assert_eq!(lost, 4);
        assert_eq!(ring.take_all().0, b"taillate");
    }
}

#[test]
fn slicing_does_not_reuse_erased_prefixes_or_extend_a_zero_timeout_probe() {
    for ansi in [false, true] {
        let ring = RingBuf::new(SCAN_BYTES * 2);
        let mut pattern = PreparedPattern::new(b"ABCD", ansi, None);
        ring.push(&vec![b'x'; SCAN_BYTES - 2]);
        ring.push(b"ABtail");
        pause_after_first_slice(&ring, &mut pattern);
        ring.clear();
        ring.push(b"CDAB");
        miss(&ring, &mut pattern);
        assert_eq!(ring.take_all().0, b"CDAB");

        ring.push(&vec![b'x'; SCAN_BYTES]);
        ring.push(b"AB");
        let mut limited = pattern.before(ring.write_position());
        pause_after_first_slice(&ring, &mut limited);
        ring.push(b"CD!");
        miss(&ring, &mut limited);
        assert_eq!(ring.find_and_take(b"ABCD", true).0, Some(SCAN_BYTES));
        assert_eq!(ring.take_all().0, b"!");
    }
}

#[test]
fn slices_never_split_utf8_or_lose_ansi_state() {
    for bytes in [b"\xf0\x9d\x9c\x80".as_slice(), b"\xe2\x9b\x84", b"\xc2\x9d"] {
        for split in 1..bytes.len() {
            let ring = RingBuf::new(SCAN_BYTES * 2);
            let mut pattern = PreparedPattern::new(b"READY", true, None);
            ring.push(&vec![b'x'; SCAN_BYTES - split]);
            ring.push(bytes);
            ring.push(b"READY!");
            pause_after_first_slice(&ring, &mut pattern);
            let (at, _, _) = ring.find_and_take_prepared(&mut pattern, true);
            assert_eq!(at, Some(SCAN_BYTES - split + bytes.len()));
            assert_eq!(ring.take_all().0, b"!");
        }
    }
    let ring = RingBuf::new(SCAN_BYTES * 2);
    ring.push(&vec![b'x'; SCAN_BYTES - 3]);
    ring.push(b"A\x1b]B\x07BC!");
    let mut pattern = PreparedPattern::new(b"ABC", true, None);
    let (at, bytes, _) = ring.find_and_take_prepared(&mut pattern, true);
    assert_eq!(at, Some(SCAN_BYTES - 3));
    assert!(bytes.ends_with(b"A\x1b]B\x07BC"));
}

#[test]
fn recovering_a_ground_boundary_discards_kmp_prefixes_from_the_lost_context() {
    let ring = RingBuf::new(100);
    let mut pattern = PreparedPattern::new(b"ABABX", true, None);
    ring.push(b"AB\x1b[32mAB");
    miss(&ring, &mut pattern);
    ring.take_prefix(3);
    ring.push(b"X!");
    miss(&ring, &mut pattern);
    ring.push(b"ABABX");
    assert_eq!(ring.find_and_take_prepared(&mut pattern, true).0, Some(8));
}

#[test]
fn an_already_waiting_producer_gets_the_next_slice_before_the_scanner() {
    for immediate in [false, true] {
        let ring = RingBuf::new(3 * SCAN_BYTES);
        ring.push(&vec![b'x'; 2 * SCAN_BYTES]);
        let mut pattern = PreparedPattern::new(b"READY", true, None);
        if immediate {
            pattern = pattern.before(ring.write_position());
        }
        let (send, wait) = std::sync::mpsc::channel();
        let writer = ring.clone();
        let thread = std::thread::spawn(move || {
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            writer.push(b"READY");
        });
        let first = Cell::new(true);
        let (at, _, _) = ring.find_and_take_before(&mut pattern, true, None, || {
            if first.replace(false) {
                send.send(()).unwrap();
                // 在锁内确认写线程已占据等待位置。扫描必须先交出 inner，再申请下一段。
                let since = Instant::now();
                while ring.entry.try_lock().is_ok() {
                    assert!(since.elapsed() < Duration::from_secs(3));
                    std::thread::yield_now();
                }
            }
            false
        });
        thread.join().unwrap();
        if immediate {
            assert_eq!(at, None);
            assert!(ring.take_all().0.ends_with(b"READY"));
        } else {
            assert_eq!(at, Some(2 * SCAN_BYTES));
            assert_eq!(ring.stats(), (0, 0));
        }
    }
}

#[test]
fn repeated_prefix_can_rejoin_without_waiting_for_a_total_kmp_miss() {
    let ring = RingBuf::new(9000);
    let mut pattern = PreparedPattern::new(b"mmmX", true, None);
    ring.push(b"\x1b[32m");
    ring.push(&[b'm'; 8192]);
    miss(&ring, &mut pattern);
    let baseline = pattern.inspected;
    ring.take_prefix(1);
    miss(&ring, &mut pattern);
    assert!(pattern.inspected - baseline <= 7);
    ring.push(b"X!");
    let (at, _, _) = ring.find_and_take_prepared(&mut pattern, true);
    assert_eq!(at, Some(4 + 8192 - 3));
    assert_eq!(ring.take_all().0, b"!");
}

#[test]
fn replay_limit_falls_back_to_full_search_without_losing_newly_visible_markers() {
    let ring = RingBuf::new(9000);
    let mut pattern = PreparedPattern::new(b"READY", true, None);
    ring.push(b"\x1b]");
    ring.push(&[b'x'; 8192]);
    ring.push(b"READY!");
    miss(&ring, &mut pattern);
    ring.take_prefix(2);
    assert_eq!(
        ring.find_and_take_prepared(&mut pattern, true).0,
        Some(8192)
    );
    assert_eq!(ring.take_all().0, b"!");
}

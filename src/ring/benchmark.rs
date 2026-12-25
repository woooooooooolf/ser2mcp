//! 手动性能实验。使用真实的 RingBuf、PreparedPattern 和互斥锁，不接触串口。
//! 运行方式见 docs/MATCHING.md。时间仅用于同机对比，CI 通过确定性的工作量断言检查回退。
use super::*;
use std::cell::Cell;
use std::sync::Barrier;
use std::thread;

const CHUNK: usize = 256;
const MIB: usize = 1024 * 1024;
const MARKER: &[u8] = b"READY!";
const SAMPLES: usize = 128;

fn block() -> [u8; CHUNK] {
    let mut block = [b'x'; CHUNK];
    let line = "RX \x1b[32m中文\x1b[0m\r\n".as_bytes();
    block[..line.len()].copy_from_slice(line);
    block
}

fn percentile(sorted: &[u128], p: usize) -> u128 {
    sorted[(sorted.len() * p).div_ceil(100) - 1]
}

fn fragmented(ansi: bool, capacity: usize, bytes: usize, case: &str) {
    let ring = RingBuf::new(capacity);
    let mut matcher = PreparedPattern::new(MARKER, ansi, None);
    let block = block();
    let mut probes = Vec::with_capacity(bytes / CHUNK);
    let started = Instant::now();
    for _ in 0..bytes / CHUNK {
        ring.push(&block);
        let probe = Instant::now();
        assert!(ring.find_and_take_prepared(&mut matcher, false).0.is_none());
        probes.push(probe.elapsed().as_nanos());
    }
    let elapsed = started.elapsed();
    ring.push(MARKER);
    let hit = Instant::now();
    let result = ring.find_and_take_prepared(&mut matcher, false);
    let hit_ns = hit.elapsed().as_nanos();
    let dropped = (bytes + MARKER.len()).saturating_sub(capacity);
    assert_eq!(result, (Some(bytes - dropped), vec![], dropped as u64));
    probes.sort_unstable();
    println!(
        "case={case} ansi={ansi} probes={} bytes={bytes} elapsed_ns={} probe_p50_ns={} probe_p99_ns={} hit_ns={hit_ns}",
        probes.len(),
        elapsed.as_nanos(),
        percentile(&probes, 50),
        percentile(&probes, 99)
    );
}

fn contended_push(ansi: bool) {
    let ring = RingBuf::new(MIB + SAMPLES * CHUNK);
    ring.push(&vec![b'x'; MIB]);
    let mut matcher = PreparedPattern::new(MARKER, ansi, None);
    let gate = Barrier::new(2);
    let mut times = thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let block = block();
            let mut samples = Vec::with_capacity(SAMPLES);
            for _ in 0..SAMPLES {
                gate.wait();
                let before = Instant::now();
                ring.push(&block);
                samples.push(before.elapsed().as_nanos());
                gate.wait();
            }
            samples
        });
        for _ in 0..SAMPLES {
            let first = Cell::new(true);
            let result = ring.find_and_take_before(&mut matcher, false, None, || {
                // 第一次取消检查已持缓冲锁。写线程从该点竞争锁，计时包含调度开销。
                if first.replace(false) {
                    gate.wait();
                }
                false
            });
            assert_eq!(result.0, None);
            gate.wait();
        }
        writer.join().unwrap()
    });
    times.sort_unstable();
    println!(
        "case=contended ansi={ansi} samples={SAMPLES} push_p50_ns={} push_p99_ns={} push_max_ns={}",
        percentile(&times, 50),
        percentile(&times, 99),
        times.last().unwrap()
    );
}

#[test]
#[ignore = "仅用于本地优化构建的匹配性能对照"]
fn fragmented_stream() {
    for ansi in [false, true] {
        fragmented(ansi, MIB + MARKER.len(), MIB, "growing");
        fragmented(ansi, 64 * 1024, MIB / 4, "rolling");
        if ansi {
            // 让每次覆盖后的第一个字节落在颜色转义序列内部。
            fragmented(ansi, 64 * 1024 - 4, MIB / 4, "rolling_offset");
        }
        contended_push(ansi);
    }
}

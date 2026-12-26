//! 文件发送的提交边界和诊断。确认驱动已接受量，不能把它当作对端已收到。
use super::*;
use crate::manager::mock::{BlockAt, attach_blocked, disconnect};
use crate::sendfile::{ChunkIter, SendMode, estimate};
use std::fs::File;
use std::io::Write;

struct Source(std::path::PathBuf);

impl Source {
    fn new(data: &[u8]) -> Self {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "ser2mcp-boundary-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        File::create_new(&path).unwrap().write_all(data).unwrap();
        Self(path)
    }

    fn chunks(&self, mode: SendMode, size: usize) -> ChunkIter {
        let file = File::open(&self.0).unwrap();
        let n = file.metadata().unwrap().len();
        ChunkIter::new(file, mode, size, n)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

#[tokio::test]
async fn only_real_output_boundaries_get_a_gap() {
    for (mode, data, expected) in [
        (SendMode::Text, b"ABC".as_slice(), b"ABC".as_slice()),
        (SendMode::Base64, b"AB", b"QUI=\n"),
        (SendMode::Base64, b"", b""),
        (SendMode::Text, b"", b""),
    ] {
        let m = SerialManager::new();
        let (sent, _) = attach(&m, Behavior::Normal);
        let file = Source::new(data);
        let estimate = estimate(mode, data.len() as u64, 64, 60000, 115200).unwrap();
        let op = request(&m).send_file(file.chunks(mode, 64), 60000, Some(500));
        let out = tokio::time::timeout(Duration::from_secs(2), op)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.reason, "completed");
        assert_eq!(out.chunks, estimate.est_chunks);
        assert_eq!(out.sent_bytes, estimate.est_sent_bytes);
        assert_eq!(estimate.est_time_ms, 0);
        assert_eq!(*sent.lock().unwrap(), expected);
        assert_eq!(
            m.available("mock").send.last_reason.as_deref(),
            Some("completed")
        );
    }
}

#[tokio::test]
async fn pending_base64_newline_is_a_real_output_chunk() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let file = Source::new(b"ABC");
    let out = request(&m)
        .send_file(file.chunks(SendMode::Base64, 64), 60000, Some(250))
        .await
        .unwrap();
    assert_eq!(
        (out.reason.as_str(), out.sent_bytes, out.chunks),
        ("duration_limit", 4, 1)
    );
    assert_eq!(*sent.lock().unwrap(), b"QUJD");
    let plan = estimate(SendMode::Base64, 3, 64, 60000, 115200).unwrap();
    assert_eq!(
        (plan.est_chunks, plan.est_sent_bytes, plan.est_time_ms),
        (2, 5, 60000)
    );
}

#[tokio::test]
async fn no_more_driver_writes_after_a_short_write_exhausts_the_budget() {
    let m = Arc::new(SerialManager::new());
    let a = attach_blocked(&m, BlockAt::ShortWrite, Behavior::Normal);
    let owner = m.clone();
    let file = Source::new(b"ABCDEF");
    let chunks = file.chunks(SendMode::Text, 64);
    let tx = tokio::spawn(async move { request(&owner).send_file(chunks, 0, Some(250)).await });
    tokio::time::timeout(Duration::from_secs(2), a.entered)
        .await
        .unwrap()
        .unwrap();
    // 系统调用已进入驱动，在返回 2 个字节前跨过已知截止。
    tokio::time::sleep(Duration::from_millis(270)).await;
    assert!(!tx.is_finished());
    a.release.send(()).unwrap();
    let out = tx.await.unwrap().unwrap();
    assert_eq!(
        (out.reason.as_str(), out.sent_bytes, out.chunks),
        ("duration_limit", 2, 0)
    );
    assert_eq!(*a.sent.lock().unwrap(), b"AB");
    let p = m.available("mock").send;
    assert_eq!(
        (p.sent_bytes, p.chunks, p.last_reason.as_deref()),
        (2, 0, Some("duration_limit"))
    );
}

#[tokio::test]
async fn error_and_disconnect_both_remain_visible() {
    for behavior in [Behavior::FlushError, Behavior::ShortThenErrorAndDisconnect] {
        let m = Arc::new(SerialManager::new());
        let expected = if behavior == Behavior::FlushError {
            (ErrorCode::FlushFailed, ErrorStage::Flush, 4)
        } else {
            (ErrorCode::WriteFailed, ErrorStage::Write, 2)
        };
        let file = Source::new(b"ABCD");
        let err = if behavior == Behavior::FlushError {
            let a = attach_blocked(&m, BlockAt::Flush, behavior);
            let owner = m.clone();
            let src = file.chunks(SendMode::Text, 64);
            let tx = tokio::spawn(async move { request(&owner).send_file(src, 0, None).await });
            tokio::time::timeout(Duration::from_secs(2), a.entered)
                .await
                .unwrap()
                .unwrap();
            disconnect(&m, "mock");
            a.release.send(()).unwrap();
            tx.await.unwrap().unwrap_err()
        } else {
            attach(&m, behavior);
            request(&m)
                .send_file(file.chunks(SendMode::Text, 64), 0, None)
                .await
                .unwrap_err()
        };
        assert_eq!((err.code, err.stage, err.written), expected);
        assert_eq!(err.chunks, Some(0));
        let status = m.available("mock");
        assert_eq!(status.send.last_reason.as_deref(), Some("error"));
        assert_eq!(status.send.sent_bytes, err.written);
        assert!(status.read_error.is_some());
        assert_eq!(
            serde_json::json!(err)["device_error"],
            status.read_error.unwrap()
        );
    }
}

#[tokio::test]
async fn final_flush_and_eof_win_over_late_cancellation_and_outer_drop() {
    for mode in [SendMode::Text, SendMode::Base64] {
        for abort in [false, true] {
            let m = Arc::new(SerialManager::new());
            let a = attach_blocked(&m, BlockAt::Flush, Behavior::Normal);
            let file = Source::new(b"AB");
            let src = file.chunks(mode, 8);
            let owner = m.clone();
            let tx =
                tokio::spawn(async move { request(&owner).send_file(src, 60_000, None).await });
            tokio::time::timeout(Duration::from_secs(2), a.entered)
                .await
                .unwrap()
                .unwrap();
            let expected: &[u8] = if mode == SendMode::Text {
                b"AB"
            } else {
                b"QUI=\n"
            };
            let before = m.cancel_send("mock").unwrap();
            assert_eq!(
                (before.active, before.chunks, before.sent_bytes),
                (true, 0, expected.len() as u64)
            );
            if abort {
                tx.abort();
                assert!(tx.await.unwrap_err().is_cancelled());
                a.release.send(()).unwrap();
                drop(
                    tokio::time::timeout(Duration::from_secs(2), hold_queue(&m, "mock"))
                        .await
                        .unwrap(),
                );
            } else {
                a.release.send(()).unwrap();
                let result = tokio::time::timeout(Duration::from_secs(2), tx)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(result.reason, "completed");
            }
            let info = m.cancel_send("mock").unwrap();
            assert_eq!(
                (info.active, info.last_reason.as_deref(), info.chunks),
                (false, Some("completed"), 1)
            );
            assert_eq!(*a.sent.lock().unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn final_validation_detects_growth_during_flush_in_both_modes() {
    for mode in [SendMode::Text, SendMode::Base64] {
        let m = Arc::new(SerialManager::new());
        let a = attach_blocked(&m, BlockAt::Flush, Behavior::Normal);
        let file = Source::new(b"AB");
        let src = file.chunks(mode, 8);
        let owner = m.clone();
        let task = tokio::spawn(async move { request(&owner).send_file(src, 60_000, None).await });
        tokio::time::timeout(Duration::from_secs(2), a.entered)
            .await
            .unwrap()
            .unwrap();
        File::options()
            .append(true)
            .open(&file.0)
            .unwrap()
            .write_all(b"EXTRA")
            .unwrap();
        m.cancel_send("mock").unwrap();
        a.release.send(()).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let n = if mode == SendMode::Text { 2 } else { 5 };
        assert_eq!(
            (err.code, err.stage, err.written, err.chunks),
            (ErrorCode::FileChanged, ErrorStage::FileRead, n, Some(1))
        );
        assert_eq!(
            m.available("mock").send.last_reason.as_deref(),
            Some("error")
        );
    }
}

#[tokio::test]
async fn file_writes_use_line_rate_but_count_only_whole_logical_chunks() {
    for (behavior, limit, cancel) in [
        (Behavior::Normal, Some(5000), false),
        (Behavior::ShortEveryWrite, Some(5000), false),
        (Behavior::ShortEveryWrite, None, false),
        (Behavior::Normal, None, true),
        (Behavior::ShortEveryWrite, Some(5000), true),
    ] {
        let m = Arc::new(SerialManager::new());
        let a = attach_blocked(&m, BlockAt::Flush, behavior);
        request(&m)
            .configure(Some(9600), None, None, None, None, None)
            .await
            .unwrap();
        let payload = vec![0x55; 1024];
        let file = Source::new(&payload);
        let src = file.chunks(SendMode::Text, 1024);
        let owner = m.clone();
        let tx = tokio::spawn(async move { request(&owner).send_file(src, 60_000, limit).await });
        tokio::time::timeout(Duration::from_secs(2), a.entered)
            .await
            .unwrap()
            .unwrap();
        // 9600 bps、8N1，25 ms 正好是 24 字节。
        let progress = m.available("mock").send;
        assert_eq!((progress.sent_bytes, progress.chunks), (24, 0));
        if cancel {
            m.cancel_send("mock").unwrap();
        }
        a.release.send(()).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(2), tx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if cancel {
            assert_eq!(
                (out.reason.as_str(), out.sent_bytes, out.chunks),
                ("cancelled", 24, 0)
            );
        } else {
            assert_eq!(
                (out.reason.as_str(), out.sent_bytes, out.chunks),
                ("completed", 1024, 1)
            );
        }
        assert_eq!(*a.sent.lock().unwrap(), &payload[..out.sent_bytes as usize]);
    }
}

#[tokio::test]
async fn deadline_during_only_successful_flush_keeps_completed() {
    let m = Arc::new(SerialManager::new());
    let a = attach_blocked(&m, BlockAt::Flush, Behavior::Normal);
    let file = Source::new(b"ONE");
    let chunks = file.chunks(SendMode::Text, 64);
    let owner = m.clone();
    let tx =
        tokio::spawn(async move { request(&owner).send_file(chunks, 60_000, Some(250)).await });
    tokio::time::timeout(Duration::from_secs(2), a.entered)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(270)).await;
    a.release.send(()).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(2), tx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        (out.reason.as_str(), out.sent_bytes, out.chunks),
        ("completed", 3, 1)
    );
}

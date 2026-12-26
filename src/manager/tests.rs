use super::mock::{Behavior, attach};
use super::*;

mod blocking;
mod concurrency;
mod file_boundaries;
mod lifecycle;
mod reception;

fn request(m: &SerialManager) -> PortRequest<'_> {
    m.request("mock", CancellationToken::new()).unwrap()
}

async fn hold_queue(m: &SerialManager, name: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let io = m.registry.lock().unwrap().active[name].session.io.clone();
    io.lock_owned().await
}

fn expect_options(timeout_ms: u64) -> ExpectOptions {
    ExpectOptions {
        timeout_ms,
        consume: true,
        match_scope: MatchScope::Buffer,
        ignore_ansi: false,
    }
}

// 轮询到第一个挂起点，测试再精确决定下次轮询的顺序。
async fn poll_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
    tokio::select! {
        biased;
        _ = future => panic!("应当挂起"),
        _ = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn queued_io_never_moves_to_a_reopened_port() {
    let m = SerialManager::new();
    let (old, _) = attach(&m, Behavior::Normal);
    let lock = hold_queue(&m, "mock").await;
    let mut write = Box::pin(request(&m).write(b"OLD"));
    let mut configure = Box::pin(request(&m).configure(Some(9600), None, None, None, None, None));
    let mut send = Box::pin(request(&m).send_chunks(std::iter::once(Ok(vec![42])), 1, 0, None));
    let mut read = Box::pin(request(&m).read(1, 1, 0));
    let mut exchange = Box::pin(request(&m).exchange(b"X", 1, 1, 0));
    let mut expect = Box::pin(request(&m).expect_send(b"X", b"Y", expect_options(0)));
    poll_pending(write.as_mut()).await;
    poll_pending(configure.as_mut()).await;
    poll_pending(send.as_mut()).await;
    poll_pending(read.as_mut()).await;
    poll_pending(exchange.as_mut()).await;
    poll_pending(expect.as_mut()).await;
    // 模拟同名连接换代，所有排队操作都必须复核身份。
    let (new, buffer) = attach(&m, Behavior::Normal);
    buffer.push(b"X");
    drop(lock);
    for err in [
        write.await.unwrap_err(),
        configure.await.unwrap_err(),
        send.await.unwrap_err(),
        read.await.unwrap_err(),
        exchange.await.unwrap_err(),
        expect.await.unwrap_err(),
    ] {
        assert_eq!(
            (err.code, err.stage),
            (ErrorCode::SessionChanged, ErrorStage::Prepare)
        );
    }
    assert_eq!(buffer.stats().0, 1);
    assert_eq!(m.available("mock").baudrate, Some(DEFAULT_BAUDRATE));
    assert!(old.lock().unwrap().is_empty());
    assert!(new.lock().unwrap().is_empty());
}

#[tokio::test]
async fn concurrent_closes_do_not_remove_a_new_session() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let lock = hold_queue(&m, "mock").await;
    let mut first = Box::pin(m.close("mock"));
    let mut second = Box::pin(m.close("mock"));
    poll_pending(first.as_mut()).await;
    poll_pending(second.as_mut()).await;
    drop(lock);
    first.await.unwrap();
    let (new, _) = attach(&m, Behavior::Normal);
    let err = second.await.unwrap_err();
    assert_eq!(
        (err.code, err.stage),
        (ErrorCode::SessionChanged, ErrorStage::Close)
    );
    request(&m).write(b"ok").await.unwrap();
    assert_eq!(*new.lock().unwrap(), b"ok");
}

#[tokio::test]
async fn dropping_a_close_releases_its_claim() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let lock = hold_queue(&m, "mock").await;
    let mut closing = Box::pin(m.close("mock"));
    poll_pending(closing.as_mut()).await;
    drop(closing);
    drop(lock);
    assert_eq!(request(&m).write(b"ok").await.unwrap(), 2);
}

#[tokio::test]
async fn failed_file_writes_report_accepted_bytes_and_completed_chunks() {
    let m = SerialManager::new();
    for (behavior, accepted) in [
        (Behavior::Error, 0),
        (Behavior::WriteZero, 0),
        (Behavior::ShortThenError, 2),
        (Behavior::FlushError, 4),
    ] {
        let (sent, _) = attach(&m, behavior);
        let err = request(&m)
            .send_chunks(std::iter::once(Ok(b"abcd".to_vec())), 4, 0, None)
            .await
            .unwrap_err();
        let expected = if behavior == Behavior::FlushError {
            (ErrorCode::FlushFailed, ErrorStage::Flush)
        } else {
            (ErrorCode::WriteFailed, ErrorStage::Write)
        };
        assert_eq!((err.code, err.stage), expected);
        assert_eq!((err.written, err.chunks), (accepted, Some(0)));
        let p = m.available("mock").send;
        assert_eq!(p.sent_bytes, accepted);
        assert_eq!(sent.lock().unwrap().len() as u64, accepted);
        assert_eq!(p.chunks, 0);
        assert!(!p.active);
        assert_eq!(p.last_reason.as_deref(), Some("error"));
    }
}

#[tokio::test]
async fn dropping_a_sender_publishes_final_state() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let mut tx = Box::pin(request(&m).send_chunks(
        [Ok(b"abc".to_vec()), Ok(b"DEF".to_vec())].into_iter(),
        6,
        2000,
        None,
    ));
    poll_pending(tx.as_mut()).await;
    mock::wait_until(|| m.available("mock").send.chunks == 1).await;
    assert!(m.available("mock").send.active);
    drop(tx);
    drop(hold_queue(&m, "mock").await);
    let p = m.available("mock").send;
    assert!(!p.active);
    assert_eq!(p.last_reason.as_deref(), Some("cancelled"));
    assert_eq!((p.sent_bytes, p.chunks), (3, 1));
    m.close("mock").await.unwrap();
}

#[tokio::test]
async fn continuous_send_still_services_cancellation() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let mut tx = Box::pin(request(&m).send_chunks((0..32).map(|_| Ok(vec![1])), 32, 0, None));
    poll_pending(tx.as_mut()).await;
    assert!(m.cancel_send("mock").unwrap().active);
    let out = tx.await.unwrap();
    assert_eq!(out.reason, "cancelled");
    assert!(out.sent_bytes < 32);
}

#[tokio::test]
async fn reply_failure_discloses_consumption() {
    let m = SerialManager::new();
    let (_, b) = attach(&m, Behavior::Error);
    b.push(b"READY_tail");
    let err = request(&m)
        .expect_send(b"READY", b"Y", expect_options(0))
        .await
        .unwrap_err();
    assert!(err.message.contains("已消费 5 字节"), "{err}");
    assert_eq!(b.take_all().0, b"_tail");
}

#[tokio::test]
async fn late_pattern_cannot_consume_or_reply() {
    let m = SerialManager::new();
    let (sent, b) = attach(&m, Behavior::Normal);
    let mut wait = Box::pin(request(&m).expect_send(b"READY", b"Y", expect_options(5)));
    poll_pending(wait.as_mut()).await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    b.push(b"READY");
    let out = wait.await.unwrap();
    assert_eq!(out.reason, ExpectReason::Timeout);
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(b.stats().0, 5);
    let out = request(&m)
        .expect_send(b"READY", b"Y", expect_options(0))
        .await
        .unwrap();
    assert_eq!(out.reason, ExpectReason::Matched);
    assert_eq!(out.written, 1);
}

#[tokio::test]
async fn concurrent_upload_invalidates_idle_observation() {
    let m = SerialManager::new();
    for behavior in [Behavior::Append, Behavior::ClearThenAppend] {
        let (_, b) = attach(&m, behavior);
        b.push(b"OLD");
        let out = request(&m).read(0, 64, 500).await.unwrap();
        assert_eq!(out.reason, ReadReason::Idle);
        assert!(out.new_data_observed);
        assert_eq!(
            out.page.data,
            if behavior == Behavior::Append {
                &b"OLDNEW"[..]
            } else {
                b"NEW"
            }
        );
    }
}

#[tokio::test]
async fn configure_failure_retains_successfully_applied_values() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let e = request(&m)
        .configure(Some(9600), Some(DataBits::Seven), None, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.stage),
        (ErrorCode::ConfigureFailed, ErrorStage::Configure)
    );
    assert_eq!(e.field.as_deref(), Some("data_bits"));
    assert!(e.message.contains("uart_available"));
    let info = m.available("mock");
    assert_eq!(info.baudrate, Some(9600));
    assert_eq!(info.data_bits, Some(8));
}

#[tokio::test]
async fn send_state_wakes_all_close_waiters() {
    let send = Arc::new(SendState::new());
    send.begin(1024);

    let waiter_a = {
        let send = send.clone();
        tokio::spawn(async move { send.wait_done().await })
    };
    let waiter_b = {
        let send = send.clone();
        tokio::spawn(async move { send.wait_done().await })
    };

    // 让两个任务都进入 wait_done；修复前 notify_one 只能唤醒其中一个。
    tokio::time::sleep(Duration::from_millis(10)).await;
    send.finish("cancelled", 0, 0);

    tokio::time::timeout(Duration::from_secs(1), async {
        waiter_a.await.expect("第一个 close 等待任务不应崩溃");
        waiter_b.await.expect("第二个 close 等待任务不应崩溃");
    })
    .await
    .expect("所有并发 close 等待者都应被唤醒");
}

#[tokio::test]
async fn close_rejects_new_io_before_waiting_for_its_own_queue() {
    let manager = SerialManager::new();
    let (sent, _) = attach(&manager, Behavior::Normal);
    let lock = hold_queue(&manager, "mock").await;
    let mut first = Box::pin(manager.close("mock"));
    let mut second = Box::pin(manager.close("mock"));
    poll_pending(first.as_mut()).await;
    poll_pending(second.as_mut()).await;
    drop(first);
    // 另一份关闭请求仍有效，普通写入和关闭不存在的端口都应立即失败。
    let error = manager
        .request("mock", CancellationToken::new())
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::PortClosing);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), manager.close("absent"))
            .await
            .unwrap()
            .is_err()
    );
    drop(lock);
    second.await.unwrap();
    let (new, _) = attach(&manager, Behavior::Normal);
    assert!(sent.lock().unwrap().is_empty());
    assert!(new.lock().unwrap().is_empty());
}

#[tokio::test]
async fn file_error_after_a_complete_chunk_preserves_totals() {
    let manager = SerialManager::new();
    let (sent, _) = attach(&manager, Behavior::ShortThenError);
    let chunks = [Ok(b"ab".to_vec()), Ok(b"cd".to_vec())].into_iter();
    let error = request(&manager)
        .send_chunks(chunks, 4, 0, None)
        .await
        .unwrap_err();
    assert!(error.message.contains("累计驱动已接受 2 字节，完成 1 片"));
    let progress = manager.available("mock").send;
    assert_eq!((progress.sent_bytes, progress.chunks), (2, 1));
    assert_eq!(*sent.lock().unwrap(), b"ab");
}

#[tokio::test]
async fn overflow_is_reported_without_advancing_on_a_pure_wait() {
    let manager = SerialManager::new();
    let (_, buffer) = attach(&manager, Behavior::Normal);
    buffer.push(&[0; 128]);
    buffer.push(b"A");
    let options = ExpectOptions {
        consume: false,
        ..expect_options(0)
    };
    let miss = request(&manager).expect(None, b"Z", options).await.unwrap();
    let hit = request(&manager).expect(None, b"A", options).await.unwrap();
    assert_eq!((miss.matched, miss.page.overflow_delta), (false, 1));
    assert_eq!((hit.matched, hit.page.overflow_delta), (true, 0));
    let read = request(&manager).read(500, 4, 0).await.unwrap();
    assert_eq!(read.reason, ReadReason::MaxBytes);
    assert_eq!(read.page.data.len(), 128);
    assert_eq!(read.page.overflow_delta, 1);
    assert!(!read.new_data_observed);
    assert_eq!(
        request(&manager)
            .read(0, 4, 0)
            .await
            .unwrap()
            .page
            .overflow_delta,
        0
    );
}

#[tokio::test]
async fn impossible_pattern_rejected_before_any_write_or_consumption() {
    let m = SerialManager::new();
    let (sent, buf) = attach(&m, Behavior::Normal);
    let pattern = [b'A'; 129];
    buf.push(&pattern[..128]);
    for ignore_ansi in [false, true] {
        let options = ExpectOptions {
            ignore_ansi,
            ..expect_options(0)
        };
        for err in [
            request(&m)
                .expect(Some(b"GO"), &pattern, options)
                .await
                .unwrap_err(),
            request(&m)
                .expect_send(&pattern, b"GO", options)
                .await
                .unwrap_err(),
        ] {
            assert_eq!(
                (err.code, err.stage),
                (ErrorCode::InvalidArgument, ErrorStage::Validate)
            );
            assert_eq!(err.field.as_deref(), Some("pattern"));
        }
    }
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(buf.stats(), (128, 0));
    assert!(
        request(&m)
            .expect(None, &pattern[..128], expect_options(0))
            .await
            .unwrap()
            .matched
    );
}

#[tokio::test]
async fn exchange_read_failure_keeps_write_progress_and_rx() {
    let m = SerialManager::new();
    let (sent, buf) = attach(&m, Behavior::QueryError);
    let failure = request(&m).exchange(b"GO", 0, 128, 30).await.unwrap_err();
    assert_eq!(*sent.lock().unwrap(), b"GO");
    assert_eq!(buf.take_all().0, b"OK");
    assert_eq!(failure.code, ErrorCode::ReadFailed);
    assert!(failure.to_string().contains("2 字节"), "{failure}");
    assert_eq!(
        (failure.stage, failure.written, failure.consumed_bytes),
        (ErrorStage::Read, 2, 0)
    );
}

#[tokio::test]
async fn close_interrupts_pending_reply_without_consuming() {
    let m = SerialManager::new();
    let (sent, buf) = attach(&m, Behavior::Normal);
    let mut pending = Box::pin(request(&m).expect_send(b"READY", b"YES", expect_options(5000)));
    poll_pending(pending.as_mut()).await;
    let mut close = Box::pin(m.close("mock"));
    poll_pending(close.as_mut()).await;
    buf.push(b"READY");
    assert!(pending.await.is_err());
    close.await.unwrap();
    assert_eq!(buf.take_all().0, b"READY");
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_queue_releases_without_lock_or_progress_reset() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    request(&m)
        .send_chunks(std::iter::once(Ok(b"OLD".to_vec())), 3, 0, None)
        .await
        .unwrap();
    rx.push(b"READY");
    let lock = hold_queue(&m, "mock").await;
    let cancel = CancellationToken::new();
    let op = || m.request("mock", cancel.clone()).unwrap();
    let mut conf = Box::pin(op().configure(Some(9600), None, None, None, None, None));
    let mut write = Box::pin(op().write(b"GO"));
    let mut read = Box::pin(op().read(0, 1, 0));
    let mut exchange = Box::pin(op().exchange(b"GO", 0, 1, 0));
    let mut expect = Box::pin(op().expect(Some(b"GO"), b"READY", expect_options(0)));
    let mut reply = Box::pin(op().expect_send(b"READY", b"YES", expect_options(0)));
    let never_read = std::iter::from_fn(|| panic!("不能读取已取消的排队文件"));
    let mut send = Box::pin(op().send_chunks(never_read, 8, 0, None));
    poll_pending(conf.as_mut()).await;
    poll_pending(write.as_mut()).await;
    poll_pending(read.as_mut()).await;
    poll_pending(exchange.as_mut()).await;
    poll_pending(expect.as_mut()).await;
    poll_pending(reply.as_mut()).await;
    poll_pending(send.as_mut()).await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(1), async {
        for err in [
            conf.await.unwrap_err(),
            write.await.unwrap_err(),
            read.await.unwrap_err(),
            exchange.await.unwrap_err(),
            expect.await.unwrap_err(),
            reply.await.unwrap_err(),
            send.await.unwrap_err(),
        ] {
            assert_eq!(
                (err.stage, err.written, err.consumed_bytes),
                (ErrorStage::Prepare, 0, 0)
            );
            assert_eq!(err.code, ErrorCode::Cancelled);
        }
    })
    .await
    .expect("取消不应等待锁释放");
    drop(lock);
    assert!(m.request("mock", cancel).is_err());
    assert_eq!(*sent.lock().unwrap(), b"OLD");
    assert_eq!(rx.take_all().0, b"READY");
    let info = m.available("mock");
    assert_eq!(info.baudrate, Some(DEFAULT_BAUDRATE));
    assert_eq!(info.send.last_reason.as_deref(), Some("completed"));
    assert_eq!((info.send.sent_bytes, info.send.chunks), (3, 1));
}

#[tokio::test]
async fn cancelled_exchange_retains_late_bytes_and_discloses_prior_write() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let cancel = CancellationToken::new();
    let mut op = Box::pin(
        m.request("mock", cancel.clone())
            .unwrap()
            .exchange(b"GO", 0, 1, 5000),
    );
    poll_pending(op.as_mut()).await;
    mock::wait_until(|| *sent.lock().unwrap() == b"GO").await;
    cancel.cancel();
    rx.push(b"OK");
    let err = op.await.unwrap_err();
    assert_eq!(
        (err.stage, err.written, err.consumed_bytes),
        (ErrorStage::Read, 2, 0)
    );
    assert_eq!(request(&m).read(0, 1, 0).await.unwrap().page.data, b"OK");
    assert_eq!(*sent.lock().unwrap(), b"GO");
}

#[tokio::test]
async fn dropping_close_allows_new_requests_without_reviving_older_waiters() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let mut old = Box::pin(request(&m).expect_send(b"READY", b"OLD", expect_options(5000)));
    poll_pending(old.as_mut()).await;
    let mut close = Box::pin(m.close("mock"));
    poll_pending(close.as_mut()).await;
    drop(close);
    rx.push(b"READY");
    assert!(old.await.is_err());
    request(&m)
        .expect_send(b"READY", b"NEW", expect_options(0))
        .await
        .unwrap();
    assert_eq!(*sent.lock().unwrap(), b"NEW");
}

#[tokio::test]
async fn cancelled_active_file_preserves_progress_without_reading_next_chunk() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let cancel = CancellationToken::new();
    let chunks =
        std::iter::once(Ok(b"ONE".to_vec())).chain(std::iter::from_fn(|| panic!("多读取了一片")));
    let mut op = Box::pin(
        m.request("mock", cancel.clone())
            .unwrap()
            .send_chunks(chunks, 6, 0, None),
    );
    poll_pending(op.as_mut()).await;
    mock::wait_until(|| m.available("mock").send.chunks == 1).await;
    cancel.cancel();
    let result = op.await.unwrap();
    assert_eq!(result.reason, "cancelled");
    assert_eq!((result.sent_bytes, result.chunks), (3, 1));
    assert_eq!(*sent.lock().unwrap(), b"ONE");
    assert!(!m.available("mock").send.active);
}

#[test]
fn cancellation_after_short_write_prevents_the_next_driver_call() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::ShortThenError);
    let handle = m.registry.lock().unwrap().active["mock"].port.clone();
    let token = CancellationToken::new();
    let req = m.request("mock", token.clone()).unwrap();
    let error = write_locked(&handle, b"ABCDE", || {
        if !sent.lock().unwrap().is_empty() {
            token.cancel();
        }
        req.ensure_writable()
    })
    .unwrap_err();
    assert_eq!(
        (error.code, error.stage, error.written),
        (ErrorCode::Cancelled, ErrorStage::Write, 2)
    );
    assert_eq!(*sent.lock().unwrap(), b"AB");
}

#[tokio::test]
async fn file_change_returns_failed_transfer_with_real_progress() {
    use crate::sendfile::{ChunkIter, SendMode};
    use std::fs::File;
    use std::io::Write;
    for mode in [SendMode::Text, SendMode::Base64] {
        for grow in [false, true] {
            let m = SerialManager::new();
            let (sent, _) = attach(&m, Behavior::Normal);
            let path = std::env::temp_dir().join(format!(
                "ser2mcp-change-{}-{mode:?}-{grow}",
                std::process::id()
            ));
            let mut writer = File::create_new(&path).unwrap();
            writer.write_all(b"ABCDEFGH").unwrap();
            let chunks = ChunkIter::new(File::open(&path).unwrap(), mode, 4, 8);
            let mut sending = Box::pin(request(&m).send_file(chunks, 0, None));
            poll_pending(sending.as_mut()).await;
            mock::wait_until(|| m.available("mock").send.chunks == 1).await;
            if grow {
                writer.write_all(b"IJKL").unwrap();
            } else {
                writer.set_len(4).unwrap();
            }
            drop(writer);
            let err = sending.await.unwrap_err();
            std::fs::remove_file(path).unwrap();
            let progress = m.available("mock").send;
            assert_eq!(
                (err.stage, err.code),
                (ErrorStage::FileRead, ErrorCode::FileChanged)
            );
            assert_eq!(progress.last_reason.as_deref(), Some("error"));
            assert!(!progress.active);
            assert_eq!(err.written, progress.sent_bytes);
            assert_eq!(err.chunks, Some(progress.chunks));
            let expected: &[u8] = match (mode, grow) {
                (SendMode::Text, true) => b"ABCDEFGH",
                (SendMode::Text, false) => b"ABCD",
                (SendMode::Base64, true) => b"QUJDREVG",
                (SendMode::Base64, false) => b"QUJD",
            };
            assert_eq!(err.written, expected.len() as u64);
            assert_eq!(*sent.lock().unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn changed_file_while_queued_never_submits_first_chunk() {
    use crate::sendfile::{ChunkIter, SendMode};
    use std::fs::File;
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let path = std::env::temp_dir().join(format!("ser2mcp-queued-change-{}", std::process::id()));
    let writer = File::create_new(&path).unwrap();
    writer.set_len(8).unwrap();
    let chunks = ChunkIter::new(File::open(&path).unwrap(), SendMode::Text, 4, 8);
    let lock = hold_queue(&m, "mock").await;
    let mut sending = Box::pin(request(&m).send_file(chunks, 0, None));
    poll_pending(sending.as_mut()).await;
    writer.set_len(12).unwrap();
    drop(writer);
    drop(lock);
    let error = sending.await.unwrap_err();
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        (error.stage, error.written, error.chunks),
        (ErrorStage::FileRead, 0, Some(0))
    );
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disconnect_after_short_write_preserves_reason_and_count() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::ShortThenDisconnect);
    let error = request(&m).write(b"ABCD").await.unwrap_err();
    assert_eq!(
        (error.code, error.stage, error.written),
        (ErrorCode::DeviceDisconnected, ErrorStage::Write, 2)
    );
    assert_eq!(*sent.lock().unwrap(), b"AB");
}

#[tokio::test]
async fn file_read_error_is_distinct_from_length_change() {
    use crate::sendfile::{ChunkIter, SendMode};
    let path = std::env::temp_dir().join(format!("ser2mcp-write-only-{}", std::process::id()));
    let file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    file.set_len(4).unwrap();
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let chunks = ChunkIter::new(file, SendMode::Text, 4, 4);
    let err = request(&m).send_file(chunks, 0, None).await.unwrap_err();
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        (err.code, err.stage),
        (ErrorCode::FileReadFailed, ErrorStage::FileRead)
    );
    assert_eq!((err.written, err.chunks), (0, Some(0)));
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn serialized_error_is_closed_and_nullable_fields_are_required() {
    use serde_json::json;
    let error = IoError::new(ErrorCode::PortNotOpen, ErrorStage::Prepare, "missing");
    let mut value = json!(error);
    assert_eq!(
        value,
        json!({
            "code":"port_not_open", "stage":"prepare", "message":"missing", "field":null,
            "written":0, "consumed_bytes":0, "chunks":null, "snapshot":null, "device_error":null
        })
    );
    let schema = schemars::generate::SchemaSettings::default()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<IoError>();
    let validator = jsonschema::validator_for(&json!(schema)).unwrap();
    assert!(validator.is_valid(&value));
    value["extra"] = json!(1);
    assert!(!validator.is_valid(&value));
    value.as_object_mut().unwrap().remove("extra");
    value.as_object_mut().unwrap().remove("field");
    assert!(!validator.is_valid(&value));
}

#[test]
fn available_schema_accepts_closed_state_and_only_known_labels() {
    use serde_json::json;
    let m = SerialManager::new();
    let schema = schemars::generate::SchemaSettings::default()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<AvailableInfo>();
    let validator = jsonschema::validator_for(&json!(schema)).unwrap();
    assert!(validator.is_valid(&json!(m.available("mock"))));
    attach(&m, Behavior::Normal);
    let value = json!(m.available("mock"));
    assert!(validator.is_valid(&value));
    for (name, min, max) in [
        ("baudrate", 50, 4_000_000),
        ("data_bits", 5, 8),
        ("stop_bits", 1, 2),
        ("read_timeout_ms", 0, MAX_READ_TIMEOUT_MS as i64),
        ("buffer_size", 1, MAX_BUFFER_SIZE as i64),
    ] {
        let mut sample = value.clone();
        for (n, valid) in [(min - 1, false), (min, true), (max, true), (max + 1, false)] {
            sample[name] = json!(n);
            assert_eq!(validator.is_valid(&sample), valid, "{name}={n}");
        }
    }
    for property in ["/parity", "/flow_control", "/send/last_reason"] {
        let mut invalid = value.clone();
        *invalid.pointer_mut(property).unwrap() = json!("unsupported");
        assert!(!validator.is_valid(&invalid));
    }
}

#[tokio::test]
async fn configure_captures_the_updated_session_before_reopen() {
    let m = SerialManager::new();
    let (_, rx) = attach(&m, Behavior::Normal);
    rx.push(b"OLD");
    let state = request(&m)
        .configure_patch(PortConfigPatch {
            baudrate: Some(9600),
            ..Default::default()
        })
        .await
        .unwrap();
    m.close("mock").await.unwrap();
    attach(&m, Behavior::Normal);
    assert!(state.open);
    assert_eq!(state.port.as_deref(), Some("mock"));
    assert_eq!((state.baudrate, state.buffered_bytes), (Some(9600), 3));
    let reopened = m.available("mock");
    assert_eq!(
        (reopened.baudrate, reopened.buffered_bytes),
        (Some(DEFAULT_BAUDRATE), 0)
    );
}

#[tokio::test]
async fn optional_discard_failure_remains_visible_only_in_its_own_session() {
    let manager = SerialManager::new();
    let closed = manager.available("mock");
    assert_eq!((closed.input_discarded, closed.discard_error), (None, None));
    attach(&manager, Behavior::DiscardError);
    let failed = manager.available("mock");
    assert!(failed.open);
    assert_eq!(failed.input_discarded, Some(false));
    assert!(
        failed
            .discard_error
            .unwrap()
            .contains("mock discard failed")
    );
    let port = manager.registry.lock().unwrap().active["mock"].port.clone();
    assert!(session::discard_input(port.lock().unwrap().as_ref(), false).is_none());
    drop(port);
    manager.close("mock").await.unwrap();
    attach(&manager, Behavior::Normal);
    let ok = manager.available("mock");
    assert_eq!((ok.input_discarded, ok.discard_error), (Some(true), None));
}

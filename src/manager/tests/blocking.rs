//! 用一次性门闩暂停真实的同步调用路径。所有时序依赖显式信号，超时仅用于兜底。
use super::*;
use crate::manager::mock::{BlockAt, attach_blocked, attach_named};

async fn bounded<T>(task: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("独立请求未能及时推进")
}

async fn other_port_progresses() {
    for point in [BlockAt::Flush, BlockAt::Query, BlockAt::SetBaud] {
        let m = Arc::new(SerialManager::new());
        let a = attach_blocked(&m, point, Behavior::Normal);
        let (sent, rx) = attach_named(&m, "other", Behavior::Normal, 64);
        a.rx.push(b"A");
        let owner = m.clone();
        let first = tokio::spawn(async move {
            let req = request(&owner);
            match point {
                BlockAt::Flush => assert_eq!(req.write(b"X").await.unwrap(), 1),
                BlockAt::Query => {
                    assert_eq!(req.read(0, 64, 30_000).await.unwrap().page.data, b"A")
                }
                BlockAt::SetBaud => req
                    .configure(Some(9600), None, None, None, None, None)
                    .await
                    .unwrap(),
                BlockAt::ShortWrite | BlockAt::Retire => unreachable!(),
            }
        });
        bounded(a.entered).await.unwrap();

        // A 的第二次读取达到字节阈值，无需访问驱动。只能由会话许可阻止它抢走数据。
        let mut next = Box::pin(request(&m).read(60_000, 1, 0));
        poll_pending(next.as_mut()).await;
        // multi_thread 测试的根 future 不占 worker，必须将 B 显式派发给唯一的 worker。
        let other = m.clone();
        bounded(tokio::spawn(async move {
            let op = || other.request("other", Default::default()).unwrap();
            assert_eq!(op().write(b"B").await.unwrap(), 1);
            rx.push(b"OK");
            assert_eq!(op().read(0, 1, 0).await.unwrap().page.data, b"OK");
            other.close("other").await.unwrap();
        }))
        .await
        .unwrap();
        assert_eq!(*sent.lock().unwrap(), b"B");
        assert!(!m.available("other").open);
        assert!(!first.is_finished());
        poll_pending(next.as_mut()).await;
        a.release.send(()).unwrap();
        bounded(first).await.unwrap();
        let expected: &[u8] = if point == BlockAt::Query { b"" } else { b"A" };
        assert_eq!(bounded(next).await.unwrap().page.data, expected);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn synchronous_driver_calls_leave_current_thread_free() {
    other_port_progresses().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn synchronous_driver_calls_leave_the_only_worker_free() {
    other_port_progresses().await;
}

#[tokio::test]
async fn aborting_waiter_does_not_release_driver_or_let_close_finish() {
    let m = Arc::new(SerialManager::new());
    let a = attach_blocked(&m, BlockAt::Flush, Behavior::Normal);
    let owner = m.clone();
    let active = tokio::spawn(async move { request(&owner).write(b"ONE").await });
    bounded(a.entered).await.unwrap();
    active.abort();
    assert!(bounded(active).await.unwrap_err().is_cancelled());
    let mut permit = Box::pin(hold_queue(&m, "mock"));
    poll_pending(permit.as_mut()).await;
    drop(permit);
    let mut queued = Box::pin(request(&m).write(b"TWO"));
    poll_pending(queued.as_mut()).await;
    let mut closing = Box::pin(m.close("mock"));
    poll_pending(closing.as_mut()).await;
    assert_eq!(
        bounded(queued).await.unwrap_err().code,
        ErrorCode::PortClosing
    );
    assert!(m.available("mock").open);
    poll_pending(closing.as_mut()).await;
    a.release.send(()).unwrap();
    bounded(closing).await.unwrap();
    assert!(!m.available("mock").open);
    assert_eq!(*a.sent.lock().unwrap(), b"ONE");
}

#[tokio::test]
async fn cancellation_during_file_io_accounts_for_short_writes_and_completed_flushes() {
    for (point, accepted, chunks) in [(BlockAt::ShortWrite, 2, 0), (BlockAt::Flush, 3, 1)] {
        let m = Arc::new(SerialManager::new());
        let a = attach_blocked(&m, point, Behavior::Normal);
        let owner = m.clone();
        let transfer = tokio::spawn(async move {
            let input = [Ok(b"ONE".to_vec()), Ok(b"TWO".to_vec())];
            request(&owner)
                .send_chunks(input.into_iter(), 6, 0, None)
                .await
        });
        bounded(a.entered).await.unwrap();
        let before = m.cancel_send("mock").unwrap();
        assert!(before.active);
        assert_eq!(before.chunks, 0);
        assert!(!transfer.is_finished());
        a.release.send(()).unwrap();
        let result = bounded(transfer).await.unwrap().unwrap();
        assert_eq!(result.reason, "cancelled");
        assert_eq!((result.sent_bytes, result.chunks), (accepted, chunks));
        let after = m.available("mock").send;
        assert!(!after.active);
        assert_eq!(after.last_reason.as_deref(), Some("cancelled"));
        assert_eq!((after.sent_bytes, after.chunks), (accepted, chunks));
        assert_eq!(*a.sent.lock().unwrap(), &b"ONE"[..accepted as usize]);
    }
}

#[tokio::test]
async fn dropped_file_waiter_does_not_finalize_progress_before_driver_returns() {
    for offline in [false, true] {
        for (point, accepted, completed) in [(BlockAt::ShortWrite, 2, 0), (BlockAt::Flush, 3, 1)] {
            let m = Arc::new(SerialManager::new());
            let a = attach_blocked(&m, point, Behavior::Normal);
            let owner = m.clone();
            let tx = tokio::spawn(async move {
                request(&owner)
                    .send_chunks(
                        [Ok(b"ABC".to_vec()), Ok(b"DEF".to_vec())].into_iter(),
                        6,
                        0,
                        None,
                    )
                    .await
            });
            bounded(a.entered).await.unwrap();
            if offline {
                mock::disconnect(&m, "mock");
            }
            tx.abort();
            assert!(bounded(tx).await.unwrap_err().is_cancelled());
            assert!(m.available("mock").send.active);
            a.release.send(()).unwrap();
            let _permit = bounded(hold_queue(&m, "mock")).await;
            let after = m.available("mock").send;
            assert!(!after.active);
            let reason = if offline { "device_error" } else { "cancelled" };
            assert_eq!(after.last_reason.as_deref(), Some(reason));
            assert_eq!((after.sent_bytes, after.chunks), (accepted, completed));
            assert_eq!(*a.sent.lock().unwrap(), &b"ABC"[..accepted as usize]);
        }
    }
}

#[tokio::test]
async fn aborted_configuration_publishes_applied_settings_before_next_request() {
    let m = Arc::new(SerialManager::new());
    let a = attach_blocked(&m, BlockAt::SetBaud, Behavior::Normal);
    let owner = m.clone();
    let active = tokio::spawn(async move {
        request(&owner)
            .configure(Some(9600), None, None, None, None, None)
            .await
    });
    bounded(a.entered).await.unwrap();
    active.abort();
    assert!(bounded(active).await.unwrap_err().is_cancelled());
    a.release.send(()).unwrap();
    let _permit = bounded(hold_queue(&m, "mock")).await;
    assert_eq!(m.available("mock").baudrate, Some(9600));
}

#[tokio::test]
async fn failed_reply_after_abort_restores_the_undelivered_prefix() {
    let m = Arc::new(SerialManager::new());
    let a = attach_blocked(&m, BlockAt::Flush, Behavior::FlushError);
    a.rx.push(b"READYtail");
    let owner = m.clone();
    let active = tokio::spawn(async move {
        request(&owner)
            .expect_send(b"READY", b"!", expect_options(0))
            .await
    });
    bounded(a.entered).await.unwrap();
    active.abort();
    assert!(bounded(active).await.unwrap_err().is_cancelled());
    a.release.send(()).unwrap();
    let page = bounded(request(&m).read(0, 1, 0)).await.unwrap().page;
    assert_eq!(page.data, b"READY");
    assert_eq!(a.rx.take_all().0, b"tail");
    assert_eq!(*a.sent.lock().unwrap(), b"!");
}

#[tokio::test]
async fn cancelled_patch_stops_before_the_next_driver_call_and_publishes_the_first() {
    let m = Arc::new(SerialManager::new());
    let a = attach_blocked(&m, BlockAt::SetBaud, Behavior::Normal);
    let token = CancellationToken::new();
    let op = token.clone();
    let owner = m.clone();
    let active = tokio::spawn(async move {
        owner
            .request("mock", op)
            .unwrap()
            .configure(Some(9600), Some(DataBits::Seven), None, None, None, None)
            .await
    });
    bounded(a.entered).await.unwrap();
    token.cancel();
    a.release.send(()).unwrap();
    let err = bounded(active).await.unwrap().unwrap_err();
    assert_eq!(
        (err.code, err.stage),
        (ErrorCode::Cancelled, ErrorStage::Configure)
    );
    assert_eq!(err.field.as_deref(), Some("data_bits"));
    let state = m.available("mock");
    assert_eq!((state.baudrate, state.data_bits), (Some(9600), Some(8)));
}

#[tokio::test]
async fn slow_file_read_cannot_block_another_port_or_submit_after_cancellation() {
    let m = Arc::new(SerialManager::new());
    let (sent, _) = attach(&m, Behavior::Normal);
    let (other, _) = attach_named(&m, "other", Behavior::Normal, 16);
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let chunks = std::iter::once_with(move || {
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(8)).unwrap();
        Ok(b"NO".to_vec())
    });
    let owner = m.clone();
    let send = tokio::spawn(async move { request(&owner).send_chunks(chunks, 2, 0, None).await });
    bounded(ready).await.unwrap();
    assert!(m.cancel_send("mock").unwrap().active);
    bounded(m.request("other", Default::default()).unwrap().write(b"OK"))
        .await
        .unwrap();
    assert!(!send.is_finished());
    release.send(()).unwrap();
    let result = bounded(send).await.unwrap().unwrap();
    assert_eq!(result.reason, "cancelled");
    assert_eq!((result.sent_bytes, result.chunks), (0, 0));
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(*other.lock().unwrap(), b"OK");
}

#[tokio::test]
async fn simultaneous_driver_error_and_read_failure_preserve_every_write_path() {
    for action in ["write", "exchange", "expect", "reply"] {
        let m = SerialManager::new();
        let (sent, rx) = attach(&m, Behavior::ShortThenErrorAndDisconnect);
        rx.push(b"READYtail");
        let operation = request(&m);
        let data = b"DATA";
        let error = match action {
            "write" => operation.write(data).await.unwrap_err(),
            "exchange" => operation.exchange(data, 0, 1, 0).await.unwrap_err(),
            "expect" => operation
                .expect(Some(data), b"READY", expect_options(0))
                .await
                .unwrap_err(),
            _ => operation
                .expect_send(b"READY", data, expect_options(0))
                .await
                .unwrap_err(),
        };
        assert_eq!(error.code, ErrorCode::WriteFailed);
        assert_eq!(error.written, 2);
        assert_eq!(*sent.lock().unwrap(), b"DA");
        assert_eq!(
            error.device_error.as_deref(),
            Some("mock disconnected during write")
        );
        if action == "reply" {
            assert_eq!(error.stage, ErrorStage::ReplyWrite);
            assert_eq!(error.consumed_bytes, 5);
            assert_eq!(error.snapshot.unwrap().next_offset, 0);
            assert_eq!(request(&m).read(0, 1, 0).await.unwrap().page.data, b"READY");
            assert_eq!(rx.take_all().0, b"tail");
        } else {
            assert_eq!(error.stage, ErrorStage::Write);
            assert_eq!(error.consumed_bytes, 0);
            assert_eq!(rx.take_all().0, b"READYtail");
        }
    }
}

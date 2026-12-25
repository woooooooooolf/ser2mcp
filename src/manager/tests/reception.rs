//! 确定性地控制输入、错误、取消和锁的顺序，不使用固定 sleep。
use super::*;
use crate::manager::mock::{attach_named, attach_with_capacity, disconnect};

fn page(m: &SerialManager, n: usize) -> PortRequest<'_> {
    request(m).page_size(PageSize::try_from(n).unwrap())
}

async fn prompt<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), f)
        .await
        .expect("断线后未及时结束等待")
}

#[tokio::test]
async fn unread_snapshot_survives_overflow_and_only_settles_delta_once() {
    let m = SerialManager::new();
    let (_, rx) = attach_with_capacity(&m, Behavior::Normal, 8);
    rx.push(b"abc01234567");
    let first = page(&m, 3).read(1000, 1, 0).await.unwrap();
    assert_eq!(first.reason, ReadReason::MaxBytes);
    assert_eq!(first.page.data, b"012");
    assert_eq!(first.page.overflow_delta, 3);
    let info = first.page.snapshot.unwrap();
    assert_eq!(
        (info.total_bytes, info.next_offset, info.remaining_bytes),
        (8, 3, 5)
    );

    rx.push(b"........ABCDEFGH");
    let state = m.available("mock");
    assert_eq!(state.buffered_bytes, 13);
    assert_eq!(state.overflow_total, 11);
    let again = page(&m, 2).read_snapshot(&info.id, 0).await.unwrap();
    assert_eq!(again.page.data, b"01");
    assert_eq!(again.page.snapshot.as_ref(), Some(&info));
    assert_eq!(again.page.overflow_delta, 0);
    assert_eq!(again.page.overflow_total, 11);
    assert_eq!(info.overflow_delta, 3);
    assert_eq!(info.overflow_total, 3);
    let rest = request(&m).read(60_000, 128, 0).await.unwrap();
    assert_eq!(rest.reason, ReadReason::Page);
    assert!(!rest.new_data_observed);
    assert_eq!(rest.page.data, b"34567");
    assert_eq!(rest.page.buffered, 8);
    let live = request(&m).read(0, 1, 0).await.unwrap();
    assert_eq!(live.page.data, b"ABCDEFGH");
    assert_eq!(live.page.overflow_delta, 8);
    assert_eq!(
        request(&m)
            .read_snapshot(&info.id, 0)
            .await
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot
    );
}

#[tokio::test]
async fn stale_and_skipping_offsets_do_not_move_a_cursor_or_touch_live_bytes() {
    let m = SerialManager::new();
    let (_, rx) = attach(&m, Behavior::Normal);
    rx.push(b"01234567");
    let saved = page(&m, 2)
        .read(0, 1, 0)
        .await
        .unwrap()
        .page
        .snapshot
        .unwrap();
    rx.push(b"NEW");
    for (id, offset) in [
        ("old", 0),
        (saved.id.as_str(), 3),
        (&saved.id, 8),
        (&saved.id, usize::MAX),
    ] {
        let e = request(&m).read_snapshot(id, offset).await.unwrap_err();
        assert_eq!(
            (e.code, e.stage),
            (ErrorCode::InvalidSnapshot, ErrorStage::Snapshot)
        );
        assert_eq!(e.snapshot.as_deref(), Some(&saved));
    }
    // 上一页只收到一部分，跨过先前返回位置的重读应仅推进新覆盖的范围。
    let overlap = page(&m, 3).read_snapshot(&saved.id, 1).await.unwrap().page;
    assert_eq!(overlap.data, b"123");
    assert_eq!(overlap.snapshot.unwrap().next_offset, 4);
    assert_eq!(request(&m).read(0, 1, 0).await.unwrap().page.data, b"4567");
    assert_eq!(rx.take_all().0, b"NEW");
    assert_eq!(
        request(&m).read(0, 1, 0).await.unwrap().reason,
        ReadReason::Timeout
    );
    let replay = request(&m).read_snapshot(&saved.id, 0).await.unwrap();
    assert_eq!(replay.page.data, b"01234567");
    assert!(!m.available("mock").pending);
    assert_eq!(request(&m).clear().unwrap(), 0);
    assert!(request(&m).read_snapshot(&saved.id, 0).await.is_err());
}

#[tokio::test]
async fn pending_snapshot_blocks_exchange_and_matching_before_writes() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    rx.push(b"DATA");
    let first = page(&m, 1).exchange(b"X", 0, 1, 0).await.unwrap().1;
    assert_eq!(first.reason, ReadReason::Timeout);
    let saved = first.page.snapshot.unwrap();
    assert_eq!(saved.source, "uart_exchange");
    rx.push(b"READY");
    for err in [
        request(&m).exchange(b"RETRY", 0, 1, 0).await.unwrap_err(),
        request(&m)
            .expect(Some(b"RETRY"), b"READY", expect_options(0))
            .await
            .unwrap_err(),
        request(&m)
            .expect_send(b"READY", b"RETRY", expect_options(0))
            .await
            .unwrap_err(),
    ] {
        assert_eq!(
            (err.code, err.stage),
            (ErrorCode::SnapshotPending, ErrorStage::Snapshot)
        );
        assert_eq!(err.snapshot.as_deref(), Some(&saved));
        assert_eq!((err.written, err.consumed_bytes), (0, 0));
    }
    assert_eq!(*sent.lock().unwrap(), b"X");
    assert_eq!(m.available("mock").buffered_bytes, 8);
    assert_eq!(request(&m).clear().unwrap(), 8);
    assert!(!m.available("mock").pending);
    assert!(m.available("mock").snapshot.is_none());
    assert_eq!(rx.stats().0, 0);
}

#[tokio::test]
async fn new_session_cannot_use_old_snapshot_or_pending_clear() {
    let m = SerialManager::new();
    let (_, old) = attach(&m, Behavior::Normal);
    old.push(b"OLD");
    let id = page(&m, 1)
        .read(0, 1, 0)
        .await
        .unwrap()
        .page
        .snapshot
        .unwrap()
        .id;
    let clear = request(&m);
    m.close("mock").await.unwrap();
    let (_, new) = attach(&m, Behavior::Normal);
    new.push(b"NEW");
    let current = page(&m, 1)
        .read(0, 1, 0)
        .await
        .unwrap()
        .page
        .snapshot
        .unwrap();
    assert_ne!(id, current.id);
    assert!(request(&m).read_snapshot(&id, 0).await.is_err());
    assert!(clear.clear().is_err());
    assert_eq!(request(&m).read(0, 1, 0).await.unwrap().page.data, b"EW");
}

#[tokio::test]
async fn match_with_ansi_is_captured_once_and_replay_never_writes() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let prefix = "旧日志 R\x1b[32mEADY".as_bytes();
    rx.push(prefix);
    rx.push(b"tail");
    let opts = ExpectOptions {
        ignore_ansi: true,
        ..expect_options(0)
    };
    let first = page(&m, 1).expect_send(b"READY", b"!", opts).await.unwrap();
    assert!(first.matched);
    let id = first.page.snapshot.unwrap().id;
    for (i, expected) in prefix.iter().enumerate() {
        let item = page(&m, 1).read_snapshot(&id, i).await.unwrap();
        assert_eq!(item.page.data.as_slice(), std::slice::from_ref(expected));
    }
    assert!(
        !request(&m)
            .expect_send(b"READY", b"!", opts)
            .await
            .unwrap()
            .matched
    );
    let peek = ExpectOptions {
        consume: false,
        ..opts
    };
    assert!(
        request(&m)
            .expect(None, b"tail", peek)
            .await
            .unwrap()
            .matched
    );
    assert_eq!(m.available("mock").snapshot.unwrap().id, id);
    assert_eq!(rx.take_all().0, b"tail");
    assert_eq!(*sent.lock().unwrap(), b"!");
}

#[tokio::test]
async fn failed_reply_keeps_full_prefix_available_even_when_first_page_is_short() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::ShortThenError);
    rx.push(b"0123READYtail");
    let err = page(&m, 1)
        .expect_send(b"READY", b"YES", expect_options(0))
        .await
        .unwrap_err();
    assert_eq!(
        (err.stage, err.written, err.consumed_bytes),
        (ErrorStage::ReplyWrite, 2, 9)
    );
    let saved = err.snapshot.unwrap();
    assert_eq!((saved.next_offset, saved.remaining_bytes), (0, 9));
    assert_eq!(m.available("mock").buffered_bytes, 13);
    assert_eq!(
        request(&m).read(0, 1, 0).await.unwrap().page.data,
        b"0123READY"
    );
    assert_eq!(rx.take_all().0, b"tail");
    assert_eq!(*sent.lock().unwrap(), b"YE");
}

#[tokio::test]
async fn healthy_port_writes_before_disconnect_wakes_empty_read() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let (tx, _) = attach_named(&m, "other", Behavior::Normal, 32);
    let mut a = Box::pin(request(&m).read(1000, 64, 300_000));
    poll_pending(a.as_mut()).await;
    let b = m.request("other", Default::default()).unwrap().write(b"OK");
    let write = prompt(b).await;
    poll_pending(a.as_mut()).await;
    disconnect(&m, "mock");
    let read = prompt(a).await.unwrap();
    assert_eq!(read.reason, ReadReason::DeviceError);
    assert_eq!(read.read_error.as_deref(), Some("mock disconnected"));
    assert!(read.page.data.is_empty());
    assert_eq!(write.unwrap(), 2);
    assert_eq!(*tx.lock().unwrap(), b"OK");
}

#[tokio::test]
async fn disconnect_beats_fresh_match_and_allows_tail_recovery() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::QueryError);
    let mut op = Box::pin(request(&m).expect_send(b"READY", b"YES", expect_options(300_000)));
    poll_pending(op.as_mut()).await;
    rx.push(b"READYtail");
    disconnect(&m, "mock");
    let out = prompt(op).await.unwrap();
    assert!(!out.matched);
    assert_eq!(out.reason, ExpectReason::DeviceError);
    assert_eq!(out.written, 0);
    assert_eq!(out.page.buffered, 9);
    assert!(sent.lock().unwrap().is_empty());
    let data = prompt(request(&m).read(0, 1024, 300_000)).await.unwrap();
    assert_eq!(data.reason, ReadReason::DeviceError);
    assert_eq!(data.page.data, b"READYtail");
    let empty = prompt(request(&m).read(0, 1024, 300_000)).await.unwrap();
    assert!(empty.page.data.is_empty());
    assert_eq!(empty.reason, ReadReason::DeviceError);
}

#[tokio::test]
async fn disconnect_during_command_wait_preserves_written_and_held_tail() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let mut op = Box::pin(request(&m).expect(Some(b"GO"), b"DONE", expect_options(300_000)));
    poll_pending(op.as_mut()).await;
    mock::wait_until(|| *sent.lock().unwrap() == b"GO").await;
    rx.push(b"part");
    disconnect(&m, "mock");
    let out = prompt(op).await.unwrap();
    assert_eq!(
        (out.reason, out.written, out.page.buffered),
        (ExpectReason::DeviceError, 2, 4)
    );
    assert_eq!(rx.take_all().0, b"part");
    assert_eq!(*sent.lock().unwrap(), b"GO");
}

#[tokio::test]
async fn disconnect_stops_queued_io_and_prevents_new_writes() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let guard = hold_queue(&m, "mock").await;
    let mut op = Box::pin(request(&m).write(b"NO"));
    poll_pending(op.as_mut()).await;
    disconnect(&m, "mock");
    assert_eq!(
        prompt(op).await.unwrap_err().code,
        ErrorCode::DeviceDisconnected
    );
    drop(guard);
    for err in [
        request(&m)
            .configure(Some(9600), None, None, None, None, None)
            .await
            .unwrap_err(),
        request(&m).write(b"NO").await.unwrap_err(),
        request(&m).exchange(b"NO", 0, 1, 0).await.unwrap_err(),
        request(&m)
            .expect(Some(b"NO"), b"OK", expect_options(0))
            .await
            .unwrap_err(),
    ] {
        assert_eq!((err.code, err.written), (ErrorCode::DeviceDisconnected, 0));
    }
    assert_eq!(m.available("mock").baudrate, Some(DEFAULT_BAUDRATE));
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn early_hangup_blocks_reply_before_last_bytes_are_published() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let status = request(&m).control.status;
    let mut waiting = Box::pin(request(&m).expect_send(b"READY", b"NO", expect_options(60_000)));
    poll_pending(waiting.as_mut()).await;
    status.begin_hangup();
    rx.push(b"READY");
    poll_pending(waiting.as_mut()).await;
    rx.push(b"tail");
    status.fail("final".into());
    let end = prompt(waiting).await.unwrap();
    assert_eq!(end.reason, ExpectReason::DeviceError);
    assert_eq!(end.page.buffered, 9);
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(
        request(&m).read(0, 1, 0).await.unwrap().page.data,
        b"READYtail"
    );
}

#[tokio::test]
async fn cancellation_and_clear_observe_delivery_commit_order() {
    let m = SerialManager::new();
    let (_, rx) = attach(&m, Behavior::Normal);
    rx.push(b"12345");
    let mut first = page(&m, 1).read(0, 1, 0).await.unwrap().page;
    rx.push(b"6");
    let delivery = m.registry.lock().unwrap().active["mock"]
        .state
        .delivery
        .clone();

    assert_eq!(m.available("mock").buffered_bytes, 5);
    let cancel = CancellationToken::new();
    let old = m.request("mock", cancel.clone()).unwrap();
    cancel.cancel();
    assert!(
        delivery
            .lock()
            .unwrap()
            .clear(&rx, || old.control.stopped())
            .is_none()
    );
    assert_eq!(old.clear().unwrap_err().code, ErrorCode::Cancelled);
    assert_eq!(request(&m).clear().unwrap(), 5);
    // 模拟 reply 刷新期间并发 clear，刷新后不能再次公布失效 ID。
    let mut state = delivery.lock().unwrap();
    state.refresh(&mut first, 0);
    assert!(first.snapshot.is_none());
    assert_eq!(first.buffered, 0);
    assert!(state.undelivered(&first).is_none());
}

#[tokio::test]
async fn zero_timeout_distinguishes_pending_hangup_tail_from_final_empty() {
    let m = SerialManager::new();
    let (_, rx) = attach(&m, Behavior::Normal);
    let status = request(&m).control.status;
    status.begin_hangup();
    let early = request(&m).read(0, 1, 0).await.unwrap();
    assert_eq!(early.reason, ReadReason::DeviceError);
    assert!(early.draining);
    assert!(early.page.data.is_empty());
    assert!(m.available("mock").draining);
    let mut later = Box::pin(request(&m).read(0, 1, 300_000));
    poll_pending(later.as_mut()).await;
    rx.push(b"END");
    status.fail("end".into());
    let tail = prompt(later).await.unwrap();
    assert!(!tail.draining);
    assert_eq!(tail.page.data, b"END");
    assert_eq!(tail.page.buffered, 0);
    let info = m.available("mock");
    assert!(!info.draining && !info.pending && info.read_error.is_some());
}

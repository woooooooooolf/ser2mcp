//! 排队顺序由首次轮询决定。显式控制许可、输入和取消，不依赖调度速度。
use super::*;
use crate::manager::mock::attach_named;
use tokio::time::timeout;

#[tokio::test]
async fn same_session_retains_fifo_when_polled_backwards_and_one_waiter_cancels() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let hold = hold_queue(&m, "mock").await;
    let cancel = CancellationToken::new();
    let mut first = Box::pin(request(&m).write(b"1"));
    let mut skip = Box::pin(m.request("mock", cancel.clone()).unwrap().write(b"X"));
    let mut reply = Box::pin(request(&m).expect_send(b"READY", b"2", expect_options(0)));
    let mut file =
        Box::pin(request(&m).send_chunks([Ok(vec![b'3']), Ok(vec![b'4'])].into_iter(), 2, 0, None));
    let mut last = Box::pin(request(&m).write(b"5"));
    poll_pending(first.as_mut()).await;
    poll_pending(skip.as_mut()).await;
    poll_pending(reply.as_mut()).await;
    poll_pending(file.as_mut()).await;
    poll_pending(last.as_mut()).await;
    cancel.cancel();
    assert_eq!(skip.await.unwrap_err().code, ErrorCode::Cancelled);
    rx.push(b"READYtail");
    drop(hold);
    let (last, file, reply, first) = timeout(Duration::from_secs(3), async {
        tokio::join!(biased; last, file, reply, first)
    })
    .await
    .expect("取消中间请求后，后继操作必须继续出队");
    assert_eq!(first.unwrap(), 1);
    assert!(reply.unwrap().matched);
    assert_eq!(file.unwrap().chunks, 2);
    assert_eq!(last.unwrap(), 1);
    assert_eq!(*sent.lock().unwrap(), b"12345");
    assert_eq!(rx.take_all().0, b"tail");
}

#[tokio::test]
async fn waiting_exchange_protects_its_response_while_other_port_changes_and_closes() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let (other, _) = attach_named(&m, "other", Behavior::Normal, 64);
    let mut exchange = Box::pin(request(&m).exchange(b"GO", 5000, 2, 300_000));
    poll_pending(exchange.as_mut()).await;
    mock::wait_until(|| *sent.lock().unwrap() == b"GO").await;
    let mut next = Box::pin(request(&m).write(b"NEXT"));
    let mut read = Box::pin(request(&m).read(0, 1, 0));
    poll_pending(next.as_mut()).await;
    poll_pending(read.as_mut()).await;
    timeout(Duration::from_secs(3), async {
        let other_op = || m.request("other", Default::default()).unwrap();
        other_op()
            .configure(Some(9600), None, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(m.available("other").baudrate, Some(9600));
        other_op().write(b"B").await.unwrap();
        m.close("other").await.unwrap();
    })
    .await
    .expect("B 的配置、写入和关闭应完全独立");
    assert_eq!(*other.lock().unwrap(), b"B");
    assert!(!m.available("other").open);
    assert_eq!(m.available("mock").baudrate, Some(DEFAULT_BAUDRATE));
    assert_eq!(*sent.lock().unwrap(), b"GO");
    rx.push(b"OK");
    poll_pending(read.as_mut()).await;
    poll_pending(next.as_mut()).await;
    let (written, result) = exchange.await.unwrap();
    assert_eq!(written, 2);
    assert_eq!(result.page.data, b"OK");
    next.await.unwrap();
    assert!(read.await.unwrap().page.data.is_empty());
    assert_eq!(*sent.lock().unwrap(), b"GONEXT");
}

#[tokio::test]
async fn delayed_status_sampling_never_holds_the_registry_or_a_driver() {
    let m = Arc::new(SerialManager::new());
    attach(&m, Behavior::Normal);
    let (other, _) = attach_named(&m, "other", Behavior::Normal, 64);
    let (delivery, port) = {
        let ports = m.registry.lock().unwrap();
        let active = &ports.active["mock"];
        (active.state.delivery.clone(), Arc::downgrade(&active.port))
    };
    // 用独立线程占住交付锁，模拟 A 正在扫描较长的上行缓冲。
    let (release, wait) = std::sync::mpsc::channel();
    let (started, ready) = tokio::sync::oneshot::channel();
    let held = delivery.clone();
    let holder = std::thread::spawn(move || {
        let _lock = held.lock().unwrap();
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    ready.await.unwrap();
    let before = Arc::strong_count(&delivery);
    let observer = m.clone();
    let status = tokio::spawn(async move { observer.available_async("mock").await.unwrap() });
    timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&delivery) == before || m.registry.try_lock().is_err() {
            tokio::task::yield_now().await;
        }
        m.request("other", Default::default())
            .unwrap()
            .write(b"B")
            .await
            .unwrap();
        m.close("other").await.unwrap();
        m.close("mock").await.unwrap();
        assert!(port.upgrade().is_none());
    })
    .await
    .expect("采样 A 的状态不得影响端口表、B 或驱动回收");
    release.send(()).unwrap();
    holder.join().unwrap();
    let old = status.await.unwrap();
    assert_eq!(old.port.as_deref(), Some("mock"));
    assert_eq!(*other.lock().unwrap(), b"B");
    assert!(!m.available("mock").open);
}

#[tokio::test]
async fn close_claim_blocks_consumption_and_reply_before_waking_waiters() {
    let m = SerialManager::new();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let mut pending = Box::pin(request(&m).expect_send(b"READY", b"NO", expect_options(300_000)));
    poll_pending(pending.as_mut()).await;
    let before = request(&m);
    // 精确停在 close 已经发布计数，尚未在表外通知旧令牌的窗口。
    let session = m.registry.lock().unwrap().active["mock"].session.clone();
    session.closing.store(1, Ordering::SeqCst);
    rx.push(b"READY");
    assert!(before.control.stopped());
    assert_eq!(
        before.ensure_writable().unwrap_err().code,
        ErrorCode::PortClosing
    );
    let outcome = timeout(Duration::from_secs(2), pending)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        (outcome.code, outcome.consumed_bytes, outcome.written),
        (ErrorCode::PortClosing, 0, 0)
    );
    assert_eq!(rx.take_all().0, b"READY");
    assert!(sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disconnect_at_either_end_of_file_preparation_preserves_previous_progress() {
    use crate::sendfile::{ChunkIter, SendMode};
    for before_open in [true, false] {
        let m = SerialManager::new();
        let (sent, _) = attach(&m, Behavior::Normal);
        request(&m)
            .send_chunks(std::iter::once(Ok(b"OLD".to_vec())), 3, 0, None)
            .await
            .unwrap();
        let op = request(&m);
        if before_open {
            mock::disconnect(&m, "mock");
        }
        let prepare = async {
            assert!(!before_open, "设备已经离线，不能再启动文件准备");
            let source = std::fs::File::open("Cargo.toml").unwrap();
            let len = source.metadata().unwrap().len();
            mock::disconnect(&m, "mock");
            Ok(ChunkIter::new(source, SendMode::Text, 64, len))
        };
        let err = op.send_prepared(prepare, 0, None).await.unwrap_err();
        assert_eq!((err.code, err.written), (ErrorCode::DeviceDisconnected, 0));
        let progress = m.available("mock").send;
        assert_eq!(progress.last_reason.as_deref(), Some("completed"));
        assert_eq!((progress.sent_bytes, progress.chunks), (3, 1));
        assert_eq!(*sent.lock().unwrap(), b"OLD");
    }
}

#[tokio::test]
async fn cancelling_active_file_does_not_cancel_the_next_file_in_the_same_queue() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let mut first =
        Box::pin(request(&m).send_chunks([Ok(vec![1]), Ok(vec![2])].into_iter(), 2, 30_000, None));
    let mut next = Box::pin(request(&m).send_chunks([Ok(vec![3, 4])].into_iter(), 2, 0, None));
    timeout(Duration::from_secs(3), async {
        tokio::select! {
            result = &mut first => panic!("首个发送提前结束 {result:?}"),
            _ = async {
                while m.available("mock").send.chunks == 0 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        poll_pending(next.as_mut()).await;
        let cancelled = m.cancel_send("mock").unwrap();
        assert!(cancelled.active);
        assert_eq!(cancelled.sent_bytes, 1);
        let (one, two) = tokio::join!(first, next);
        assert_eq!(one.unwrap().reason, "cancelled");
        assert_eq!(two.unwrap().reason, "completed");
    })
    .await
    .expect("取消应只作用于活动传输，排队的文件应继续");
    let final_state = m.available("mock").send;
    assert_eq!((final_state.sent_bytes, final_state.chunks), (2, 1));
    assert_eq!(final_state.last_reason.as_deref(), Some("completed"));
    assert_eq!(*sent.lock().unwrap(), [1, 3, 4]);
}

#[tokio::test]
async fn abandoned_clear_cannot_discard_bytes_after_the_delivery_lock_is_released() {
    let m = Arc::new(SerialManager::new());
    let (_, rx) = attach(&m, Behavior::Normal);
    rx.push(b"KEEP");
    let delivery = m.state("mock").unwrap().delivery;
    let (release, wait) = std::sync::mpsc::channel();
    let (started, ready) = tokio::sync::oneshot::channel();
    let held = delivery.clone();
    let holder = std::thread::spawn(move || {
        let _lock = held.lock().unwrap();
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    ready.await.unwrap();
    let baseline = Arc::strong_count(&delivery);
    let owner = m.clone();
    let clear = tokio::spawn(async move { request(&owner).clear_async().await });
    mock::wait_until(|| Arc::strong_count(&delivery) > baseline).await;
    clear.abort();
    assert!(clear.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    holder.join().unwrap();
    mock::wait_until(|| Arc::strong_count(&delivery) == baseline - 1).await;
    assert_eq!(rx.take_all().0, b"KEEP");
}

use super::*;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behavior {
    Normal,
    Error,
    ShortThenError,
    WriteZero,
    FlushError,
    Append,
    ClearThenAppend,
}

struct FakePort {
    trigger: AtomicBool,
    sent: Arc<Mutex<Vec<u8>>>,
    behavior: Behavior,
    buf: Arc<RingBuf>,
}

impl io::Read for FakePort {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
}

impl io::Write for FakePort {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut sent = self.sent.lock().unwrap();
        let n = match self.behavior {
            Behavior::ShortThenError if !sent.is_empty() => {
                return Err(io::Error::other("simulated timeout"));
            }
            Behavior::ShortThenError => 2.min(data.len()),
            Behavior::Error => return Err(io::Error::other("simulated write failure")),
            Behavior::WriteZero => 0,
            _ => data.len(),
        };
        sent.extend_from_slice(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.behavior == Behavior::FlushError {
            Err(io::Error::other("simulated flush failure"))
        } else {
            Ok(())
        }
    }
}

impl SerialPort for FakePort {
    fn name(&self) -> Option<String> {
        Some("mock".to_string())
    }

    fn bytes_to_read(&self) -> serialport::Result<u32> {
        if self.trigger.swap(false, Ordering::SeqCst) {
            if self.behavior == Behavior::ClearThenAppend {
                self.buf.clear();
            }
            self.buf.push(b"NEW");
        }
        Ok(0)
    }

    fn baud_rate(&self) -> serialport::Result<u32> {
        unreachable!()
    }

    fn data_bits(&self) -> serialport::Result<DataBits> {
        unreachable!()
    }

    fn flow_control(&self) -> serialport::Result<FlowControl> {
        unreachable!()
    }

    fn parity(&self) -> serialport::Result<Parity> {
        unreachable!()
    }

    fn stop_bits(&self) -> serialport::Result<StopBits> {
        unreachable!()
    }

    fn timeout(&self) -> Duration {
        unreachable!()
    }

    fn set_baud_rate(&mut self, _: u32) -> serialport::Result<()> {
        Ok(())
    }

    fn set_data_bits(&mut self, _: DataBits) -> serialport::Result<()> {
        Err(serialport::Error::new(
            serialport::ErrorKind::InvalidInput,
            "mock rejected data_bits",
        ))
    }

    fn set_flow_control(&mut self, _: FlowControl) -> serialport::Result<()> {
        unreachable!()
    }

    fn set_parity(&mut self, _: Parity) -> serialport::Result<()> {
        unreachable!()
    }

    fn set_stop_bits(&mut self, _: StopBits) -> serialport::Result<()> {
        unreachable!()
    }

    fn set_timeout(&mut self, _: Duration) -> serialport::Result<()> {
        unreachable!()
    }

    fn write_request_to_send(&mut self, _: bool) -> serialport::Result<()> {
        unreachable!()
    }

    fn write_data_terminal_ready(&mut self, _: bool) -> serialport::Result<()> {
        unreachable!()
    }

    fn read_clear_to_send(&mut self) -> serialport::Result<bool> {
        unreachable!()
    }

    fn read_data_set_ready(&mut self) -> serialport::Result<bool> {
        unreachable!()
    }

    fn read_ring_indicator(&mut self) -> serialport::Result<bool> {
        unreachable!()
    }

    fn read_carrier_detect(&mut self) -> serialport::Result<bool> {
        unreachable!()
    }

    fn bytes_to_write(&self) -> serialport::Result<u32> {
        unreachable!()
    }

    fn clear(&self, _: serialport::ClearBuffer) -> serialport::Result<()> {
        unreachable!()
    }

    fn try_clone(&self) -> serialport::Result<Box<dyn SerialPort>> {
        unreachable!()
    }

    fn set_break(&self) -> serialport::Result<()> {
        unreachable!()
    }

    fn clear_break(&self) -> serialport::Result<()> {
        unreachable!()
    }
}

fn attach(m: &SerialManager, behavior: Behavior) -> (Arc<Mutex<Vec<u8>>>, Arc<RingBuf>) {
    let buf = RingBuf::new(128);
    let sent = Arc::new(Mutex::new(vec![]));
    let fp = FakePort {
        trigger: AtomicBool::new(matches!(
            behavior,
            Behavior::Append | Behavior::ClearThenAppend
        )),
        behavior,
        buf: buf.clone(),
        sent: sent.clone(),
    };
    m.ports.lock().unwrap().insert(
        "mock".into(),
        ActivePort {
            port: Arc::new(Mutex::new(Box::new(fp))),
            config: PortConfig::default(),
            port_name: "mock".into(),
            buffer: buf.clone(),
            _reader: None,
            read_error: Arc::new(Mutex::new(None)),
            last_overflow: Arc::new(Mutex::new(0)),
            send: Arc::new(SendState::new()),
            closing: Arc::new(AtomicUsize::new(0)),
        },
    );
    (sent, buf)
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
    let lock = m.io_lock.lock().await;
    let mut write = Box::pin(m.write("mock", b"OLD"));
    let mut configure = Box::pin(m.configure("mock", Some(9600), None, None, None, None, None));
    let mut send = Box::pin(m.send_file("mock", std::iter::once(Ok(vec![42])), 1, 0, None, None));
    let mut read = Box::pin(m.read("mock", 1, 1, 0));
    let mut exchange = Box::pin(m.exchange("mock", b"X", 1, 1, 0));
    let mut expect = Box::pin(m.expect_send("mock", b"X", b"Y", expect_options(0)));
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
    assert!(write.await.is_err());
    assert!(configure.await.is_err());
    assert!(send.await.is_err());
    assert!(read.await.is_err());
    assert!(exchange.await.is_err());
    assert!(expect.await.is_err());
    assert_eq!(buffer.stats().0, 1);
    assert_eq!(m.available("mock").baudrate, Some(DEFAULT_BAUDRATE));
    assert!(old.lock().unwrap().is_empty());
    assert!(new.lock().unwrap().is_empty());
}

#[tokio::test]
async fn concurrent_closes_do_not_remove_a_new_session() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let lock = m.io_lock.lock().await;
    let mut first = Box::pin(m.close("mock"));
    let mut second = Box::pin(m.close("mock"));
    poll_pending(first.as_mut()).await;
    poll_pending(second.as_mut()).await;
    drop(lock);
    first.await.unwrap();
    let (new, _) = attach(&m, Behavior::Normal);
    assert!(second.await.is_err());
    m.write("mock", b"ok").await.unwrap();
    assert_eq!(*new.lock().unwrap(), b"ok");
}

#[tokio::test]
async fn dropping_a_close_releases_its_claim() {
    let m = SerialManager::new();
    attach(&m, Behavior::Normal);
    let lock = m.io_lock.lock().await;
    let mut closing = Box::pin(m.close("mock"));
    poll_pending(closing.as_mut()).await;
    drop(closing);
    drop(lock);
    assert_eq!(m.write("mock", b"ok").await.unwrap(), 2);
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
        let err = m
            .send_file(
                "mock",
                std::iter::once(Ok(b"abcd".to_vec())),
                4,
                0,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(err.contains(&format!("{accepted} 字节")), "{err}");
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
    let mut tx = Box::pin(m.send_file(
        "mock",
        std::iter::once(Ok(b"abc".to_vec())),
        3,
        2000,
        None,
        None,
    ));
    poll_pending(tx.as_mut()).await;
    assert!(m.available("mock").send.active);
    drop(tx);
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
    let mut tx = Box::pin(m.send_file("mock", (0..32).map(|_| Ok(vec![1])), 32, 0, None, None));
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
    let err = m
        .expect_send("mock", b"READY", b"Y", expect_options(0))
        .await
        .unwrap_err();
    assert!(err.contains("已消费 5 字节"), "{err}");
    assert_eq!(b.take_all().0, b"_tail");
}

#[tokio::test]
async fn late_pattern_cannot_consume_or_reply() {
    let m = SerialManager::new();
    let (sent, b) = attach(&m, Behavior::Normal);
    let mut wait = Box::pin(m.expect_send("mock", b"READY", b"Y", expect_options(5)));
    poll_pending(wait.as_mut()).await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    b.push(b"READY");
    let out = wait.await.unwrap();
    assert_eq!(out.reason, ExpectReason::Timeout);
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(b.stats().0, 5);
    let out = m
        .expect_send("mock", b"READY", b"Y", expect_options(0))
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
        let out = m.read("mock", 0, 64, 500).await.unwrap();
        assert_eq!(out.reason, ReadReason::Idle);
        assert!(out.new_data_observed);
        assert_eq!(
            out.data,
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
    let e = m
        .configure(
            "mock",
            Some(9600),
            Some(DataBits::Seven),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(e.contains("uart_available"));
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
async fn close_rejects_new_io_before_waiting_for_the_global_lock() {
    let manager = SerialManager::new();
    let (sent, _) = attach(&manager, Behavior::Normal);
    let lock = manager.io_lock.lock().await;
    let mut first = Box::pin(manager.close("mock"));
    let mut second = Box::pin(manager.close("mock"));
    poll_pending(first.as_mut()).await;
    poll_pending(second.as_mut()).await;
    drop(first);
    // 另一份关闭请求仍有效，普通写入和关闭不存在的端口都应立即失败。
    let error = tokio::time::timeout(Duration::from_secs(1), manager.write("mock", b"OLD"))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.contains("正在关闭"));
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
    let error = manager
        .send_file("mock", chunks, 4, 0, None, None)
        .await
        .unwrap_err();
    assert!(error.contains("累计驱动已接受 2 字节，完成 1 片"));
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
    let miss = manager.expect("mock", None, b"Z", options).await.unwrap();
    let hit = manager.expect("mock", None, b"A", options).await.unwrap();
    assert_eq!((miss.matched, miss.overflow_delta), (false, 1));
    assert_eq!((hit.matched, hit.overflow_delta), (true, 0));
    let read = manager.read("mock", 500, 4, 0).await.unwrap();
    assert_eq!(read.reason, ReadReason::MaxBytes);
    assert_eq!(read.data.len(), 128);
    assert_eq!(read.overflow_delta, 1);
    assert!(!read.new_data_observed);
    assert_eq!(
        manager.read("mock", 0, 4, 0).await.unwrap().overflow_delta,
        0
    );
}

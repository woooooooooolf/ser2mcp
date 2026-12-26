use super::*;
use std::cell::Cell;
use std::io;
use std::sync::mpsc;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockAt {
    Flush,
    Query,
    SetBaud,
    ShortWrite,
    Retire,
}

pub(crate) struct BlockedPort {
    pub sent: Arc<Mutex<Vec<u8>>>,
    pub rx: Arc<RingBuf>,
    pub entered: oneshot::Receiver<()>,
    pub release: mpsc::Sender<()>,
}

struct DriverGate {
    point: BlockAt,
    entered: Cell<Option<oneshot::Sender<()>>>,
    release: mpsc::Receiver<()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Behavior {
    Normal,
    Error,
    ShortThenError,
    ShortThenErrorAndDisconnect,
    ShortEveryWrite,
    ShortThenDisconnect,
    QueryError,
    WriteZero,
    FlushError,
    Append,
    ClearThenAppend,
    DiscardError,
}

struct FakePort {
    name: String,
    gate: Option<DriverGate>,
    trigger: AtomicBool,
    sent: Arc<Mutex<Vec<u8>>>,
    behavior: Behavior,
    buf: Arc<RingBuf>,
    status: ReaderStatus,
    interrupt_after_first_chunk: Option<CancellationToken>,
}

impl FakePort {
    // 模拟一次同步驱动调用。即使 Tokio 的唯一工作线程被意外卡死，OS 超时也会释放它。
    fn pause(&self, point: BlockAt) -> bool {
        let Some(gate) = self.gate.as_ref().filter(|gate| gate.point == point) else {
            return false;
        };
        let Some(entered) = gate.entered.take() else {
            return false;
        };
        if entered.send(()).is_ok() {
            assert_ne!(
                gate.release.recv_timeout(Duration::from_secs(8)),
                Err(mpsc::RecvTimeoutError::Timeout),
                "驱动门闩未释放，运行时可能被阻塞"
            );
        }
        true
    }
}

impl Drop for FakePort {
    fn drop(&mut self) {
        self.pause(BlockAt::Retire);
    }
}

impl io::Read for FakePort {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        unreachable!()
    }
}

impl io::Write for FakePort {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let short = self.pause(BlockAt::ShortWrite);
        let mut sent = self.sent.lock().unwrap();
        if !sent.is_empty()
            && let Some(signal) = &self.interrupt_after_first_chunk
        {
            self.status.fail("mock disconnected".into());
            signal.cancel();
            let n = data.len().min(2);
            sent.extend_from_slice(&data[..n]);
            return Ok(n);
        }
        let n = match self.behavior {
            _ if short => 2.min(data.len()),
            Behavior::ShortThenErrorAndDisconnect if !sent.is_empty() => {
                self.status.fail("mock disconnected during write".into());
                return Err(io::Error::other("simulated write failure"));
            }
            Behavior::ShortThenError if !sent.is_empty() => {
                return Err(io::Error::other("simulated timeout"));
            }
            Behavior::ShortThenError | Behavior::ShortThenErrorAndDisconnect => 2.min(data.len()),
            Behavior::ShortEveryWrite => 8.min(data.len()),
            Behavior::ShortThenDisconnect => {
                self.status.fail("mock disconnected".into());
                2.min(data.len())
            }
            Behavior::Error => return Err(io::Error::other("simulated write failure")),
            Behavior::WriteZero => 0,
            _ => data.len(),
        };
        sent.extend_from_slice(&data[..n]);
        if self.behavior == Behavior::QueryError {
            self.buf.push(b"OK");
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pause(BlockAt::Flush);
        if self.behavior == Behavior::FlushError {
            Err(io::Error::other("simulated flush failure"))
        } else {
            Ok(())
        }
    }
}

impl Driver for FakePort {}

impl SerialPort for FakePort {
    fn name(&self) -> Option<String> {
        Some(self.name.clone())
    }

    fn bytes_to_read(&self) -> serialport::Result<u32> {
        self.pause(BlockAt::Query);
        if self.behavior == Behavior::QueryError {
            return Err(serialport::Error::new(
                serialport::ErrorKind::NoDevice,
                "mock disconnected",
            ));
        }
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
        self.pause(BlockAt::SetBaud);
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
        if self.behavior == Behavior::DiscardError {
            Err(serialport::Error::new(
                serialport::ErrorKind::InvalidInput,
                "mock discard failed",
            ))
        } else {
            Ok(())
        }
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

pub(crate) fn attach(m: &SerialManager, behavior: Behavior) -> (Arc<Mutex<Vec<u8>>>, Arc<RingBuf>) {
    attach_with_capacity(m, behavior, 128)
}

pub(crate) fn attach_with_capacity(
    m: &SerialManager,
    behavior: Behavior,
    capacity: usize,
) -> (Arc<Mutex<Vec<u8>>>, Arc<RingBuf>) {
    attach_named(m, "mock", behavior, capacity)
}

pub(crate) fn attach_named(
    m: &SerialManager,
    name: &str,
    behavior: Behavior,
    capacity: usize,
) -> (Arc<Mutex<Vec<u8>>>, Arc<RingBuf>) {
    attach_inner(
        m,
        name,
        behavior,
        capacity,
        CancellationToken::new(),
        None,
        None,
    )
}

// 第一片正常，第二片返回短写时，同步发布读错并触发客户端令牌或关闭令牌。
pub(crate) fn attach_with_interruption(
    m: &SerialManager,
    client: Option<CancellationToken>,
) -> (Arc<Mutex<Vec<u8>>>, Arc<RingBuf>) {
    let interrupt = CancellationToken::new();
    let signal = client.unwrap_or_else(|| interrupt.clone());
    attach_inner(
        m,
        "mock",
        Behavior::Normal,
        128,
        interrupt,
        Some(signal),
        None,
    )
}

pub(crate) fn attach_blocked(m: &SerialManager, point: BlockAt, behavior: Behavior) -> BlockedPort {
    let (ready, entered) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    let gate = DriverGate {
        point,
        entered: Cell::new(Some(ready)),
        release: wait,
    };
    let (sent, rx) = attach_inner(
        m,
        "mock",
        behavior,
        128,
        CancellationToken::new(),
        None,
        Some(gate),
    );
    BlockedPort {
        sent,
        rx,
        entered,
        release,
    }
}

fn attach_inner(
    m: &SerialManager,
    name: &str,
    behavior: Behavior,
    capacity: usize,
    interrupt: CancellationToken,
    interrupt_after_first_chunk: Option<CancellationToken>,
    gate: Option<DriverGate>,
) -> (Arc<Mutex<Vec<u8>>>, Arc<RingBuf>) {
    let buf = RingBuf::new(capacity);
    let sent = Arc::new(Mutex::new(vec![]));
    let status = ReaderStatus::default();
    let fp = FakePort {
        gate,
        interrupt_after_first_chunk,
        name: name.into(),
        status: status.clone(),
        trigger: AtomicBool::new(matches!(
            behavior,
            Behavior::Append | Behavior::ClearThenAppend
        )),
        behavior,
        buf: buf.clone(),
        sent: sent.clone(),
    };
    let state = PortState {
        discard: session::discard_input(&fp, true),
        config: Arc::new(Mutex::new(PortConfig {
            buffer_size: capacity,
            ..PortConfig::default()
        })),
        port_name: name.into(),
        buffer: buf.clone(),
        read_error: status,
        delivery: Default::default(),
        send: Arc::new(SendState::new()),
    };
    m.registry.lock().unwrap().active.insert(
        name.into(),
        ActivePort {
            port: Arc::new(Mutex::new(Box::new(fp))),
            _reader: None,
            state,
            session: Default::default(),
            interrupt,
        },
    );
    (sent, buf)
}

pub(crate) fn disconnect(m: &SerialManager, name: &str) {
    let status = m.registry.lock().unwrap().active[name]
        .state
        .read_error
        .clone();
    status.fail("mock disconnected".into());
}

// 仅供内存 MCP 测试确认请求已绑定，避免靠 sleep 猜测调度。
pub(crate) async fn wait_for_requests(m: &SerialManager, number: usize) {
    loop {
        let count = Arc::strong_count(&m.registry.lock().unwrap().active["mock"].session);
        if count == number + 1 {
            return;
        }
        tokio::task::yield_now().await;
    }
}

// 首次挂起只能证明任务已提交。暂停外层 Future，等待阻塞线程真正完成约定的工作。
pub(super) async fn wait_until(mut observed: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !observed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("驱动未到达预期的同步点");
}

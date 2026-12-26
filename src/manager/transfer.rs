//! 文件发送的共享状态、取消检查点及写入进度。
use super::*;
use crate::sendfile::ChunkIter;

/// 发送会话的共享状态：进度快照 + 取消标志 + 完成通知（供 `uart_close` 中断）。
/// 每个活动端口一个；随端口生命周期存在，`uart_open` 时新建。
pub(super) struct SendState {
    progress: Mutex<SendProgress>,
    cancel: AtomicBool,
    done: tokio::sync::Notify,
}

impl SendState {
    pub(super) fn new() -> Self {
        Self {
            progress: Mutex::new(SendProgress::default()),
            cancel: AtomicBool::new(false),
            done: tokio::sync::Notify::new(),
        }
    }

    pub(super) fn snapshot(&self) -> SendProgress {
        self.progress.lock().unwrap().clone()
    }

    pub(super) fn is_active(&self) -> bool {
        self.progress.lock().unwrap().active
    }

    /// 请求中止当前发送（发送循环在下一个检查点退出）。幂等。
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 发送循环进入：重置取消标志（上一会话的 cancel 不影响新会话）并标记进行中。
    pub(super) fn begin(&self, total_bytes: u64) {
        self.cancel.store(false, Ordering::SeqCst);
        let mut p = self.progress.lock().unwrap();
        p.active = true;
        p.last_reason = None;
        p.sent_bytes = 0;
        p.total_bytes = total_bytes;
        p.chunks = 0;
    }

    /// 发送循环退出：记录结束原因并唤醒所有等待者（并发 `uart_close` 中断路径）。
    pub(super) fn finish(&self, reason: &str, sent_bytes: u64, chunks: u64) {
        {
            let mut p = self.progress.lock().unwrap();
            p.active = false;
            p.last_reason = Some(reason.to_string());
            p.sent_bytes = sent_bytes;
            p.chunks = chunks;
        }
        self.done.notify_waiters();
    }

    fn update(&self, sent_bytes: u64, chunks: u64) {
        let mut p = self.progress.lock().unwrap();
        p.sent_bytes = sent_bytes;
        p.chunks = chunks;
    }

    /// 等待当前发送退出。先注册通知再检查状态，避免 `finish()` 恰好发生在状态检查
    /// 与等待注册之间时丢失唤醒；`notify_waiters` 同时支持多个并发 close 等待者。
    pub(super) async fn wait_done(&self) {
        loop {
            let notified = self.done.notified();
            if !self.is_active() {
                return;
            }
            notified.await;
        }
    }
}

/// 发送已经开始但任务被取消时，Drop 仍会唤醒并发关闭请求。
struct Transfer {
    state: Arc<SendState>,
    accepted_bytes: u64,
    completed_chunks: u64,
    reason: Option<EndReason>,
    status: ReaderStatus,
}

#[derive(Clone, Copy)]
enum EndReason {
    Completed,
    Cancelled,
    DurationLimit,
    DeviceError,
    Error,
}

impl EndReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::DurationLimit => "duration_limit",
            Self::DeviceError => "device_error",
            Self::Error => "error",
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        // 等待方被丢弃时也要结算在途操作。尚无明确终态时，断线优先于取消。
        if self.reason.is_none() {
            let reason = if self.status.is_failed() {
                EndReason::DeviceError
            } else {
                EndReason::Cancelled
            };
            self.finish(reason);
        }
    }
}

impl Transfer {
    fn start(port: &PortState, total: u64) -> Self {
        port.send.begin(total);
        Self {
            state: port.send.clone(),
            status: port.read_error.clone(),
            accepted_bytes: 0,
            completed_chunks: 0,
            reason: None,
        }
    }

    fn finish(&mut self, reason: EndReason) {
        if self.reason.is_none() {
            self.reason = Some(reason);
            self.state
                .finish(reason.as_str(), self.accepted_bytes, self.completed_chunks);
        }
    }

    fn fail(&mut self, mut error: IoError) -> IoError {
        self.finish(EndReason::Error);
        error.message = format!(
            "{}（累计驱动已接受 {} 字节，完成 {} 片）",
            error.message, self.accepted_bytes, self.completed_chunks
        );
        error.written = self.accepted_bytes;
        error.chunks = Some(self.completed_chunks);
        error
    }

    fn cancelled(&self, request: &RequestControl) -> bool {
        self.state.is_cancelled() || request.stopped()
    }

    fn stop_reason(&self, request: &RequestControl) -> Option<EndReason> {
        if request.status.is_failed() {
            Some(EndReason::DeviceError)
        } else if self.cancelled(request) {
            Some(EndReason::Cancelled)
        } else {
            None
        }
    }

    async fn wait_gap(
        &self,
        gap: Duration,
        timing: WriteBudget,
        request: &RequestControl,
    ) -> Option<EndReason> {
        if gap.is_zero() {
            // 同步读文件和驱动写入之间提供调度点，单工作线程也能处理查询和取消。
            tokio::task::yield_now().await;
            return None;
        }
        let gap_start = Instant::now();
        loop {
            if let Some(reason) = self.stop_reason(request) {
                return Some(reason);
            }
            let budget = timing.remaining();
            if budget.is_zero() {
                return Some(EndReason::DurationLimit);
            }
            let wait = gap
                .saturating_sub(gap_start.elapsed())
                .min(POLL_INTERVAL)
                .min(budget);
            if wait.is_zero() {
                return None;
            }
            if request.wait(tokio::time::sleep(wait)).await.is_err() {
                return self.stop_reason(request);
            }
        }
    }
}

/// 文件传输把大的逻辑片切成较小的驱动调用。按当前帧格式控制每次提交的
/// 估算线时长，驱动、流控和系统调度仍可能延长一次调用。内部小段不计入 chunks。
#[derive(Clone, Copy)]
struct WriteBudget {
    started: Instant,
    limit: Duration,
    baudrate: u32,
    frame_bits: u32,
}

impl WriteBudget {
    const QUANTUM: Duration = Duration::from_millis(25);

    fn new(started: Instant, limit: Duration, config: &PortConfig) -> Self {
        let frame_bits = 1
            + u32::from(data_bits_to_u8(config.data_bits))
            + u32::from(config.parity != Parity::None)
            + u32::from(stop_bits_to_u8(config.stop_bits));
        Self {
            started,
            limit,
            baudrate: config.baudrate,
            frame_bits,
        }
    }

    fn remaining(self) -> Duration {
        self.limit.saturating_sub(self.started.elapsed())
    }

    fn allowance(self, elapsed: Duration) -> Option<usize> {
        let remaining = self.limit.saturating_sub(elapsed);
        if remaining.is_zero() {
            return None;
        }
        let bits = remaining.min(Self::QUANTUM).as_nanos() * u128::from(self.baudrate);
        // 一个字节不可再分。实际超时粒度不会小于一次系统调用。
        Some((bits / (1_000_000_000 * u128::from(self.frame_bits))).max(1) as usize)
    }

    fn next_write(self) -> Option<usize> {
        self.allowance(self.started.elapsed())
    }
}

/// 读取一个非空输出片。刷新后单独确认末片，避免为判断 EOF 提前读取下一片。
trait Output: Send + 'static {
    fn next_chunk(&mut self) -> Option<Result<Vec<u8>, IoError>>;
    fn confirm_end(&mut self, accepted: u64) -> Result<bool, IoError>;
}

impl Output for ChunkIter {
    fn next_chunk(&mut self) -> Option<Result<Vec<u8>, IoError>> {
        self.next()
    }

    fn confirm_end(&mut self, _: u64) -> Result<bool, IoError> {
        self.confirm_final_output()
    }
}

// 用于注入短读、慢读和断线的原始字节流。真实文件由 ChunkIter 确认最后的编码片。
#[cfg(test)]
impl<I: Iterator<Item = Result<Vec<u8>, IoError>> + Send + 'static> Output for (I, u64) {
    fn next_chunk(&mut self) -> Option<Result<Vec<u8>, IoError>> {
        self.0.next()
    }
    fn confirm_end(&mut self, accepted: u64) -> Result<bool, IoError> {
        Ok(accepted == self.1)
    }
}

struct SendJob<I> {
    transfer: Transfer,
    port: PortHandle,
    buffer: Arc<RingBuf>,
    chunks: I,
}

impl<I: Output> SendJob<I> {
    fn step(
        &mut self,
        control: &RequestControl,
        budget: WriteBudget,
    ) -> Result<Option<EndReason>, IoError> {
        let tx = &mut self.transfer;
        if let Some(reason) = tx.stop_reason(control) {
            return Ok(Some(reason));
        }
        if budget.remaining().is_zero() {
            return Ok(Some(EndReason::DurationLimit));
        }
        let chunk = self.chunks.next_chunk();
        // 读取慢文件或检查 EOF 期间也可能断开，不能发送这一片或误报完成。
        if let Some(reason) = tx.stop_reason(control) {
            return Ok(Some(reason));
        }
        let Some(chunk) = chunk else {
            return Ok(Some(EndReason::Completed));
        };
        let chunk = chunk.map_err(|error| tx.fail(error))?;
        if let Some(reason) = tx.write_chunk(&self.port, &chunk, control, budget)? {
            return Ok(Some(reason));
        }

        // 文件长度或结尾错误不能被迟到的时限、取消掩盖。确认末片后不再进入片间等待。
        let final_output = self
            .chunks
            .confirm_end(tx.accepted_bytes)
            .map_err(|e| tx.fail(e))?;
        if control.status.is_failed() {
            Ok(Some(EndReason::DeviceError))
        } else if final_output {
            Ok(Some(EndReason::Completed))
        } else {
            Ok(None)
        }
    }
}

impl Transfer {
    fn write_chunk(
        &mut self,
        port: &PortHandle,
        mut data: &[u8],
        control: &RequestControl,
        budget: WriteBudget,
    ) -> Result<Option<EndReason>, IoError> {
        let mut port = port.lock().unwrap();
        // 每个驱动小段有独立的剩余额度。短写可以减少、不能补满这份额度。
        // 无显式时限时也切段，以便取消、关闭、断线能在超大分片内生效。
        let mut left = 0;
        while !data.is_empty() {
            if let Some(reason) = self.stop_reason(control) {
                return Ok(Some(reason));
            }
            let Some(allowance) = budget.next_write() else {
                return Ok(Some(EndReason::DurationLimit));
            };
            left = if left == 0 { data.len() } else { left }.min(allowance);
            let n = write_some(port.as_mut(), &data[..left]).map_err(|e| self.fail(e))?;
            left -= n;
            self.accepted_bytes += n as u64;
            data = &data[n..];
            self.state
                .update(self.accepted_bytes, self.completed_chunks);
            if left == 0 {
                flush_driver(port.as_mut()).map_err(|e| self.fail(e))?;
            }
        }
        self.completed_chunks += 1;
        self.state
            .update(self.accepted_bytes, self.completed_chunks);
        Ok(None)
    }
}

impl PortRequest<'_> {
    /// 按打开时的原始长度发送文件。发送开始后，在片间和片内每次驱动写入前检查取消和时限。
    /// 读取或写入失败保留驱动已接受量与已成功刷新的片数。
    pub async fn send_file(
        self,
        chunks: ChunkIter,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        let guard = self.reserve().await?;
        let total = chunks.raw_bytes();
        self.send_locked(guard, chunks, total, gap_ms, max_duration_ms)
            .await
    }

    #[cfg(test)]
    pub(super) async fn send_chunks(
        self,
        chunks: impl Iterator<Item = Result<Vec<u8>, IoError>> + Send + 'static,
        total_bytes: u64,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        let guard = self.reserve().await?;
        self.send_locked(
            guard,
            (chunks, total_bytes),
            total_bytes,
            gap_ms,
            max_duration_ms,
        )
        .await
    }

    /// 先排本连接的队，再打开文件。准备期间没有设备句柄，也不会提前重置进度。
    pub(crate) async fn send_prepared(
        self,
        prepare: impl Future<Output = Result<ChunkIter, IoError>>,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        let guard = self.reserve().await?;
        self.with_active(|_| ())?;
        self.ensure_writable()?;
        let chunks = self.control.wait_connected(prepare).await??;
        // 准备完成和断线可能同时就绪。已知离线时保留上一笔传输的进度。
        self.ensure_writable()?;
        let total = chunks.raw_bytes();
        self.send_locked(guard, chunks, total, gap_ms, max_duration_ms)
            .await
    }

    async fn send_locked(
        self,
        guard: tokio::sync::OwnedMutexGuard<()>,
        chunks: impl Output,
        total_bytes: u64,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        // 本连接的队列许可保证配置不会在传输中改变，复制配置时不持有注册表锁。
        let config = self.with_active(|active| active.state.config.clone())?;
        let config = config.lock().unwrap().clone();
        // 在端口表内复核关闭与身份，同时发布 active，防止 close 漏掉刚启动的传输。
        let mut op = self.start(guard, |active| SendJob {
            transfer: Transfer::start(&active.state, total_bytes),
            port: active.port.clone(),
            buffer: active.state.buffer.clone(),
            chunks,
        })?;
        let overflow_before = op.state.buffer.stats().1;
        let started = Instant::now();
        let limit = max_duration_ms
            .map(Duration::from_millis)
            .unwrap_or(Duration::MAX);
        let budget = WriteBudget::new(started, limit, &config);
        let gap = Duration::from_millis(gap_ms);
        let reason = loop {
            if let Some(reason) = op.state.transfer.stop_reason(&op.control) {
                break reason;
            }
            let end;
            (op, end) = op
                .run(ErrorStage::FileRead, move |job, control| {
                    let end = job.step(control, budget)?;
                    // 工作线程已确认的终态不能依赖外层再次轮询才写回。
                    if let Some(reason) = end {
                        job.transfer.finish(reason);
                    }
                    Ok(end)
                })
                .await?;
            if let Some(reason) = end {
                break reason;
            }
            tokio::select! {
                biased;
                _ = op.control.status.failed() => break EndReason::DeviceError,
                reason = op.state.transfer.wait_gap(gap, budget, &op.control) => {
                    if let Some(reason) = reason {
                        break reason;
                    }
                }
            }
        };
        let transfer = &mut op.state.transfer;
        transfer.finish(reason);
        let overflow_total = op.state.buffer.stats().1;
        Ok(SendFileOutcome {
            reason: reason.as_str().into(),
            raw_bytes: total_bytes,
            sent_bytes: transfer.accepted_bytes,
            chunks: transfer.completed_chunks,
            elapsed_ms: started.elapsed().as_millis() as u64,
            overflow_delta: overflow_total.saturating_sub(overflow_before),
            overflow_total,
            device_error: if matches!(reason, EndReason::DeviceError) {
                op.control.status.error()
            } else {
                None
            },
        })
    }
}

impl SerialManager {
    /// 请求中止当前 `uart_send_file` 传输（无传输时为 no-op）。
    /// 返回调用前的进度快照，供调用方判断是否真的中止了传输。
    pub fn cancel_send(&self, port_name: &str) -> Result<SendProgress, IoError> {
        let ports = self.registry.lock().unwrap();
        let active = ports
            .active
            .get(port_name)
            .ok_or_else(|| ports.unavailable(port_name).at(ErrorStage::Cancel))?;
        let snap = active.state.send.snapshot();
        if snap.active {
            active.state.send.cancel();
        }
        Ok(snap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::mock::{Behavior, attach, disconnect};

    #[test]
    fn budget_respects_baudrate_frame_width_and_remaining_time() {
        let start = Instant::now();
        let limit = Duration::from_millis(1_000);
        let config = PortConfig::default();
        let full = WriteBudget::new(start, limit, &config);
        assert_eq!(full.allowance(Duration::ZERO), Some(288));
        assert_eq!(full.allowance(Duration::from_millis(990)), Some(115));
        assert_eq!(full.allowance(Duration::from_nanos(999_999_999)), Some(1));
        assert_eq!(full.allowance(limit), None);
        assert_eq!(full.allowance(Duration::MAX), None);
        let wide = PortConfig {
            parity: Parity::Even,
            stop_bits: StopBits::Two,
            ..config.clone()
        };
        let wide = WriteBudget::new(start, limit, &wide);
        assert_eq!(wide.allowance(Duration::ZERO), Some(240));
        let slow = PortConfig {
            baudrate: MIN_BAUDRATE,
            ..config
        };
        assert_eq!(
            WriteBudget::new(start, limit, &slow).allowance(Duration::ZERO),
            Some(1)
        );
    }

    #[tokio::test]
    async fn disconnect_stops_before_next_file_read_and_does_not_follow_reopen() {
        for gap in [0, MAX_SEND_GAP_MS] {
            let m = SerialManager::new();
            let (sent, _) = attach(&m, Behavior::Normal);
            let chunks = std::iter::once(Ok(b"ONE".to_vec()))
                .chain(std::iter::from_fn(|| panic!("断开后仍在读取下一片")));
            let request = m.request("mock", CancellationToken::new()).unwrap();
            let mut tx = Box::pin(request.send_chunks(chunks, 6, gap, None));
            tokio::select! {
                biased;
                _ = &mut tx => panic!("首片不应在本次轮询中完成整个传输"),
                _ = std::future::ready(()) => {}
            }
            mock::wait_until(|| m.available("mock").send.chunks == 1).await;
            disconnect(&m, "mock");
            let outcome = tokio::time::timeout(Duration::from_secs(1), tx)
                .await
                .unwrap()
                .unwrap();
            let info = m.available("mock");
            assert_eq!(outcome.reason, "device_error");
            assert_eq!(outcome.device_error.as_deref(), Some("mock disconnected"));
            assert_eq!(info.read_error, outcome.device_error);
            assert_eq!((outcome.sent_bytes, outcome.chunks), (3, 1));
            assert_eq!((info.send.sent_bytes, info.send.chunks), (3, 1));
            assert_eq!(info.send.last_reason.as_deref(), Some("device_error"));
            assert!(!info.send.active);
            assert_eq!(*sent.lock().unwrap(), b"ONE");
            m.close("mock").await.unwrap();
            attach(&m, Behavior::Normal);
            assert!(m.available("mock").read_error.is_none());
        }
    }

    #[tokio::test]
    async fn file_stops_on_failure_before_first_write_or_after_short_write() {
        for (behavior, expected) in [
            (Behavior::Normal, &b""[..]),
            (Behavior::ShortThenDisconnect, &b"AB"[..]),
        ] {
            let m = SerialManager::new();
            let (sent, _) = attach(&m, behavior);
            let request = m.request("mock", CancellationToken::new()).unwrap();
            if behavior == Behavior::Normal {
                disconnect(&m, "mock");
            }
            let chunks = std::iter::once(Ok(b"ABCD".to_vec()));
            let out = request.send_chunks(chunks, 4, 0, None).await.unwrap();
            assert_eq!(out.reason, "device_error");
            assert_eq!(out.device_error.as_deref(), Some("mock disconnected"));
            assert_eq!((out.sent_bytes, out.chunks), (expected.len() as u64, 0));
            assert_eq!(*sent.lock().unwrap(), expected);
            let progress = m.available("mock").send;
            assert_eq!(progress.last_reason.as_deref(), Some("device_error"));
            assert_eq!((progress.sent_bytes, progress.chunks), (out.sent_bytes, 0));
        }
    }

    #[tokio::test]
    async fn failure_during_short_write_takes_priority_over_client_or_close_signal() {
        for client_cancel in [false, true] {
            let m = SerialManager::new();
            let cancel = CancellationToken::new();
            let (sent, _) =
                mock::attach_with_interruption(&m, client_cancel.then(|| cancel.clone()));
            let request = m.request("mock", cancel).unwrap();
            let chunks = [Ok(b"ONE".to_vec()), Ok(b"ABCDEF".to_vec())].into_iter();
            let out = request.send_chunks(chunks, 9, 0, None).await.unwrap();
            assert_eq!(out.reason, "device_error");
            assert_eq!(out.device_error.as_deref(), Some("mock disconnected"));
            assert_eq!((out.sent_bytes, out.chunks), (5, 1));
            assert_eq!(*sent.lock().unwrap(), b"ONEAB");
            let progress = m.available("mock").send;
            assert_eq!(progress.last_reason.as_deref(), Some("device_error"));
            assert_eq!((progress.sent_bytes, progress.chunks), (5, 1));
            assert!(!progress.active);
        }
    }

    #[tokio::test]
    async fn disconnect_while_reading_a_chunk_prevents_submission_or_false_completion() {
        for chunk in [None, Some(Ok(vec![1]))] {
            let m = SerialManager::new();
            let (sent, _) = attach(&m, Behavior::Normal);
            let status = m.registry.lock().unwrap().active["mock"]
                .state
                .read_error
                .clone();
            let chunks = std::iter::from_fn(move || {
                status.fail("mock disconnected".into());
                chunk.clone()
            });
            let out = m
                .request("mock", CancellationToken::new())
                .unwrap()
                .send_chunks(chunks, 1, 0, None)
                .await
                .unwrap();
            assert_eq!(out.reason, "device_error");
            assert_eq!((out.sent_bytes, out.chunks), (0, 0));
            assert!(sent.lock().unwrap().is_empty());
        }
    }
}

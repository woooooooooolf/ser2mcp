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
    reason: EndReason,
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
        self.state.finish(
            self.reason.as_str(),
            self.accepted_bytes,
            self.completed_chunks,
        );
    }
}

impl Transfer {
    fn start(state: &Arc<SendState>, total: u64) -> Self {
        state.begin(total);
        Self {
            state: state.clone(),
            accepted_bytes: 0,
            completed_chunks: 0,
            reason: EndReason::Cancelled,
        }
    }

    fn fail(&mut self, mut error: IoError) -> IoError {
        self.reason = EndReason::Error;
        error.message = format!(
            "{}（累计驱动已接受 {} 字节，完成 {} 片）",
            error.message, self.accepted_bytes, self.completed_chunks
        );
        error.written = self.accepted_bytes;
        error.chunks = Some(self.completed_chunks);
        error
    }

    fn cancelled(&self, request: &PortRequest<'_>) -> bool {
        self.state.is_cancelled() || request.stopped()
    }

    fn stop_reason(&self, request: &PortRequest<'_>) -> Option<EndReason> {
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
        started: Instant,
        limit: Option<Duration>,
        request: &PortRequest<'_>,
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
            let budget = limit
                .map(|t| t.saturating_sub(started.elapsed()))
                .unwrap_or(Duration::MAX);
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

impl PortRequest<'_> {
    /// 按打开时的原始长度发送文件。发送开始后，取消和时限在分片或间隔检查点生效。
    /// 读取或写入失败保留驱动已接受量与已成功刷新的片数。
    pub async fn send_file(
        self,
        chunks: ChunkIter,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        let total = chunks.raw_bytes();
        self.send_chunks(chunks, total, gap_ms, max_duration_ms)
            .await
    }

    pub(super) async fn send_chunks(
        self,
        chunks: impl Iterator<Item = Result<Vec<u8>, IoError>>,
        total_bytes: u64,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        let (guard, ()) = self.acquire(|_| ()).await?;
        self.send_locked(guard, chunks, total_bytes, gap_ms, max_duration_ms)
            .await
    }

    /// 先排本连接的队，再打开文件。准备期间没有设备句柄，也不会提前重置进度。
    pub(crate) async fn send_prepared(
        self,
        prepare: impl Future<Output = Result<ChunkIter, IoError>>,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        let (guard, ()) = self.acquire(|_| ()).await?;
        self.ensure_writable()?;
        let chunks = self.wait_connected(prepare).await??;
        // 准备完成和断线可能同时就绪。已知离线时保留上一笔传输的进度。
        self.ensure_writable()?;
        let total = chunks.raw_bytes();
        self.send_locked(guard, chunks, total, gap_ms, max_duration_ms)
            .await
    }

    async fn send_locked(
        self,
        _guard: tokio::sync::OwnedMutexGuard<()>,
        mut chunks: impl Iterator<Item = Result<Vec<u8>, IoError>>,
        total_bytes: u64,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
    ) -> Result<SendFileOutcome, IoError> {
        // 在端口表内复核关闭与身份，同时发布 active，防止 close 漏掉刚启动的传输。
        let (port, buffer, mut transfer) = self.with_active(|active| {
            (
                active.port.clone(),
                active.state.buffer.clone(),
                Transfer::start(&active.state.send, total_bytes),
            )
        })?;
        let overflow_before = buffer.stats().1;
        let started = Instant::now();
        let limit = max_duration_ms.map(Duration::from_millis);
        let gap = Duration::from_millis(gap_ms);
        transfer.reason = loop {
            if let Some(reason) = transfer.stop_reason(&self) {
                break reason;
            }
            let chunk = chunks.next();
            // 读取慢文件或检查 EOF 期间也可能断开，不能发送这一片或误报完成。
            if let Some(reason) = transfer.stop_reason(&self) {
                break reason;
            }
            let Some(chunk) = chunk else {
                break EndReason::Completed;
            };
            let chunk = chunk.map_err(|error| transfer.fail(error))?;
            if limit.is_some_and(|t| started.elapsed() >= t) {
                break EndReason::DurationLimit;
            }
            match write_locked(&port, &chunk, || {
                self.ensure_writable()?;
                if transfer.state.is_cancelled() {
                    return Err(IoError::new(
                        ErrorCode::Cancelled,
                        ErrorStage::Write,
                        "文件发送已取消",
                    ));
                }
                Ok(())
            }) {
                Ok(n) => {
                    transfer.accepted_bytes += n as u64;
                    transfer.completed_chunks += 1;
                    transfer
                        .state
                        .update(transfer.accepted_bytes, transfer.completed_chunks);
                }
                Err(e) => {
                    transfer.accepted_bytes += e.written;
                    match e.code {
                        ErrorCode::DeviceDisconnected => break EndReason::DeviceError,
                        ErrorCode::PortClosing | ErrorCode::Cancelled => {
                            // 通用写入检查先看取消。短写后若同时观察到断线，统一按发送检查点排序。
                            break transfer.stop_reason(&self).unwrap_or(EndReason::Cancelled);
                        }
                        _ => return Err(transfer.fail(e)),
                    }
                }
            }
            tokio::select! {
                biased;
                _ = self.status.failed() => break EndReason::DeviceError,
                reason = transfer.wait_gap(gap, started, limit, &self) => {
                    if let Some(reason) = reason {
                        break reason;
                    }
                }
            }
        };
        let overflow_total = buffer.stats().1;
        Ok(SendFileOutcome {
            reason: transfer.reason.as_str().into(),
            raw_bytes: total_bytes,
            sent_bytes: transfer.accepted_bytes,
            chunks: transfer.completed_chunks,
            elapsed_ms: started.elapsed().as_millis() as u64,
            overflow_delta: overflow_total.saturating_sub(overflow_before),
            overflow_total,
            device_error: if matches!(transfer.reason, EndReason::DeviceError) {
                self.status.error()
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
        let ports = self.ports.lock().unwrap();
        let active = ports
            .get(port_name)
            .ok_or_else(|| not_open(port_name).at(ErrorStage::Cancel))?;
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
                _ = &mut tx => panic!("应停在首片后的等待点"),
                _ = std::future::ready(()) => {}
            }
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
            let chunks = std::iter::from_fn(|| {
                disconnect(&m, "mock");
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

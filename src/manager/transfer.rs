//! 文件发送的共享状态、取消检查点及写入进度。
use super::*;
use tokio_util::sync::CancellationToken;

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

    fn fail(&mut self, error: impl std::fmt::Display) -> String {
        self.reason = EndReason::Error;
        format!(
            "{error}（累计驱动已接受 {} 字节，完成 {} 片）",
            self.accepted_bytes, self.completed_chunks
        )
    }

    fn cancelled(&self, token: Option<&CancellationToken>) -> bool {
        self.state.is_cancelled() || token.is_some_and(CancellationToken::is_cancelled)
    }

    async fn wait_gap(
        &self,
        gap: Duration,
        started: Instant,
        limit: Option<Duration>,
        token: Option<&CancellationToken>,
    ) -> Option<EndReason> {
        if gap.is_zero() {
            // 同步读文件和驱动写入之间提供调度点，单工作线程也能处理查询和取消。
            tokio::task::yield_now().await;
            return None;
        }
        let gap_start = Instant::now();
        loop {
            if self.cancelled(token) {
                return Some(EndReason::Cancelled);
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
            if let Some(token) = token {
                tokio::select! {
                    _ = token.cancelled() => return Some(EndReason::Cancelled),
                    _ = tokio::time::sleep(wait) => {}
                }
            } else {
                tokio::time::sleep(wait).await;
            }
        }
    }
}

impl SerialManager {
    /// 流式发送文件内容（分片 + 可选片间间隔），全程持有 `io_lock`，期间其它
    /// 普通 I/O/配置/期待工具调用排队；`uart_available` / `uart_clear` 不受影响，
    /// `uart_send_cancel` 与目标端口的 `uart_close` 可请求取消。
    ///
    /// `chunks` 为已编码（base64 含换行）的待发送分片迭代器；`total_bytes` 为
    /// 原始文件字节数。每个检查点（每片写入前）检测取消标志（`uart_send_cancel`
    /// / `uart_close` / 客户端取消令牌 `cancel_token`）与读线程错误：
    /// 被中止时返回 `reason="cancelled"`（非错误）；显式时限到达时返回
    /// `reason="duration_limit"`。调用方可用 `sent_bytes` 与对端对账后决定是否
    /// 重发。分片读取失败（`Err`）时终止并返回错误，错误信息含已发送进度。
    pub async fn send_file(
        &self,
        port_name: &str,
        chunks: impl Iterator<Item = Result<Vec<u8>, String>>,
        total_bytes: u64,
        gap_ms: u64,
        max_duration_ms: Option<u64>,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<SendFileOutcome, String> {
        // 与关闭状态检查在同一个端口表临界区内发布 active。io_lock 保证下列
        // 句柄在发送期间属于本次打开，关闭会先请求取消、等待退出再移除端口。
        let (_guard, (port, buffer, read_error, mut transfer)) = self
            .acquire_io(port_name, |active| {
                (
                    active.port.clone(),
                    active.buffer.clone(),
                    active.read_error.clone(),
                    Transfer::start(&active.send, total_bytes),
                )
            })
            .await?;
        let overflow_before = buffer.stats().1;
        let started = Instant::now();
        let limit = max_duration_ms.map(Duration::from_millis);
        let gap = Duration::from_millis(gap_ms);
        let mut device_error = None;
        let mut chunks = chunks;
        transfer.reason = loop {
            let Some(chunk) = chunks.next() else {
                break EndReason::Completed;
            };
            let chunk = chunk.map_err(|error| transfer.fail(error))?;
            if transfer.cancelled(cancel_token) {
                break EndReason::Cancelled;
            }
            if let Some(error) = read_error.lock().unwrap().clone() {
                device_error = Some(error);
                break EndReason::DeviceError;
            }
            if limit.is_some_and(|t| started.elapsed() >= t) {
                break EndReason::DurationLimit;
            }
            match write_locked(&port, &chunk) {
                Ok(n) => {
                    transfer.accepted_bytes += n as u64;
                    transfer.completed_chunks += 1;
                    transfer
                        .state
                        .update(transfer.accepted_bytes, transfer.completed_chunks);
                }
                Err(e) => {
                    transfer.accepted_bytes += e.accepted() as u64;
                    return Err(transfer.fail(e));
                }
            }
            if let Some(reason) = transfer.wait_gap(gap, started, limit, cancel_token).await {
                break reason;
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
            device_error,
        })
    }

    /// 请求中止当前 `uart_send_file` 传输（无传输时为 no-op）。
    /// 返回调用前的进度快照，供调用方判断是否真的中止了传输。
    pub fn cancel_send(&self, port_name: &str) -> Result<SendProgress, String> {
        let ports = self.ports.lock().unwrap();
        let active = ports
            .get(port_name)
            .ok_or_else(|| format!("端口 {port_name} 未打开，请先调用 uart_open"))?;
        let snap = active.send.snapshot();
        if snap.active {
            active.send.cancel();
        }
        Ok(snap)
    }
}

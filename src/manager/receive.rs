//! 普通读取、交换和条件匹配共享同一会话快照与溢出基线。
use super::*;
use crate::ring::PreparedPattern;

struct ReceiveContext {
    buffer: Arc<RingBuf>,
    last_overflow: Arc<Mutex<u64>>,
    port: PortHandle,
}

impl ReceiveContext {
    fn capture(active: &ActivePort) -> Self {
        Self {
            buffer: active.buffer.clone(),
            last_overflow: active.last_overflow.clone(),
            port: active.port.clone(),
        }
    }

    fn overflow_delta(&self, total: u64, consumed: bool) -> u64 {
        let mut last = self.last_overflow.lock().unwrap();
        let delta = total.saturating_sub(*last);
        if consumed {
            *last = total;
        }
        delta
    }

    async fn read_locked(&self, limits: ReadLimits) -> Result<ReadOutcome, String> {
        let idle = Duration::from_millis(limits.idle_ms);
        let timeout = Duration::from_millis(limits.timeout_ms);
        let started = Instant::now();
        let observation = limits
            .require_revision_after
            .unwrap_or_else(|| self.buffer.stats_with_revision().2);

        let (reason, data, overflow_total, revision) = loop {
            let (len, revision, age) = self.buffer.read_snapshot();
            let ready = len > 0
                && limits
                    .require_revision_after
                    .is_none_or(|before| before != revision);
            // 先查驱动，再复核字节数与写入版本。不得持缓冲锁调用驱动。
            let reason = if ready
                && age >= idle
                && self
                    .port
                    .lock()
                    .unwrap()
                    .bytes_to_read()
                    .map_err(|e| format!("查询串口可读字节数失败: {e}"))?
                    == 0
            {
                Some(ReadReason::Idle)
            } else if ready && len >= limits.max_bytes {
                Some(ReadReason::MaxBytes)
            } else {
                None
            };
            if let Some(reason) = reason
                && let Some((data, total)) = self.buffer.take_if_unchanged(len, revision)
            {
                break (reason, data, total, revision);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let (data, total, revision) = self.buffer.take_all_with_revision();
                break (ReadReason::Timeout, data, total, revision);
            }
            if reason.is_some() {
                continue;
            }
            tokio::select! {
                _ = self.buffer.notified() => {}
                _ = tokio::time::sleep(remaining.min(POLL_INTERVAL)) => {}
            }
        };
        Ok(ReadOutcome {
            data,
            reason,
            overflow_delta: self.overflow_delta(overflow_total, true),
            overflow_total,
            buffered: self.buffer.stats().0,
            new_data_observed: revision != observation,
        })
    }
}

impl SerialManager {
    /// 达到空闲、未读字节阈值或超时后，取走当时全部未读数据。
    pub async fn read(
        &self,
        port_name: &str,
        idle_ms: u64,
        max_bytes: usize,
        timeout_ms: u64,
    ) -> Result<ReadOutcome, String> {
        let (_guard, io) = self.acquire_io(port_name, ReceiveContext::capture).await?;
        io.read_locked(ReadLimits {
            idle_ms,
            max_bytes,
            timeout_ms,
            require_revision_after: None,
        })
        .await
    }

    /// 原子完成一次写入和读取：整个交换过程持有同一个 `io_lock`，避免并发工具调用
    /// 在写入和读取之间插入并导致响应错配。
    pub async fn exchange(
        &self,
        port_name: &str,
        data: &[u8],
        idle_ms: u64,
        max_bytes: usize,
        timeout_ms: u64,
    ) -> Result<(usize, ReadOutcome), String> {
        let (_guard, io) = self.acquire_io(port_name, ReceiveContext::capture).await?;
        // 水位先于写操作建立，保留在 write/flush 返回前到达的快速响应。
        let revision_before_write = io.buffer.stats_with_revision().2;
        let written = write_locked(&io.port, data).map_err(|e| e.to_string())?;
        let result = io
            .read_locked(ReadLimits {
                idle_ms,
                max_bytes,
                timeout_ms,
                require_revision_after: Some(revision_before_write),
            })
            .await?;
        Ok((written, result))
    }

    /// 等待串口输出中出现 pattern（内容匹配，跨分片/wrap）；`data` 传入时先发送再等待。
    /// 命中或超时后返回。详见 `ExpectOutcome`。
    pub async fn expect(
        &self,
        port_name: &str,
        data: Option<&[u8]>,
        pattern: &[u8],
        options: ExpectOptions,
    ) -> Result<ExpectOutcome, String> {
        self.expect_inner(port_name, pattern, options, data, None)
            .await
    }

    /// 等待串口输出中出现 pattern，命中后在同一临界区内**立即**发送 `reply`
    /// （消除"expect 返回 → 再调 write"之间的往返延迟）。超时未命中时不发送。
    pub async fn expect_send(
        &self,
        port_name: &str,
        pattern: &[u8],
        reply: &[u8],
        options: ExpectOptions,
    ) -> Result<ExpectOutcome, String> {
        self.expect_inner(port_name, pattern, options, None, Some(reply))
            .await
    }

    /// 内部实现：可选先发送 `send` → 等待 pattern → 命中后可选发送 `reply`。
    /// 整个流程在同一 `io_lock` 临界区内（原子，无并发工具调用插入）。
    async fn expect_inner(
        &self,
        port_name: &str,
        pattern: &[u8],
        options: ExpectOptions,
        send: Option<&[u8]>,
        reply: Option<&[u8]>,
    ) -> Result<ExpectOutcome, String> {
        let (_guard, io) = self.acquire_io(port_name, ReceiveContext::capture).await?;
        let buffer = &io.buffer;
        // `new` 的水位必须在可选发送之前建立，避免设备在写调用完成前快速返回的
        // 字节被排除；搜索从水位重新开始，不允许历史尾部与新数据头部跨界拼接。
        let min_position = match options.match_scope {
            MatchScope::Buffer => None,
            MatchScope::New => Some(buffer.write_position()),
        };

        let mut written = 0;
        if let Some(send) = send {
            written = write_locked(&io.port, send).map_err(|e| e.to_string())?;
        }

        let timeout = Duration::from_millis(options.timeout_ms);

        let start = Instant::now();
        let mut prepared = PreparedPattern::new(pattern, options.ignore_ansi, min_position);
        // 先查一次已有缓冲，timeout_ms=0 仍允许即时命中。通知和截止同时到达时
        // 优先截止，防止任务晚调度时消费迟到数据并意外触发回复。
        let deadline = if timeout.is_zero() {
            None
        } else {
            start.checked_add(timeout)
        };
        let (matched, data, overflow_total) = loop {
            let (position, taken, total) =
                buffer.find_and_take_before(&mut prepared, options.consume, deadline);
            if position.is_some() {
                break (true, taken, total);
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break (false, Vec::new(), total);
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep(remaining) => break (false, Vec::new(), buffer.stats().1),
                _ = buffer.notified() => {}
            }
        };
        // 只有实际消费才推进基线。回复失败后已经消费的字节不重放。
        let overflow_delta = if matched && !options.consume {
            0
        } else {
            io.overflow_delta(overflow_total, matched)
        };
        if matched && let Some(reply) = reply {
            written = write_locked(&io.port, reply).map_err(|e| {
                format!(
                    "已匹配，已消费 {} 字节（overflow_delta={overflow_delta}），回复{e}",
                    data.len()
                )
            })?;
        }
        let (buffered, _) = buffer.stats();

        Ok(ExpectOutcome {
            matched,
            data,
            written,
            reason: if matched {
                ExpectReason::Matched
            } else {
                ExpectReason::Timeout
            },
            overflow_delta,
            overflow_total,
            buffered,
        })
    }
}

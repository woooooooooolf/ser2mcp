//! 读取与匹配在同一连接内有序进行。驱动调用不持有交付锁或缓冲锁。
use super::*;
use crate::ring::PreparedPattern;

enum ReadTarget<'a> {
    Next(ReadLimits),
    Snapshot(&'a str, usize),
}

struct ReceiveContext {
    buffer: Arc<RingBuf>,
    delivery: Arc<Mutex<Delivery>>,
    port: PortHandle,
}

impl ReceiveContext {
    fn capture(active: &ActivePort) -> Self {
        Self {
            buffer: active.state.buffer.clone(),
            delivery: active.state.delivery.clone(),
            port: active.port.clone(),
        }
    }

    /// 输入、截止和读线程退出任一事件都能结束等待。取消和主动关闭由外层优先处理。
    async fn wait_input(
        &self,
        request: &RequestControl,
        duration: Duration,
    ) -> Result<(), IoError> {
        request
            .wait(async {
                tokio::select! {
                    biased;
                    _ = request.status.failed() => {}
                    _ = tokio::time::sleep(duration) => {}
                    _ = self.buffer.notified() => {}
                }
            })
            .await
    }

    /// 已收到挂断标志时，给读线程机会完成尾部入环，不延长调用时限。
    async fn wait_for_tail(request: &RequestControl, remaining: Duration) -> Result<(), IoError> {
        if request.status.draining() && !remaining.is_zero() {
            let _ = request
                .wait(tokio::time::timeout(remaining, request.status.failed()))
                .await?;
        }
        Ok(())
    }

    /// 从本次捕获中取第一页。快照的替换与 clear 在同一把锁内排序。
    fn take_read(
        &self,
        request: &RequestControl,
        limits: &ReadLimits,
        snapshot: Option<(usize, u64)>,
    ) -> Option<(ReceivePage, u64)> {
        let mut delivery = self.delivery.lock().unwrap();
        let (data, total, revision) = self.buffer.take_for_read(snapshot, || request.stopped())?;
        let source = if limits.require_revision_after.is_some() {
            "uart_exchange"
        } else {
            "uart_read"
        };
        let page = delivery.capture(
            source,
            data,
            request.page_size,
            self.buffer.stats().0,
            total,
        );
        Some((page, revision))
    }

    // 先读排尾状态，再取当前未读量。回复期间的并发 clear 也必须反映在结果里。
    fn finish(&self, request: &RequestControl, page: &mut ReceivePage) -> (Option<String>, bool) {
        let delivery = self.delivery.lock().unwrap();
        let status = request.status.snapshot();
        delivery.refresh(page, self.buffer.stats().0);
        status
    }

    fn read_result(
        &self,
        request: &RequestControl,
        mut page: ReceivePage,
        reason: ReadReason,
        new_data_observed: bool,
    ) -> ReadOutcome {
        let (read_error, draining) = self.finish(request, &mut page);
        let reason = if read_error.is_some() {
            ReadReason::DeviceError
        } else {
            reason
        };
        ReadOutcome {
            page,
            reason,
            read_error,
            draining,
            new_data_observed,
        }
    }

    /// 读错一旦可见就不再认领新的匹配，原始字节仍可用 uart_read 排空。
    fn try_match(
        &self,
        request: &RequestControl,
        prepared: &mut PreparedPattern<'_>,
        options: ExpectOptions,
        deadline: Option<Instant>,
        source: &'static str,
    ) -> Option<ReceivePage> {
        let mut delivery = self.delivery.lock().unwrap();
        let (position, data, total) =
            self.buffer
                .find_and_take_before(prepared, options.consume, deadline, || {
                    request.stop_writing()
                });
        position?;
        let live = self.buffer.stats().0;
        if options.consume {
            Some(delivery.capture(source, data, request.page_size, live, total))
        } else {
            let mut page = delivery.empty(live, total);
            page.overflow_delta = 0;
            Some(page)
        }
    }

    fn unmatched(&self) -> ReceivePage {
        let delivery = self.delivery.lock().unwrap();
        let (live, total) = self.buffer.stats();
        delivery.empty(live, total)
    }

    fn reply(
        &self,
        request: &RequestControl,
        data: &[u8],
        page: &ReceivePage,
    ) -> Result<usize, IoError> {
        let failure = |mut e: IoError| {
            e.consumed_bytes = page.snapshot.as_ref().map_or(0, |s| s.total_bytes);
            e.snapshot = self
                .delivery
                .lock()
                .unwrap()
                .undelivered(page)
                .map(Box::new);
            e.message = format!(
                "已匹配，已消费 {} 字节（overflow_delta={}），回复{}",
                e.consumed_bytes, page.overflow_delta, e.message
            );
            e
        };
        request.ensure_writable().map_err(|e| {
            failure(IoError {
                stage: ErrorStage::Reply,
                ..e
            })
        })?;
        write_locked(&self.port, data, || request.ensure_writable()).map_err(|e| {
            let stage = if e.stage == ErrorStage::Flush {
                ErrorStage::ReplyFlush
            } else {
                ErrorStage::ReplyWrite
            };
            failure(e.at(stage))
        })
    }
}

/// 跨多次输入通知复用一次搜索的前缀表和未命中缓存。
struct Matcher {
    prepared: PreparedPattern<'static>,
    options: ExpectOptions,
    deadline: Option<Instant>,
    reply: Option<Vec<u8>>,
}

impl Matcher {
    /// 在同一个工作任务中完成匹配与可选回复。驱动调用前已释放交付锁和缓冲锁。
    fn scan(
        &mut self,
        io: &ReceiveContext,
        control: &RequestControl,
    ) -> Result<Option<(ReceivePage, usize)>, IoError> {
        let source = if self.reply.is_some() {
            "uart_expect_send"
        } else {
            "uart_expect"
        };
        let Some(page) = io.try_match(
            control,
            &mut self.prepared,
            self.options,
            self.deadline,
            source,
        ) else {
            return Ok(None);
        };
        // 回复失败时先恢复快照的未交付位置，后续同口读取才可入场。
        let written = match self.reply.as_deref() {
            Some(data) => io.reply(control, data, &page)?,
            None => 0,
        };
        Ok(Some((page, written)))
    }
}

impl Operation<ReceiveContext> {
    async fn read_locked(mut self, limits: ReadLimits) -> Result<ReadOutcome, IoError> {
        let idle = Duration::from_millis(limits.idle_ms);
        let timeout = Duration::from_millis(limits.timeout_ms);
        let started = Instant::now();
        let observation = limits
            .require_revision_after
            .unwrap_or_else(|| self.state.buffer.stats_with_revision().2);

        loop {
            self.control.check()?;
            let (len, revision, age) = self.state.buffer.read_snapshot();
            let ready = len > 0
                && limits
                    .require_revision_after
                    .is_none_or(|before| before != revision);
            // 挂断时驱动查询可能永久失败，直接截获已到达的尾部，允许随后按页读取。
            let idle_ready = if ready && age >= idle && !self.control.status.is_failed() {
                let pending;
                (self, pending) = self
                    .run(ErrorStage::Read, |io, control| {
                        control.check()?;
                        Ok(io.port.lock().unwrap().bytes_to_read())
                    })
                    .await?;
                match pending {
                    Ok(n) => n == 0,
                    Err(_) if self.control.status.is_failed() => false,
                    Err(e) => {
                        return Err(IoError::new(
                            ErrorCode::ReadFailed,
                            ErrorStage::Read,
                            format!("查询串口可读字节数失败: {e}"),
                        ));
                    }
                }
            } else {
                false
            };
            let remaining = timeout.saturating_sub(started.elapsed());
            let (reason, snapshot) = if self.control.status.is_failed() {
                ReceiveContext::wait_for_tail(&self.control, remaining).await?;
                (ReadReason::DeviceError, None)
            } else if idle_ready {
                (ReadReason::Idle, Some((len, revision)))
            } else if ready && len >= limits.max_bytes {
                (ReadReason::MaxBytes, Some((len, revision)))
            } else if remaining.is_zero() {
                (ReadReason::Timeout, None)
            } else {
                self.state
                    .wait_input(&self.control, remaining.min(POLL_INTERVAL))
                    .await?;
                continue;
            };
            if let Some((page, revision)) = self.state.take_read(&self.control, &limits, snapshot) {
                return Ok(self.state.read_result(
                    &self.control,
                    page,
                    reason,
                    revision != observation,
                ));
            }
            // 条件成立后又收到字节或被清空，截止时用最新快照结束，不能无限重试。
            if snapshot.is_some()
                && started.elapsed() >= timeout
                && let Some((page, revision)) = self.state.take_read(&self.control, &limits, None)
            {
                return Ok(self.state.read_result(
                    &self.control,
                    page,
                    ReadReason::Timeout,
                    revision != observation,
                ));
            }
        }
    }
}

impl PortRequest<'_> {
    /// 先续取上次未返回的页。没有余页时，等待空闲、未读阈值、超时或断线后截取新快照。
    pub async fn read(
        self,
        idle_ms: u64,
        max_bytes: usize,
        timeout_ms: u64,
    ) -> Result<ReadOutcome, IoError> {
        self.read_inner(ReadTarget::Next(ReadLimits {
            idle_ms,
            max_bytes,
            timeout_ms,
            require_revision_after: None,
        }))
        .await
    }

    /// 只从指定快照读取，允许重读已经交付的范围，不允许跳过未交付字节。
    pub async fn read_snapshot(self, id: &str, offset: usize) -> Result<ReadOutcome, IoError> {
        self.read_inner(ReadTarget::Snapshot(id, offset)).await
    }

    async fn read_inner(self, target: ReadTarget<'_>) -> Result<ReadOutcome, IoError> {
        let op = self.acquire(ReceiveContext::capture).await?;
        let cursor = match target {
            ReadTarget::Next(_) => None,
            ReadTarget::Snapshot(id, offset) => Some((id, offset)),
        };
        let resumed = {
            let mut delivery = op.state.delivery.lock().unwrap();
            op.control.check()?;
            delivery.resume(&op.state.buffer, op.control.page_size, cursor)?
        };
        if let Some(page) = resumed {
            return Ok(op
                .state
                .read_result(&op.control, page, ReadReason::Page, false));
        }
        let ReadTarget::Next(limits) = target else {
            return Err(IoError::new(
                ErrorCode::InvalidSnapshot,
                ErrorStage::Snapshot,
                "快照已失效",
            ));
        };
        op.read_locked(limits)
            .await
            .map_err(|e| IoError::read(e, 0))
    }

    /// 先写后读。快照有余页时在写入前拒绝，避免重发或把旧页当成本次回复。
    pub async fn exchange(
        self,
        data: &[u8],
        idle_ms: u64,
        max_bytes: usize,
        timeout_ms: u64,
    ) -> Result<(usize, ReadOutcome), IoError> {
        let op = self.acquire(ReceiveContext::capture).await?;
        op.state.delivery.lock().unwrap().require_drained()?;
        let data = data.to_vec();
        let (op, (revision_before_write, written)) = op
            .run(ErrorStage::Write, move |io, control| {
                control.ensure_writable()?;
                let revision = io.buffer.stats_with_revision().2;
                let written = write_locked(&io.port, &data, || control.ensure_writable())?;
                Ok((revision, written))
            })
            .await?;
        let outcome = op
            .read_locked(ReadLimits {
                idle_ms,
                max_bytes,
                timeout_ms,
                require_revision_after: Some(revision_before_write),
            })
            .await
            .map_err(|e| IoError::read(e, written))?;
        Ok((written, outcome))
    }

    /// 可选发送后等待模式。只截获至匹配结尾，后续页由 read 交付。
    pub async fn expect(
        self,
        data: Option<&[u8]>,
        pattern: &[u8],
        options: ExpectOptions,
    ) -> Result<ExpectOutcome, IoError> {
        self.expect_inner(pattern, options, data, None).await
    }

    /// 在同一 I/O 临界区内等待并自动回复。重读已截获的页不会再次触发回复。
    pub async fn expect_send(
        self,
        pattern: &[u8],
        reply: &[u8],
        options: ExpectOptions,
    ) -> Result<ExpectOutcome, IoError> {
        self.expect_inner(pattern, options, None, Some(reply)).await
    }

    async fn expect_inner(
        self,
        pattern: &[u8],
        options: ExpectOptions,
        send: Option<&[u8]>,
        reply: Option<&[u8]>,
    ) -> Result<ExpectOutcome, IoError> {
        let op = self.acquire(ReceiveContext::capture).await?;
        op.state.delivery.lock().unwrap().require_drained()?;
        let capacity = op.state.buffer.capacity();
        if pattern.is_empty() || pattern.len() > capacity.min(MAX_PATTERN_SIZE) {
            return Err(IoError::new(ErrorCode::InvalidArgument, ErrorStage::Validate, format!("pattern 长度为 {} 字节，要求非空且不超过 {MAX_PATTERN_SIZE} 字节和当前 buffer_size={capacity} 字节，未发送数据",pattern.len())).with_field("pattern"));
        }
        // 水位在实际写入前记录，不能错过比 flush 更快的响应。
        let watermark = move |io: &ReceiveContext| match options.match_scope {
            MatchScope::Buffer => None,
            MatchScope::New => Some(io.buffer.write_position()),
        };
        let (mut op, (min_position, mut written)) = if let Some(data) = send {
            let data = data.to_vec();
            op.run(ErrorStage::Write, move |io, control| {
                control.ensure_writable()?;
                let position = watermark(io);
                let n = write_locked(&io.port, &data, || control.ensure_writable())?;
                Ok((position, n))
            })
            .await?
        } else {
            let position = watermark(&op.state);
            (op, (position, 0))
        };
        let timeout = Duration::from_millis(options.timeout_ms);
        let start = Instant::now();
        // 零超时只查一次。扫描可能需要等待阻塞线程，不能让后来到达的字节触发回复。
        let end = timeout.is_zero().then(|| op.state.buffer.write_position());
        let prepared = PreparedPattern::new(pattern.to_vec(), options.ignore_ansi, min_position);
        let (prepared, deadline) = match end {
            Some(position) => (prepared.before(position), None),
            None => (prepared, start.checked_add(timeout)),
        };
        let mut matcher = Matcher {
            prepared,
            options,
            deadline,
            reply: reply.map(<[u8]>::to_vec),
        };
        let (mut page, reason) = loop {
            op.control.check().map_err(|e| IoError::read(e, written))?;
            if op.state.buffer.stats().0 != 0 {
                let hit;
                (op, (matcher, hit)) = op
                    .run(ErrorStage::Read, move |io, control| {
                        let hit = matcher.scan(io, control)?;
                        Ok((matcher, hit))
                    })
                    .await
                    .map_err(|error| {
                        if error.stage == ErrorStage::Read {
                            IoError::read(error, written)
                        } else {
                            error
                        }
                    })?;
                if let Some((page, replied)) = hit {
                    written += replied;
                    break (page, ExpectReason::Matched);
                }
            }
            let (io, request) = (&op.state, &op.control);
            request.check().map_err(|e| IoError::read(e, written))?;
            if request.status.is_failed() {
                ReceiveContext::wait_for_tail(request, timeout.saturating_sub(start.elapsed()))
                    .await
                    .map_err(|e| IoError::read(e, written))?;
                break (io.unmatched(), ExpectReason::DeviceError);
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break (io.unmatched(), ExpectReason::Timeout);
            }
            io.wait_input(request, remaining)
                .await
                .map_err(|e| IoError::read(e, written))?;
        };
        let matched = reason == ExpectReason::Matched;
        let (read_error, draining) = op.state.finish(&op.control, &mut page);
        Ok(ExpectOutcome {
            matched,
            page,
            written,
            reason,
            read_error,
            draining,
        })
    }
}

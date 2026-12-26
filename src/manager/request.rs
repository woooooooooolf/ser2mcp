//! 每次 I/O 在准备前绑定连接身份。只有轮到本请求并复核身份后，才可使用驱动。
use super::*;
use tokio::sync::OwnedMutexGuard;

/// 一次端口请求。准备文件或排队时只持有身份与中止信号，不延长驱动句柄寿命。
pub struct PortRequest<'a> {
    manager: &'a SerialManager,
    pub(super) control: RequestControl,
}

/// 进入队列后只带走本次请求的信号和选项。阻塞任务不持有端口表。
pub(super) struct RequestControl {
    name: String,
    session: Arc<SessionQueue>,
    interrupt: CancellationToken,
    pub(super) status: ReaderStatus,
    pub(super) page_size: PageSize,
    cancel: CancellationToken,
}

impl SerialManager {
    /// 在访问文件或排队前绑定当前连接。无需外部取消时可传入 Default::default()。
    pub fn request(
        &self,
        name: &str,
        cancel: CancellationToken,
    ) -> Result<PortRequest<'_>, IoError> {
        // 外层 Future 被丢弃时只取消本次操作，不影响共用父令牌的其它调用。
        let cancel = cancel.child_token();
        let ports = self.registry.lock().unwrap();
        let active = ports
            .active
            .get(name)
            .ok_or_else(|| ports.unavailable(name))?;
        active.ensure_io_allowed()?;
        let control = RequestControl {
            name: name.to_owned(),
            session: active.session.clone(),
            interrupt: active.interrupt.clone(),
            status: active.state.read_error.clone(),
            page_size: PageSize::default(),
            cancel,
        };
        drop(ports);
        control.check()?;
        Ok(PortRequest {
            manager: self,
            control,
        })
    }
}

impl RequestControl {
    fn device_error(&self) -> IoError {
        let mut error = IoError::new(
            ErrorCode::DeviceDisconnected,
            ErrorStage::Prepare,
            "串口读线程已断开，请先核对设备和上行尾部数据。",
        );
        error.device_error = self.status.error();
        error
    }

    pub(super) fn ensure_writable(&self) -> Result<(), IoError> {
        self.check()?;
        if self.status.is_failed() {
            return Err(self.device_error());
        }
        Ok(())
    }

    pub(super) fn stop_writing(&self) -> bool {
        self.stopped() || self.status.is_failed()
    }

    fn close_requested(&self) -> bool {
        // 计数先于锁外唤醒生效。撤销关闭后，旧令牌仍保证此前的请求不会复活。
        self.session.closing.load(Ordering::SeqCst) != 0 || self.interrupt.is_cancelled()
    }

    pub(super) fn stopped(&self) -> bool {
        self.cancel.is_cancelled() || self.close_requested()
    }

    fn interrupted(&self) -> IoError {
        IoError::new(
            ErrorCode::PortClosing,
            ErrorStage::Prepare,
            format!("端口 {} 正在关闭或已关闭，请求中止", self.name),
        )
        .with_field("port")
    }

    pub(super) fn check(&self) -> Result<(), IoError> {
        if self.cancel.is_cancelled() {
            Err(IoError::new(
                ErrorCode::Cancelled,
                ErrorStage::Prepare,
                "请求已取消",
            ))
        } else if self.close_requested() {
            Err(self.interrupted())
        } else {
            Ok(())
        }
    }

    /// 只包裹可安全丢弃的等待。驱动写入开始后须由持锁方负责记录实际进度。
    pub(super) async fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, IoError> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(IoError::new(ErrorCode::Cancelled, ErrorStage::Prepare, "请求已取消")),
            _ = self.interrupt.cancelled() => Err(self.interrupted()),
            result = future => Ok(result),
        }
    }

    /// 等待设备锁或文件打开时也能因断线提前退出。锁已就绪时优先允许取回断线数据，
    /// 所有写入者在提交驱动之前仍需检查设备状态。
    pub(super) async fn wait_connected<T>(
        &self,
        future: impl Future<Output = T>,
    ) -> Result<T, IoError> {
        self.wait(async {
            tokio::select! {
                biased;
                result = future => Ok(result),
                _ = self.status.failed() => Err(self.device_error()),
            }
        })
        .await?
    }
}

/// 字段按声明顺序析构。先结算发送进度并释放驱动引用，最后归还队列许可。
pub(super) struct Operation<T> {
    pub(super) state: T,
    pub(super) control: RequestControl,
    _permit: OwnedMutexGuard<()>,
}

/// 仅包裹同步工作。排队、等待输入和片间间隔均在异步侧进行。
pub(crate) async fn blocking<T: Send + 'static>(
    stage: ErrorStage,
    work: impl FnOnce() -> Result<T, IoError> + Send + 'static,
) -> Result<T, IoError> {
    tokio::task::spawn_blocking(work).await.map_err(|e| {
        IoError::new(
            ErrorCode::InternalError,
            stage,
            format!("后台任务异常退出，请核对设备状态: {e}"),
        )
    })?
}

impl<T: Send + 'static> Operation<T> {
    /// 整个操作随驱动调用转移到阻塞线程。外层取消只能请求停止，不会提前解锁。
    pub(super) async fn run<R: Send + 'static>(
        mut self,
        stage: ErrorStage,
        work: impl FnOnce(&mut T, &RequestControl) -> Result<R, IoError> + Send + 'static,
    ) -> Result<(Self, R), IoError> {
        let abort = self.control.cancel.clone().drop_guard();
        let result = blocking(stage, move || {
            let result = work(&mut self.state, &self.control).map_err(|mut error| {
                // 驱动失败和读线程断线可同时发生。保留直接故障的阶段、进度及回复快照，
                // 在仍持有本次操作许可时附加同一连接的断线诊断。
                if matches!(error.code, ErrorCode::WriteFailed | ErrorCode::FlushFailed) {
                    error.device_error = self.control.status.error();
                }
                error
            })?;
            Ok((self, result))
        })
        .await;
        abort.disarm();
        result
    }
}

impl PortRequest<'_> {
    /// 设置这一次读、交换或匹配的返回上限，不影响等待条件。
    pub fn page_size(mut self, size: PageSize) -> Self {
        self.control.page_size = size;
        self
    }

    pub(crate) fn ensure_writable(&self) -> Result<(), IoError> {
        self.control.ensure_writable()
    }

    // select 只克隆句柄或发布传输状态，绝不在端口表锁内调用驱动。
    pub(super) fn with_active<T>(
        &self,
        select: impl FnOnce(&ActivePort) -> T,
    ) -> Result<T, IoError> {
        let name = self.control.name.as_str();
        let ports = self.manager.registry.lock().unwrap();
        let active = ports
            .active
            .get(name)
            .ok_or_else(|| ports.unavailable(name))?;
        if !Arc::ptr_eq(&self.control.session, &active.session) {
            return Err(session_changed(name));
        }
        active.ensure_io_allowed()?;
        self.control.check()?;
        Ok(select(active))
    }

    pub(super) async fn reserve(&self) -> Result<OwnedMutexGuard<()>, IoError> {
        // Tokio 按 lock_owned 的入队顺序授予许可。等待期间不持表锁或设备句柄。
        self.control
            .wait_connected(self.control.session.io.clone().lock_owned())
            .await
    }

    pub(super) fn start<T>(
        self,
        permit: OwnedMutexGuard<()>,
        select: impl FnOnce(&ActivePort) -> T,
    ) -> Result<Operation<T>, IoError> {
        let state = self.with_active(select)?;
        Ok(Operation {
            state,
            control: self.control,
            _permit: permit,
        })
    }

    pub(super) async fn acquire<T>(
        self,
        select: impl FnOnce(&ActivePort) -> T,
    ) -> Result<Operation<T>, IoError> {
        let permit = self.reserve().await?;
        self.start(permit, select)
    }

    /// 并发清空实时未读数据与快照。临近提交时复核取消，返回丢弃的逻辑未读字节数。
    pub fn clear(self) -> Result<usize, IoError> {
        let state = self.with_active(|active| active.state.clone())?;
        state.clear(&self.control)
    }

    /// 异步清空，不在运行时工作线程等待匹配扫描释放交付锁。
    pub async fn clear_async(self) -> Result<usize, IoError> {
        let state = self.with_active(|active| active.state.clone())?;
        let control = self.control;
        let abort = control.cancel.clone().drop_guard();
        let cleared = blocking(ErrorStage::Clear, move || state.clear(&control)).await;
        abort.disarm();
        cleared
    }

    /// 只写不等回复，保留短写和刷新失败的进度。
    pub async fn write(self, data: &[u8]) -> Result<usize, IoError> {
        let op = self.acquire(|active| active.port.clone()).await?;
        let data = data.to_vec();
        let (_, written) = op
            .run(ErrorStage::Write, move |port, control| {
                control.ensure_writable()?;
                write_locked(port, &data, || control.ensure_writable())
            })
            .await?;
        Ok(written)
    }
}

impl PortState {
    fn clear(&self, control: &RequestControl) -> Result<usize, IoError> {
        self.delivery
            .lock()
            .unwrap()
            .clear(&self.buffer, || control.stopped())
            .ok_or_else(|| {
                let code = if control.cancel.is_cancelled() {
                    ErrorCode::Cancelled
                } else {
                    ErrorCode::PortClosing
                };
                IoError::new(
                    code,
                    ErrorStage::Clear,
                    "请求取消或连接关闭，保留缓冲与快照",
                )
            })
    }
}

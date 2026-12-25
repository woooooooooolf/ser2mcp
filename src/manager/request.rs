//! 每次 I/O 在准备前绑定连接身份。只有轮到本请求并复核身份后，才可使用驱动。
use super::*;

/// 一次端口请求。准备文件或排队时只持有身份与中止信号，不延长驱动句柄寿命。
pub struct PortRequest<'a> {
    pub(super) manager: &'a SerialManager,
    pub(super) name: &'a str,
    session: Arc<SessionQueue>,
    interrupt: CancellationToken,
    pub(super) status: ReaderStatus,
    pub(super) page_size: PageSize,
    cancel: CancellationToken,
}

impl SerialManager {
    /// 在访问文件或排队前绑定当前连接。无需外部取消时可传入 Default::default()。
    pub fn request<'a>(
        &'a self,
        name: &'a str,
        cancel: CancellationToken,
    ) -> Result<PortRequest<'a>, IoError> {
        let ports = self.ports.lock().unwrap();
        let active = ports.get(name).ok_or_else(|| not_open(name))?;
        active.ensure_io_allowed()?;
        let request = PortRequest {
            manager: self,
            name,
            session: active.session.clone(),
            interrupt: active.interrupt.clone(),
            status: active.state.read_error.clone(),
            page_size: PageSize::default(),
            cancel,
        };
        request.check()?;
        Ok(request)
    }
}

impl PortRequest<'_> {
    /// 设置这一次读、交换或匹配的返回上限，不影响等待条件。
    pub fn page_size(mut self, size: PageSize) -> Self {
        self.page_size = size;
        self
    }

    fn device_error(&self) -> IoError {
        let error = self.status.error().unwrap_or_default();
        IoError::new(
            ErrorCode::DeviceDisconnected,
            ErrorStage::Prepare,
            format!("串口读线程已断开，请先核对设备和上行尾部数据。{error}"),
        )
    }

    pub(crate) fn ensure_writable(&self) -> Result<(), IoError> {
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
    pub(crate) async fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, IoError> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(IoError::new(ErrorCode::Cancelled, ErrorStage::Prepare, "请求已取消")),
            _ = self.interrupt.cancelled() => Err(self.interrupted()),
            result = future => Ok(result),
        }
    }

    /// 等待设备锁或文件打开时也能因断线提前退出。锁已就绪时优先允许取回断线数据，
    /// 所有写入者在提交驱动之前仍需检查设备状态。
    pub(crate) async fn wait_connected<T>(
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

    // select 只克隆句柄或发布传输状态，绝不在端口表锁内调用驱动。
    pub(super) fn with_active<T>(
        &self,
        select: impl FnOnce(&ActivePort) -> T,
    ) -> Result<T, IoError> {
        let ports = self.manager.ports.lock().unwrap();
        let active = ports.get(self.name).ok_or_else(|| not_open(self.name))?;
        if !Arc::ptr_eq(&self.session, &active.session) {
            return Err(session_changed(self.name));
        }
        active.ensure_io_allowed()?;
        self.check()?;
        Ok(select(active))
    }

    pub(super) async fn acquire<T>(
        &self,
        select: impl FnOnce(&ActivePort) -> T,
    ) -> Result<(tokio::sync::OwnedMutexGuard<()>, T), IoError> {
        // Tokio 按 lock_owned 的入队顺序授予许可。等待期间不持表锁或设备句柄。
        let guard = self
            .wait_connected(self.session.io.clone().lock_owned())
            .await?;
        Ok((guard, self.with_active(select)?))
    }

    /// 并发清空实时未读数据与快照。临近提交时复核取消，返回丢弃的逻辑未读字节数。
    pub fn clear(self) -> Result<usize, IoError> {
        let (delivery, ring) = self
            .with_active(|active| (active.state.delivery.clone(), active.state.buffer.clone()))?;
        delivery
            .lock()
            .unwrap()
            .clear(&ring, || self.stopped())
            .ok_or_else(|| {
                let code = if self.cancel.is_cancelled() {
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

    /// 只写不等回复，保留短写和刷新失败的进度。
    pub async fn write(self, data: &[u8]) -> Result<usize, IoError> {
        let (_guard, port) = self.acquire(|active| active.port.clone()).await?;
        self.ensure_writable()?;
        write_locked(&port, data, || self.ensure_writable())
    }
}

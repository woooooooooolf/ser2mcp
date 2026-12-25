//! 每次 I/O 在准备前绑定连接身份。只有获得 I/O 锁并再次验证身份后，才可使用驱动。
use super::*;

/// 有副作用的操作失败时，返回可用于核对的进度。已接受的字节不能假设可重发。
#[derive(Debug, serde::Serialize)]
pub struct IoError {
    /// 可直接展示给调用者的失败信息。
    pub error: String,
    /// 失败阶段，例如 prepare、write、flush、read、reply_write 或 file_read。
    pub stage: &'static str,
    /// 此次操作中驱动已明确接受的字节数，文件发送时为累计输出量。
    pub written: u64,
    /// 已经从上行缓冲取走的原始字节数。
    pub consumed_bytes: usize,
    /// 传输过程中已成功刷新的分片数。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunks: Option<u64>,
    /// 需要续读或核对的快照，未截获数据时省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<SnapshotInfo>>,
}

impl IoError {
    pub(super) fn new(stage: &'static str, error: String) -> Self {
        Self {
            stage,
            error,
            written: 0,
            consumed_bytes: 0,
            chunks: None,
            snapshot: None,
        }
    }

    pub(super) fn read(error: String, written: usize) -> Self {
        let error = if written > 0 {
            format!("{error}（此前驱动已接受 {written} 字节，对端状态未知，请先核对，勿盲目重发）")
        } else {
            error
        };
        Self {
            written: written as u64,
            ..Self::new("read", error)
        }
    }
}

impl From<String> for IoError {
    fn from(error: String) -> Self {
        Self::new("prepare", error)
    }
}

impl From<WriteFailure> for IoError {
    fn from(failure: WriteFailure) -> Self {
        Self {
            written: failure.accepted() as u64,
            ..Self::new(failure.stage(), failure.to_string())
        }
    }
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)
    }
}

impl std::error::Error for IoError {}

/// 一次端口请求。准备文件或排队时只持有身份与中止信号，不延长驱动句柄寿命。
pub struct PortRequest<'a> {
    pub(super) manager: &'a SerialManager,
    pub(super) name: &'a str,
    identity: Arc<AtomicUsize>,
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
            identity: active.closing.clone(),
            interrupt: active.interrupt.clone(),
            status: active.read_error.clone(),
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
            "device_error",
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

    pub(super) fn stopped(&self) -> bool {
        self.cancel.is_cancelled() || self.interrupt.is_cancelled()
    }

    pub(super) fn check(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            Err("请求已取消".into())
        } else if self.interrupt.is_cancelled() {
            Err(format!("端口 {} 正在关闭或已关闭，请求中止", self.name))
        } else {
            Ok(())
        }
    }

    /// 只包裹可安全丢弃的等待。驱动写入开始后须由持锁方负责记录实际进度。
    pub(crate) async fn wait<T>(&self, future: impl Future<Output = T>) -> Result<T, String> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err("请求已取消".into()),
            _ = self.interrupt.cancelled() => Err(format!("端口 {} 正在关闭或已关闭，请求中止",self.name)),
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
    fn with_active<T>(&self, select: impl FnOnce(&ActivePort) -> T) -> Result<T, IoError> {
        let ports = self.manager.ports.lock().unwrap();
        let active = ports.get(self.name).ok_or_else(|| not_open(self.name))?;
        if !Arc::ptr_eq(&self.identity, &active.closing) {
            return Err(session_changed(self.name).into());
        }
        active.ensure_io_allowed()?;
        self.check()?;
        Ok(select(active))
    }

    pub(super) async fn acquire<T>(
        &self,
        select: impl FnOnce(&ActivePort) -> T,
    ) -> Result<(tokio::sync::MutexGuard<'_, ()>, T), IoError> {
        let guard = self.wait_connected(self.manager.io_lock.lock()).await?;
        Ok((guard, self.with_active(select)?))
    }

    /// 并发清空实时未读数据与快照。临近提交时复核取消，返回丢弃的逻辑未读字节数。
    pub fn clear(self) -> Result<usize, IoError> {
        let (delivery, ring) =
            self.with_active(|active| (active.delivery.clone(), active.buffer.clone()))?;
        delivery.lock().unwrap().clear(&ring, || self.stopped())
    }

    /// 只写不等回复，保留短写和刷新失败的进度。
    pub async fn write(self, data: &[u8]) -> Result<usize, IoError> {
        let (_guard, port) = self.acquire(|active| active.port.clone()).await?;
        self.ensure_writable()?;
        Ok(write_locked(&port, data, || self.stop_writing())?)
    }
}

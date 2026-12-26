//! 端口的打开、重配置和关闭。驱动操作期间避免持有全局端口表锁。
use super::*;
use std::sync::Weak;

#[derive(Clone, Copy)]
pub(super) enum Transition {
    Opening,
    Closing,
}

/// 只占用名字，不把表锁带入 open、读线程启动、join 或驱动析构。
/// 无论驱动失败、任务取消还是异常退出，释放的总是本次占用。
struct Reservation {
    registry: Weak<Mutex<Registry>>,
    name: String,
    armed: bool,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.armed
            && let Some(registry) = self.registry.upgrade()
        {
            registry.lock().unwrap().transitions.remove(&self.name);
        }
    }
}

impl Reservation {
    fn new(
        manager: &SerialManager,
        registry: &mut Registry,
        name: &str,
        phase: Transition,
    ) -> Self {
        let old = registry.transitions.insert(name.to_owned(), phase);
        debug_assert!(old.is_none());
        Self {
            registry: Arc::downgrade(&manager.registry),
            name: name.to_owned(),
            armed: true,
        }
    }

    fn open(
        mut self,
        cancel: &CancellationToken,
        prepare: impl FnOnce(&str, &CancellationToken) -> Result<ActivePort, IoError>,
    ) -> Result<AvailableInfo, IoError> {
        check_open(cancel)?;
        let active = prepare(&self.name, cancel)?;
        let opened = active.state.snapshot();
        let registry = self.registry.upgrade().ok_or_else(open_cancelled)?;
        let mut table = registry.lock().unwrap();
        // 只有这里能发布连接。准备期间取消的请求在阻塞线程回收全部资源。
        check_open(cancel)?;
        let std::collections::hash_map::Entry::Vacant(entry) =
            table.active.entry(self.name.clone())
        else {
            return Err(already_open(&self.name));
        };
        entry.insert(active);
        table.transitions.remove(&self.name);
        self.armed = false;
        Ok(opened)
    }
}

#[derive(Default)]
pub(crate) struct PortConfigPatch {
    pub baudrate: Option<u32>,
    pub data_bits: Option<DataBits>,
    pub parity: Option<Parity>,
    pub stop_bits: Option<StopBits>,
    pub flow_control: Option<FlowControl>,
    pub read_timeout_ms: Option<u64>,
}

fn configure_error(field: &str, message: String) -> IoError {
    IoError::new(
        ErrorCode::ConfigureFailed,
        ErrorStage::Configure,
        format!("{message}，配置可能已部分生效，请用 uart_available 核对"),
    )
    .with_field(field)
}

// 清除输入是打开后的附加请求。驱动不支持时仍允许连接，但应显式披露旧输入的风险。
pub(super) fn discard_input(port: &dyn SerialPort, requested: bool) -> Option<Result<(), String>> {
    requested.then(|| {
        port.clear(serialport::ClearBuffer::Input)
            .map_err(|e| e.to_string())
    })
}

fn already_open(name: &str) -> IoError {
    IoError::new(
        ErrorCode::PortAlreadyOpen,
        ErrorStage::Open,
        format!("端口 {name} 已打开，请先调用 uart_close"),
    )
    .with_field("port")
}

impl PortConfigPatch {
    fn apply(
        self,
        port: &mut dyn Driver,
        config: &mut PortConfig,
        control: &RequestControl,
    ) -> Result<(), IoError> {
        // 一个配置补丁可能包含多次系统调用。停止时保留成功项，不再提交剩余字段。
        let check = |field| {
            control.ensure_writable().map_err(|mut error| {
                error
                    .message
                    .push_str("，配置可能已部分生效，请用 uart_available 核对");
                error.at(ErrorStage::Configure).with_field(field)
            })
        };
        if let Some(v) = self.baudrate {
            check("baudrate")?;
            port.set_baud_rate(v)
                .map_err(|e| configure_error("baudrate", format!("设置波特率失败: {e}")))?;
            config.baudrate = v;
        }
        if let Some(v) = self.data_bits {
            check("data_bits")?;
            port.set_data_bits(v)
                .map_err(|e| configure_error("data_bits", format!("设置数据位失败: {e}")))?;
            config.data_bits = v;
        }
        if let Some(v) = self.parity {
            check("parity")?;
            port.set_parity(v)
                .map_err(|e| configure_error("parity", format!("设置校验位失败: {e}")))?;
            config.parity = v;
        }
        if let Some(v) = self.stop_bits {
            check("stop_bits")?;
            port.set_stop_bits(v)
                .map_err(|e| configure_error("stop_bits", format!("设置停止位失败: {e}")))?;
            config.stop_bits = v;
        }
        if let Some(v) = self.flow_control {
            check("flow_control")?;
            port.set_flow_control(v)
                .map_err(|e| configure_error("flow_control", format!("设置流控失败: {e}")))?;
            config.flow_control = v;
        }
        if let Some(v) = self.read_timeout_ms {
            check("read_timeout_ms")?;
            port.set_driver_timeout(v).map_err(|e| {
                configure_error("read_timeout_ms", format!("设置驱动超时失败: {e}"))
            })?;
            config.read_timeout_ms = v;
        }

        Ok(())
    }
}

/// 每个等待关闭的请求单独持有一份，超时、取消或 Future 被丢弃时只移除自己的标志。
struct CloseClaim(Arc<SessionQueue>);
impl Drop for CloseClaim {
    fn drop(&mut self) {
        self.0.closing.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SerialManager {
    /// 打开串口并启动事件驱动读线程。同一端口重复打开会报错（先 close 再 open）。
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &self,
        port_name: &str,
        baudrate: u32,
        data_bits: DataBits,
        parity: Parity,
        stop_bits: StopBits,
        flow_control: FlowControl,
        read_timeout_ms: u64,
        buffer_size: usize,
        discard_on_open: bool,
    ) -> Result<(), IoError> {
        let config = PortConfig {
            baudrate,
            data_bits,
            parity,
            stop_bits,
            flow_control,
            read_timeout_ms,
            buffer_size,
        };
        self.reserve_open(port_name)?
            .open(&CancellationToken::new(), |name, cancel| {
                prepare_port(name, config, discard_on_open, cancel)
            })
            .map(drop)
    }

    fn reserve_open(&self, name: &str) -> Result<Reservation, IoError> {
        let mut table = self.registry.lock().unwrap();
        match table.transitions.get(name) {
            Some(Transition::Opening) => {
                return Err(IoError::new(
                    ErrorCode::PortAlreadyOpen,
                    ErrorStage::Open,
                    format!("端口 {name} 正在打开"),
                )
                .with_field("port"));
            }
            Some(Transition::Closing) => return Err(table.unavailable(name).at(ErrorStage::Open)),
            None => {}
        }
        if let Some(active) = table.active.get(name) {
            active
                .ensure_io_allowed()
                .map_err(|e| e.at(ErrorStage::Open))?;
            return Err(already_open(name));
        }
        Ok(Reservation::new(
            self,
            &mut table,
            name,
            Transition::Opening,
        ))
    }

    /// 异步打开指定配置的串口。准备期间取消不会注册连接，驱动调用需自行返回。
    pub async fn open_configured(
        &self,
        name: &str,
        config: PortConfig,
        discard_on_open: bool,
        cancel: CancellationToken,
    ) -> Result<AvailableInfo, IoError> {
        self.open_with(name, cancel, move |name, cancel| {
            prepare_port(name, config, discard_on_open, cancel)
        })
        .await
    }

    pub(super) async fn open_with(
        &self,
        name: &str,
        cancel: CancellationToken,
        prepare: impl FnOnce(&str, &CancellationToken) -> Result<ActivePort, IoError> + Send + 'static,
    ) -> Result<AvailableInfo, IoError> {
        let slot = self.reserve_open(name)?;
        let token = cancel.child_token();
        let abort = token.clone().drop_guard();
        let result = blocking(ErrorStage::Open, move || slot.open(&token, prepare)).await;
        abort.disarm();
        result
    }
}

fn open_cancelled() -> IoError {
    IoError::new(ErrorCode::Cancelled, ErrorStage::Open, "打开已取消")
}

fn check_open(cancel: &CancellationToken) -> Result<(), IoError> {
    if cancel.is_cancelled() {
        Err(open_cancelled())
    } else {
        Ok(())
    }
}

fn prepare_port(
    port_name: &str,
    config: PortConfig,
    discard_on_open: bool,
    cancel: &CancellationToken,
) -> Result<ActivePort, IoError> {
    let builder = serialport::new(port_name, config.baudrate);
    // 用 open_native() 拿到具体端口类型（TTYPort/COMPort），
    // 以便为事件驱动/非阻塞读线程提供底层 fd/句柄。
    let native = builder
        .data_bits(config.data_bits)
        .parity(config.parity)
        .stop_bits(config.stop_bits)
        .flow_control(config.flow_control)
        .timeout(Duration::from_millis(config.read_timeout_ms))
        .open_native()
        .map_err(|e| {
            IoError::new(
                ErrorCode::OpenFailed,
                ErrorStage::Open,
                format!("打开 {port_name} 失败: {e}"),
            )
        })?;

    check_open(cancel)?;
    #[cfg(windows)]
    let native = {
        let mut native = native;
        native
            .set_driver_timeout(config.read_timeout_ms)
            .map_err(|e| {
                IoError::new(
                    ErrorCode::OpenFailed,
                    ErrorStage::Open,
                    format!("配置读写超时失败: {e}"),
                )
                .with_field("read_timeout_ms")
            })?;
        native
    };
    let reader_native = native.try_clone_native().map_err(|e| {
        IoError::new(
            ErrorCode::OpenFailed,
            ErrorStage::Open,
            format!("克隆串口读句柄失败: {e}"),
        )
    })?;
    check_open(cancel)?;
    let discard = discard_input(&native, discard_on_open);
    if let Some(Err(error)) = &discard {
        tracing::warn!(port=%port_name,"打开时清除输入缓冲失败: {error}");
    }
    let port = Arc::new(Mutex::new(Box::new(native) as Box<dyn Driver>));
    let buffer = RingBuf::new(config.buffer_size);
    let read_error = ReaderStatus::default();
    check_open(cancel)?;
    let reader =
        ReaderThread::start(reader_native, buffer.clone(), read_error.clone()).map_err(|e| {
            IoError::new(
                ErrorCode::OpenFailed,
                ErrorStage::Open,
                format!("启动读线程失败: {e}"),
            )
        })?;
    let state = PortState {
        config: Arc::new(Mutex::new(config)),
        port_name: port_name.to_owned(),
        buffer,
        discard,
        read_error,
        delivery: Default::default(),
        send: Arc::new(SendState::new()),
    };
    Ok(ActivePort {
        port,
        _reader: Some(reader),
        state,
        session: Default::default(),
        interrupt: CancellationToken::new(),
    })
}

impl PortRequest<'_> {
    /// 运行时重配置（仅更新传入的项）。
    #[allow(clippy::too_many_arguments)]
    pub async fn configure(
        self,
        baudrate: Option<u32>,
        data_bits: Option<DataBits>,
        parity: Option<Parity>,
        stop_bits: Option<StopBits>,
        flow_control: Option<FlowControl>,
        read_timeout_ms: Option<u64>,
    ) -> Result<(), IoError> {
        self.configure_patch(PortConfigPatch {
            baudrate,
            data_bits,
            parity,
            stop_bits,
            flow_control,
            read_timeout_ms,
        })
        .await
        .map(drop)
    }

    pub(crate) async fn configure_patch(
        self,
        patch: PortConfigPatch,
    ) -> Result<AvailableInfo, IoError> {
        let op = self
            .acquire(|active| (active.port.clone(), active.state.clone()))
            .await?;
        let (_, info) = op
            .run(ErrorStage::Configure, move |(port, state), control| {
                control
                    .ensure_writable()
                    .map_err(|e| e.at(ErrorStage::Configure))?;
                let mut config = state.config.lock().unwrap().clone();
                let result = patch.apply(port.lock().unwrap().as_mut(), &mut config, control);
                // 驱动逐个设置字段，后续失败或外层被丢弃时仍须发布已生效值。
                *state.config.lock().unwrap() = config;
                result?;
                Ok(state.snapshot())
            })
            .await?;
        Ok(info)
    }
}

impl SerialManager {
    /// 关闭目标连接。如有进行中的文件发送，先请求取消并等待其退出（至多 30 秒）。
    pub async fn close(&self, port_name: &str) -> Result<(), IoError> {
        self.close_cancellable(port_name, CancellationToken::new())
            .await
    }

    /// 等待发送或队列期间允许中止关闭。摘除连接后，即使取消也必须完成资源回收。
    pub async fn close_cancellable(
        &self,
        name: &str,
        cancel: CancellationToken,
    ) -> Result<(), IoError> {
        let (closed, slot) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(close_cancelled()),
            result = self.detach(name, &cancel) => result?,
        };
        // 摘除后不可撤销。即使调用方丢弃 Future，仍要等旧读线程和写句柄都释放才允许重开。
        blocking(ErrorStage::Close, move || {
            drop(closed);
            drop(slot);
            Ok(())
        })
        .await
    }

    async fn detach(
        &self,
        port_name: &str,
        cancel: &CancellationToken,
    ) -> Result<(ActivePort, Reservation), IoError> {
        let (claim, send, interrupt) = {
            let mut ports = self.registry.lock().unwrap();
            if cancel.is_cancelled() {
                return Err(close_cancelled());
            }
            let Some(active) = ports.active.get_mut(port_name) else {
                return Err(ports.unavailable(port_name).at(ErrorStage::Close));
            };
            let first = active.session.closing.fetch_add(1, Ordering::SeqCst) == 0;
            let interrupt = first.then(|| std::mem::take(&mut active.interrupt));
            (
                CloseClaim(active.session.clone()),
                active.state.send.clone(),
                interrupt,
            )
        };
        // 可能同时唤醒多个等待者，不在端口表临界区内执行。撤销 close 也不会复活旧请求。
        if let Some(interrupt) = interrupt {
            interrupt.cancel();
        }
        if send.is_active() {
            send.cancel();
            tokio::time::timeout(Duration::from_secs(30), send.wait_done())
                .await
                .map_err(|_| {
                    IoError::new(
                        ErrorCode::CloseTimeout,
                        ErrorStage::Close,
                        format!("端口 {port_name} 的文件发送未在 30s 内退出，关闭中止"),
                    )
                })?;
        }
        let _guard = claim.0.io.lock().await;
        let mut ports = self.registry.lock().unwrap();
        let active = ports
            .active
            .get(port_name)
            .ok_or_else(|| ports.unavailable(port_name).at(ErrorStage::Close))?;
        if !Arc::ptr_eq(&active.session, &claim.0) {
            return Err(session_changed(port_name).at(ErrorStage::Close));
        }
        if cancel.is_cancelled() {
            return Err(close_cancelled());
        }
        let closed = ports
            .active
            .remove(port_name)
            .expect("在同一表锁内已核实连接");
        let slot = Reservation::new(self, &mut ports, port_name, Transition::Closing);
        Ok((closed, slot))
    }
}

fn close_cancelled() -> IoError {
    IoError::new(ErrorCode::Cancelled, ErrorStage::Close, "关闭请求已取消")
}

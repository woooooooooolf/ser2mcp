//! 端口的打开、重配置和关闭。驱动操作期间避免持有全局端口表锁。
use super::*;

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
        port: &mut dyn SerialPort,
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
            port.set_timeout(Duration::from_millis(v))
                .map_err(|e| configure_error("read_timeout_ms", format!("设置读超时失败: {e}")))?;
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
        self.open_configured(
            port_name,
            PortConfig {
                baudrate,
                data_bits,
                parity,
                stop_bits,
                flow_control,
                read_timeout_ms,
                buffer_size,
            },
            discard_on_open,
        )
        .map(drop)
    }

    pub(crate) fn open_configured(
        &self,
        port_name: &str,
        config: PortConfig,
        discard_on_open: bool,
    ) -> Result<AvailableInfo, IoError> {
        // 同一端口重复打开会报错，避免误覆盖其它会话。
        if self.ports.lock().unwrap().contains_key(port_name) {
            return Err(already_open(port_name));
        }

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

        let reader_native = native.try_clone_native().map_err(|e| {
            IoError::new(
                ErrorCode::OpenFailed,
                ErrorStage::Open,
                format!("克隆串口读句柄失败: {e}"),
            )
        })?;
        let discard = discard_input(&native, discard_on_open);
        if let Some(Err(error)) = &discard {
            tracing::warn!(port=%port_name,"打开时清除输入缓冲失败: {error}");
        }
        let port = Arc::new(Mutex::new(Box::new(native) as Box<dyn SerialPort>));
        let buffer = RingBuf::new(config.buffer_size);
        let read_error = ReaderStatus::default();
        let reader = ReaderThread::start(reader_native, buffer.clone(), read_error.clone())
            .map_err(|e| {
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
        let opened = state.snapshot();
        let mut ports = self.ports.lock().unwrap();
        let std::collections::hash_map::Entry::Vacant(entry) = ports.entry(port_name.to_owned())
        else {
            return Err(already_open(port_name));
        };
        entry.insert(ActivePort {
            port,
            _reader: Some(reader),
            state,
            session: Default::default(),
            interrupt: CancellationToken::new(),
        });
        Ok(opened)
    }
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
        let (claim, send, interrupt) = {
            let mut ports = self.ports.lock().unwrap();
            let active = ports
                .get_mut(port_name)
                .ok_or_else(|| not_open(port_name).at(ErrorStage::Close))?;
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
        let mut ports = self.ports.lock().unwrap();
        let active = ports
            .get(port_name)
            .ok_or_else(|| not_open(port_name).at(ErrorStage::Close))?;
        if !Arc::ptr_eq(&active.session, &claim.0) {
            return Err(session_changed(port_name).at(ErrorStage::Close));
        }
        let closed = ports.remove(port_name);
        drop(ports);
        // 停止读线程并 join 时不持端口表锁。
        drop(closed);
        Ok(())
    }
}

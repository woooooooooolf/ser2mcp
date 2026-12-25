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

impl PortConfigPatch {
    pub(crate) fn into_config(self, buffer_size: usize) -> PortConfig {
        let defaults = PortConfig::default();
        PortConfig {
            baudrate: self.baudrate.unwrap_or(defaults.baudrate),
            data_bits: self.data_bits.unwrap_or(defaults.data_bits),
            parity: self.parity.unwrap_or(defaults.parity),
            stop_bits: self.stop_bits.unwrap_or(defaults.stop_bits),
            flow_control: self.flow_control.unwrap_or(defaults.flow_control),
            read_timeout_ms: self.read_timeout_ms.unwrap_or(defaults.read_timeout_ms),
            buffer_size,
        }
    }

    fn apply(self, port: &mut dyn SerialPort, config: &mut PortConfig) -> Result<(), String> {
        if let Some(v) = self.baudrate {
            port.set_baud_rate(v)
                .map_err(|e| format!("设置波特率失败: {e}"))?;
            config.baudrate = v;
        }
        if let Some(v) = self.data_bits {
            port.set_data_bits(v)
                .map_err(|e| format!("设置数据位失败: {e}"))?;
            config.data_bits = v;
        }
        if let Some(v) = self.parity {
            port.set_parity(v)
                .map_err(|e| format!("设置校验位失败: {e}"))?;
            config.parity = v;
        }
        if let Some(v) = self.stop_bits {
            port.set_stop_bits(v)
                .map_err(|e| format!("设置停止位失败: {e}"))?;
            config.stop_bits = v;
        }
        if let Some(v) = self.flow_control {
            port.set_flow_control(v)
                .map_err(|e| format!("设置流控失败: {e}"))?;
            config.flow_control = v;
        }
        if let Some(v) = self.read_timeout_ms {
            port.set_timeout(Duration::from_millis(v))
                .map_err(|e| format!("设置读超时失败: {e}"))?;
            config.read_timeout_ms = v;
        }

        Ok(())
    }
}

/// 每个等待关闭的请求单独持有一份，超时、取消或 Future 被丢弃时只移除自己的标志。
struct CloseClaim(Arc<AtomicUsize>);
impl Drop for CloseClaim {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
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
    ) -> Result<(), String> {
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
    }

    pub(crate) fn open_configured(
        &self,
        port_name: &str,
        config: PortConfig,
        discard_on_open: bool,
    ) -> Result<(), String> {
        // 同一端口重复打开会报错，避免误覆盖其它会话。
        if self.ports.lock().unwrap().contains_key(port_name) {
            return Err(format!("端口 {port_name} 已打开，请先调用 uart_close"));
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
            .map_err(|e| format!("打开 {port_name} 失败: {e}"))?;

        let reader_native = native
            .try_clone_native()
            .map_err(|e| format!("克隆串口读句柄失败: {e}"))?;
        let port = Arc::new(Mutex::new(Box::new(native) as Box<dyn SerialPort>));
        if discard_on_open {
            let guard = port.lock().unwrap();
            if let Err(e) = guard.clear(serialport::ClearBuffer::Input) {
                tracing::warn!(port=%port_name,"打开时清除输入缓冲失败: {e}");
            }
        }

        let buffer = RingBuf::new(config.buffer_size);
        let read_error = ReaderStatus::default();
        let reader = ReaderThread::start(reader_native, buffer.clone(), read_error.clone())
            .map_err(|e| format!("启动读线程失败: {e}"))?;
        let mut ports = self.ports.lock().unwrap();
        if ports.contains_key(port_name) {
            return Err(format!("端口 {port_name} 已打开，请先调用 uart_close"));
        }
        ports.insert(
            port_name.to_owned(),
            ActivePort {
                port,
                config,
                port_name: port_name.to_owned(),
                buffer,
                _reader: Some(reader),
                read_error,
                delivery: Default::default(),
                send: Arc::new(SendState::new()),
                closing: Arc::new(AtomicUsize::new(0)),
                interrupt: CancellationToken::new(),
            },
        );
        Ok(())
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
    }

    pub(crate) async fn configure_patch(self, patch: PortConfigPatch) -> Result<(), IoError> {
        let (_guard, (port, mut config)) = self
            .acquire(|active| (active.port.clone(), active.config.clone()))
            .await?;
        self.ensure_writable()?;
        let result = patch.apply(port.lock().unwrap().as_mut(), &mut config);
        // 驱动逐个设置字段，后续失败时仍发布已生效值。io_lock 保证期间连接不会被移除。
        if let Some(active) = self.manager.ports.lock().unwrap().get_mut(self.name) {
            active.config = config;
        }
        result.map_err(|e| {
            IoError::new(
                "configure",
                format!("{e}，配置可能已部分生效，请用 uart_available 核对"),
            )
        })
    }
}

impl SerialManager {
    /// 关闭目标连接。如有进行中的文件发送，先请求取消并等待其退出（至多 30 秒）。
    pub async fn close(&self, port_name: &str) -> Result<(), String> {
        let (claim, send) = {
            let mut ports = self.ports.lock().unwrap();
            let active = ports
                .get_mut(port_name)
                .ok_or_else(|| not_open(port_name))?;
            if active.closing.fetch_add(1, Ordering::SeqCst) == 0 {
                // 即使 close 自身被取消，已经中止的旧请求也不能重新生效。
                std::mem::take(&mut active.interrupt).cancel();
            }
            (CloseClaim(active.closing.clone()), active.send.clone())
        };
        if send.is_active() {
            send.cancel();
            tokio::time::timeout(Duration::from_secs(30), send.wait_done())
                .await
                .map_err(|_| format!("端口 {port_name} 的文件发送未在 30s 内退出，关闭中止"))?;
        }
        let _guard = self.io_lock.lock().await;
        let mut ports = self.ports.lock().unwrap();
        let active = ports.get(port_name).ok_or_else(|| not_open(port_name))?;
        if !Arc::ptr_eq(&active.closing, &claim.0) {
            return Err(session_changed(port_name));
        }
        let closed = ports.remove(port_name);
        drop(ports);
        // 停止读线程并 join 时不持端口表锁。
        drop(closed);
        Ok(())
    }
}

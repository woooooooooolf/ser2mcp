//! 事件驱动/非阻塞读线程（平台适配层）。
//!
//! 目标：用非阻塞/事件驱动读取替代“固定超时阻塞读”，避免 USB 转串口驱动
//! 按读超时边界成批交付数据带来的额外延迟（该现象实测于手头的 CH340 / CP210x）。
//!
//! 平台差异（因此需要适配层，无法三平台共用同一实现）：
//! - Unix（Linux / macOS）：`serialport::TTYPort` 暴露 fd，可用 `poll(2)` 做真正的
//!   事件驱动等待（无轮询开销），并用自建管道（self-pipe）唤醒停止。
//! - Windows：`serialport` 以非 OVERLAPPED 句柄打开 COM 口（`FILE_ATTRIBUTE_NORMAL`、
//!   share=0），无法在上层使用可中断的 `WaitCommEvent`（overlapped 需要 OVERLAPPED
//!   句柄；blocking 版无法在关闭时被干净地打断）。因此采用非阻塞模型：短等待 +
//!   `bytes_to_read()` 门控，仅在确有数据时才调用 `read()`，并配合
//!   `timeBeginPeriod(1)` 获得毫秒级唤醒粒度。

use std::io;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
#[cfg(windows)]
use std::time::Duration;

use serialport::SerialPort;
use tokio_util::sync::CancellationToken;

use crate::ring::RingBuf;

/// 单次读取块大小。
const READ_CHUNK: usize = 4096;
/// 读线程独立读超时（仅 Windows 生效）：读线程仅在 `bytes_to_read() > 0` 时
/// `read()`，正常应立即返回；此超时仅作为竞态兜底（如 `ClearCommError` 计数
/// 与实际 `ReadFile` 之间的窗口），避免 `read()` 阻塞用户配置的
/// `read_timeout_ms`（默认 500ms）而在环形缓冲写入上制造超过 idle 判定的空洞。
#[cfg(windows)]
const READER_READ_TIMEOUT_MS: u64 = 100;

#[cfg(unix)]
pub(crate) type NativePort = serialport::TTYPort;
#[cfg(windows)]
pub(crate) type NativePort = serialport::COMPort;

/// 一次打开对应一个状态。先记录首个错误再通知所有等待者，后加入者也能立即观察。
#[derive(Clone, Default)]
pub(crate) struct ReaderStatus {
    error: Arc<OnceLock<String>>,
    failed: CancellationToken,
}

impl ReaderStatus {
    // Unix 同时报告可读和挂断时，先阻止写入与自动回复，再排空仍可读的尾部。
    // 所有尾字节入环后才发送完成通知。其它错误直接完成。
    #[cfg(any(unix, test))]
    pub(crate) fn begin_hangup(&self) {
        let _ = self.error.set("串口已挂断".into());
    }

    pub(crate) fn fail(&self, error: String) {
        let _ = self.error.set(error);
        self.failed.cancel();
    }

    pub(crate) fn draining(&self) -> bool {
        self.is_failed() && !self.failed.is_cancelled()
    }

    /// 调用方必须先采集读线程状态、再查询活动缓冲。这样已观察到排尾完成时，
    /// 同一次返回的未读量一定包含读线程最后一次写入。
    pub(crate) fn snapshot(&self) -> (Option<String>, bool) {
        let error = self.error();
        let draining = error.is_some() && !self.failed.is_cancelled();
        (error, draining)
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.get().cloned()
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.error.get().is_some()
    }

    pub(crate) async fn failed(&self) {
        self.failed.cancelled().await;
    }

    fn run(&self, read: impl FnOnce() -> Option<String>) {
        // 异常退出也需唤醒等待者。仅记录状态，随后继续展开，由 join 报告线程异常。
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)) {
            Ok(None) if self.is_failed() => self.failed.cancel(),
            Ok(None) => {}
            Ok(Some(error)) => self.fail(error),
            Err(payload) => {
                self.fail("串口读线程异常退出".into());
                std::panic::resume_unwind(payload);
            }
        }
    }
}

/// 随端口一起回收，显式关闭、重复打开失败和管理器销毁走相同路径。
pub(crate) struct ReaderThread {
    stop: ReaderStop,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ReaderThread {
    pub(crate) fn start(
        port: NativePort,
        buffer: Arc<RingBuf>,
        status: ReaderStatus,
    ) -> io::Result<Self> {
        let (reader, stop) = EventReader::new(port, buffer, Arc::new(AtomicBool::new(false)))?;
        let handle = std::thread::Builder::new()
            .name("ser2mcp-reader".into())
            .spawn(move || status.run(|| reader.run(&status)))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for ReaderThread {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(handle) = self.handle.take() {
            // Windows 的 park_timeout 可能刚开始休眠。先置停止标志再唤醒，
            // 也覆盖读线程检查完标志、尚未进入 park 的窗口。
            #[cfg(windows)]
            handle.thread().unpark();
            if handle.join().is_err() {
                tracing::warn!("串口读线程异常退出");
            }
        }
    }
}

/// 读线程停止令牌：调用 [`ReaderStop::signal`] 可中断事件等待并让读线程尽快退出。
pub(crate) struct ReaderStop {
    imp: imp::Stop,
    flag: Arc<AtomicBool>,
}

impl ReaderStop {
    pub(crate) fn signal(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.imp.signal();
    }
}

/// 事件驱动/非阻塞读线程：串口 → 环形缓冲。
pub(crate) struct EventReader {
    port: NativePort,
    waiter: imp::Waiter,
    buffer: Arc<RingBuf>,
    stop: Arc<AtomicBool>,
    chunk: [u8; READ_CHUNK],
}

impl EventReader {
    /// 创建读线程与停止令牌。`port` 应为独立克隆的串口句柄。
    pub(crate) fn new(
        port: NativePort,
        buffer: Arc<RingBuf>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<(Self, ReaderStop)> {
        // Windows：为读线程句柄设置独立短读超时（见 READER_READ_TIMEOUT_MS）。
        // Unix 读线程走 poll(2) 事件驱动，无阻塞读超时问题，保持不动。
        #[cfg(windows)]
        let mut port = port;
        #[cfg(windows)]
        port.set_timeout(Duration::from_millis(READER_READ_TIMEOUT_MS))?;
        let (waiter, stop_imp) = imp::Waiter::new(&port)?;
        Ok((
            Self {
                port,
                waiter,
                buffer,
                stop: stop.clone(),
                chunk: [0u8; READ_CHUNK],
            },
            ReaderStop {
                imp: stop_imp,
                flag: stop,
            },
        ))
    }

    /// 运行读循环，返回致命错误（正常停止返回 `None`）。
    pub(crate) fn run(mut self, _status: &ReaderStatus) -> Option<String> {
        // Windows：提升进程定时器分辨率，使短等待达到毫秒级。
        let _timer = imp::TimerGuard::acquire();

        loop {
            if self.stop.load(Ordering::Relaxed) {
                return None;
            }
            match self.waiter.wait() {
                Ok(true) => {}
                // 收到停止信号（Unix 自建管道）：回到循环顶部，由 stop 标志决定退出。
                Ok(false) => continue,
                Err(e) => return Some(format!("等待串口事件失败: {e}")),
            }
            #[cfg(unix)]
            if self.waiter.disconnected {
                _status.begin_hangup();
            }
            // 数据可用：仅在确有数据时才 read()，并排空到空为止。
            loop {
                if self.stop.load(Ordering::Relaxed) {
                    return None;
                }
                match self.port.bytes_to_read() {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => return Some(format!("查询串口可读字节数失败: {e}")),
                }
                #[cfg(unix)]
                let result = if self.waiter.disconnected {
                    self.waiter.read_tail(&mut self.chunk)
                } else {
                    self.port.read(&mut self.chunk)
                };
                #[cfg(windows)]
                let result = self.port.read(&mut self.chunk);
                match result {
                    Ok(0) => break,
                    Ok(n) => self.buffer.push(&self.chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e)
                        if e.kind() == io::ErrorKind::TimedOut
                            || e.kind() == io::ErrorKind::WouldBlock =>
                    {
                        break;
                    }
                    Err(e) => return Some(format!("读取串口失败: {e}")),
                }
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    use libc::{POLLERR, POLLHUP, POLLIN, POLLNVAL, pollfd};

    /// Unix 无需调整定时器分辨率。
    pub(crate) struct TimerGuard;

    impl TimerGuard {
        pub(crate) fn acquire() -> Self {
            Self
        }
    }

    /// 停止令牌：向自建管道写入一个字节，唤醒 `poll`。
    pub(crate) struct Stop {
        write_fd: OwnedFd,
    }

    impl Stop {
        pub(crate) fn signal(&self) {
            let byte = [1u8];
            loop {
                // SAFETY: 写端在本次调用期间由 self 持有，byte 至少有一个可读字节。
                let n = unsafe {
                    libc::write(self.write_fd.as_raw_fd(), byte.as_ptr().cast(), byte.len())
                };
                if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }

    /// 事件等待器：`poll` 串口 fd + 停止管道读端。
    pub(crate) struct Waiter {
        read_fd: OwnedFd,
        port_fd: RawFd,
        pub(super) disconnected: bool,
    }

    impl Waiter {
        pub(crate) fn new(port: &impl AsRawFd) -> io::Result<(Self, Stop)> {
            let mut fds = [0 as RawFd; 2];
            // SAFETY: fds 容纳两个返回的描述符，成功后读写端各交给一个 OwnedFd。
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((
                Self {
                    read_fd: unsafe { OwnedFd::from_raw_fd(fds[0]) },
                    // EventReader 持有串口，等待器只在串口有效期间使用描述符。
                    port_fd: port.as_raw_fd(),
                    disconnected: false,
                },
                Stop {
                    write_fd: unsafe { OwnedFd::from_raw_fd(fds[1]) },
                },
            ))
        }

        /// 仅在 poll 同时报出可读和挂断、且驱动仍报告可读字节时尝试读取尾部。
        /// serialport 4.10 的 TTYPort::read 会再次 poll，并将 POLLIN | POLLHUP
        /// 直接判为 BrokenPipe。不能对克隆 fd 设置 O_NONBLOCK，那也会影响写端。
        pub(super) fn read_tail(&self, buf: &mut [u8]) -> io::Result<usize> {
            debug_assert!(self.disconnected);
            // SAFETY: EventReader 持有串口且只有读线程读该 fd，buf 的全部长度均可写。
            let n = unsafe { libc::read(self.port_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }

        /// 返回 `Ok(true)` 表示串口可读；`Ok(false)` 表示收到停止信号。
        pub(crate) fn wait(&mut self) -> io::Result<bool> {
            if self.disconnected {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "串口 fd 已挂断"));
            }
            let mut fds = [
                pollfd {
                    fd: self.port_fd,
                    events: POLLIN,
                    revents: 0,
                },
                pollfd {
                    fd: self.read_fd.as_raw_fd(),
                    events: POLLIN,
                    revents: 0,
                },
            ];
            loop {
                // SAFETY: fds 为两个已初始化的 pollfd，等待期间两个 fd 仍然有效。
                let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if r < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(e);
                }
                break;
            }
            if fds[1].revents & (POLLIN | POLLHUP) != 0 {
                // 停止管道有数据（或已关闭）：停止信号。
                return Ok(false);
            }
            self.disconnected = fds[0].revents & (POLLERR | POLLHUP | POLLNVAL) != 0;
            // 仅在描述符有效且同时出现可读与挂断时排空尾部，下一轮报告挂断。
            // 单独的 POLLERR 不能保证后续 read 不阻塞。
            let readable_hangup =
                fds[0].revents & (POLLIN | POLLHUP | POLLNVAL) == (POLLIN | POLLHUP);
            if self.disconnected && !readable_hangup {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "串口 fd 已挂断"));
            }
            Ok(true)
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    #[test]
    fn poll_drains_readable_pipe_tail_before_reporting_hangup() {
        use std::io::Write;
        let (read, mut write) = std::io::pipe().unwrap();
        let (mut waiter, _stop) = Waiter::new(&read).unwrap();
        write.write_all(b"END").unwrap();
        drop(write);
        assert!(waiter.wait().unwrap());
        assert!(waiter.disconnected);
        let mut buf = [0; 4];
        let n = waiter.read_tail(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"END");
        assert_eq!(waiter.wait().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};

    /// 进程级定时器分辨率守卫：引用计数，首个读者提升到 1ms，末个读者恢复。
    pub(crate) struct TimerGuard;

    static TIMER_REFCNT: OnceLock<Mutex<u32>> = OnceLock::new();

    impl TimerGuard {
        pub(crate) fn acquire() -> Self {
            let mut count = TIMER_REFCNT.get_or_init(|| Mutex::new(0)).lock().unwrap();
            if *count == 0 {
                unsafe {
                    timeBeginPeriod(1);
                }
            }
            *count += 1;
            Self
        }
    }

    impl Drop for TimerGuard {
        fn drop(&mut self) {
            let mut count = TIMER_REFCNT
                .get()
                .expect("TimerGuard 必须先 acquire")
                .lock()
                .unwrap();
            *count -= 1;
            if *count == 0 {
                unsafe {
                    timeEndPeriod(1);
                }
            }
        }
    }

    /// Windows 由停止标志驱动，ReaderThread 回收时用线程句柄唤醒 park。
    pub(crate) struct Stop;

    impl Stop {
        pub(crate) fn signal(&self) {}
    }

    /// 等待器：毫秒级短等待（配合 `timeBeginPeriod`），由调用方检查 stop 标志。
    pub(crate) struct Waiter;

    impl Waiter {
        pub(crate) fn new(_port: &super::NativePort) -> io::Result<(Self, Stop)> {
            Ok((Self, Stop))
        }

        pub(crate) fn wait(&mut self) -> io::Result<bool> {
            std::thread::park_timeout(Duration::from_millis(1));
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn reader_failure_wakes_all_waiters_and_preserves_first_error() {
        let status = ReaderStatus::default();
        status.run(|| None);
        assert!(!status.is_failed());
        let a = status.clone();
        let b = status.clone();
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(biased; a.failed(), b.failed(), async {
                status.run(|| Some("disconnected".into()));
                status.fail("later".into());
            });
            status.failed().await;
        })
        .await
        .unwrap();
        assert_eq!(b.error().as_deref(), Some("disconnected"));
    }

    #[test]
    fn reader_panic_is_published_and_propagated() {
        let status = ReaderStatus::default();
        let worker = status.clone();
        let joined = std::thread::spawn(move || worker.run(|| panic!("mock failure"))).join();
        assert!(joined.is_err());
        assert!(status.is_failed());
    }
}

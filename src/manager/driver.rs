//! 串口超时属于驱动状态。Windows 的读写句柄来自 DuplicateHandle，
//! 必须一起提交两组超时；不能对副本调用会同时改写两组常量的 set_timeout。
use super::*;

pub(super) trait Driver: SerialPort {
    fn set_driver_timeout(&mut self, ms: u64) -> std::io::Result<()> {
        self.set_timeout(Duration::from_millis(ms))
            .map_err(Into::into)
    }

    #[cfg(all(windows, test))]
    fn actual_timeouts(&self) -> windows_sys::Win32::Devices::Communication::COMMTIMEOUTS {
        unreachable!("模拟驱动没有原生句柄")
    }
}

#[cfg(unix)]
impl Driver for crate::reader::NativePort {}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Devices::Communication::{COMMTIMEOUTS, SetCommTimeouts};

    fn timeouts(ms: u64) -> COMMTIMEOUTS {
        // 非重叠读在查询到可读数据后进行，最多额外等待 100 ms。
        // 0 使用 Windows 的立即读模式，写总超时为 0 表示不设写总时限。
        let read = ms.min(100) as u32;
        COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: if read == 0 { 0 } else { u32::MAX },
            ReadTotalTimeoutConstant: read,
            WriteTotalTimeoutMultiplier: 0,
            WriteTotalTimeoutConstant: ms.min(u64::from(u32::MAX - 1)) as u32,
        }
    }

    impl Driver for crate::reader::NativePort {
        fn set_driver_timeout(&mut self, ms: u64) -> std::io::Result<()> {
            // SAFETY: self 借用期间 COM 句柄有效，结构体所有字段已初始化，系统同步读取。
            if unsafe { SetCommTimeouts(self.as_raw_handle(), &timeouts(ms)) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        #[cfg(test)]
        fn actual_timeouts(&self) -> COMMTIMEOUTS {
            use windows_sys::Win32::Devices::Communication::GetCommTimeouts;
            let mut timeouts = COMMTIMEOUTS::default();
            // SAFETY: 句柄由 self 持有，输出指针指向当前栈帧内完整的结构体。
            assert_ne!(
                unsafe { GetCommTimeouts(self.as_raw_handle(), &mut timeouts) },
                0
            );
            timeouts
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn check(actual: COMMTIMEOUTS, ms: u32) {
            assert_eq!(actual.ReadIntervalTimeout, u32::MAX);
            assert_eq!(
                actual.ReadTotalTimeoutMultiplier,
                if ms == 0 { 0 } else { u32::MAX }
            );
            assert_eq!(actual.ReadTotalTimeoutConstant, ms.min(100));
            assert_eq!(actual.WriteTotalTimeoutMultiplier, 0);
            assert_eq!(actual.WriteTotalTimeoutConstant, ms);
        }

        #[test]
        fn timeout_values_separate_read_fallback_from_write_duration() {
            for ms in [0, 1, 99, 100, 101, 500, 300_000] {
                check(timeouts(ms.into()), ms);
            }
        }

        #[tokio::test]
        #[ignore = "仅使用显式授权的 SER2MCP_LOOPBACK_PORT 检查真实驱动超时"]
        async fn native_timeouts_follow_open_and_reconfiguration() {
            let port = std::env::var("SER2MCP_LOOPBACK_PORT").expect("未指定回环串口");
            let m = SerialManager::new();
            for initial in [500, 0, 25] {
                let config = PortConfig {
                    read_timeout_ms: initial,
                    ..PortConfig::default()
                };
                m.open_configured(&port, config, true, Default::default())
                    .await
                    .unwrap();
                for value in [None, Some(250), Some(37), Some(0), Some(5000)] {
                    if value.is_some() {
                        m.request(&port, Default::default())
                            .unwrap()
                            .configure(None, None, None, None, None, value)
                            .await
                            .unwrap();
                    }
                    let ms = value.unwrap_or(initial);
                    assert_eq!(m.available(&port).read_timeout_ms, Some(ms));
                    let handle = m.registry.lock().unwrap().active[&port].port.clone();
                    let actual = handle.lock().unwrap().actual_timeouts();
                    println!(
                        "configured={ms} read={} write={}",
                        actual.ReadTotalTimeoutConstant, actual.WriteTotalTimeoutConstant
                    );
                    check(actual, ms as u32);
                }
                m.close(&port).await.unwrap();
            }
        }
    }
}

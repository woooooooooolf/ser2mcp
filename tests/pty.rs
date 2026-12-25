//! Linux 上使用内核伪终端检查真实 poll、读线程、句柄回收和挂断。
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::time::Duration;

use ser2mcp::manager::{ExpectOptions, MatchScope, PortConfig, SerialManager};
use serialport::{SerialPort, TTYPort};

fn pair() -> (TTYPort, String) {
    let (mut peer, slave) = TTYPort::pair().unwrap();
    let name = slave.name().unwrap();
    drop(slave);
    peer.set_timeout(Duration::from_secs(2)).unwrap();
    (peer, name)
}

fn open(manager: &SerialManager, name: &str) {
    let config = PortConfig::default();
    manager
        .open(
            name,
            config.baudrate,
            config.data_bits,
            config.parity,
            config.stop_bits,
            config.flow_control,
            config.read_timeout_ms,
            config.buffer_size,
            true,
        )
        .unwrap();
}

#[tokio::test]
async fn pty_utf8_reply_and_reader_reclamation() {
    let (mut peer, name) = pair();
    let manager = SerialManager::new();
    open(&manager, &name);
    let data = "\x1b[32m完成\x1b[0m READY";
    peer.write_all(data.as_bytes()).unwrap();
    let result = manager
        .request(&name, Default::default())
        .unwrap()
        .expect_send(
            "完成 READY".as_bytes(),
            b"ACK",
            ExpectOptions {
                timeout_ms: 2000,
                consume: true,
                match_scope: MatchScope::Buffer,
                ignore_ansi: true,
            },
        )
        .await
        .unwrap();
    assert!(result.matched);
    assert_eq!(result.page.data, data.as_bytes());
    let mut reply = [0; 3];
    peer.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"ACK");
    // 未显式关闭时管理器析构仍应唤醒并回收 poll 中的 reader。
    drop(manager);
    let reopened = SerialManager::new();
    open(&reopened, &name);
    reopened.close(&name).await.unwrap();
}

#[tokio::test]
async fn pty_hangup_is_reported_and_close_still_completes() {
    let (peer, name) = pair();
    let manager = SerialManager::new();
    open(&manager, &name);
    drop(peer);
    tokio::time::timeout(Duration::from_secs(2), async {
        while manager.available(&name).read_error.is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("挂断后应记录读线程错误");
    manager.close(&name).await.unwrap();
    assert!(!manager.available(&name).open);
}

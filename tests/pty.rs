//! Linux 上使用内核伪终端检查真实 poll、读线程、句柄回收和挂断。
#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::time::Duration;

use ser2mcp::manager::{
    ErrorCode, ErrorStage, ExpectOptions, ExpectReason, MatchScope, PageSize, PortConfig,
    ReadReason, SerialManager,
};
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
    let error = manager
        .request(&name, Default::default())
        .unwrap()
        .write(b"GO")
        .await
        .expect_err("已知断线时应在写入前拒绝");
    assert_eq!(
        (error.code, error.stage, error.written),
        (ErrorCode::DeviceDisconnected, ErrorStage::Prepare, 0)
    );
    manager.close(&name).await.unwrap();
    assert!(!manager.available(&name).open);
}

// 先轮询到挂起，再关闭对端。若只发布错误而没有唤醒，长等待会超过外层时限。
async fn start_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
    tokio::select! {
        biased;
        _ = future => panic!("等待必须先挂起"),
        _ = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn pty_reader_hangup_wakes_expect_and_keeps_tail() {
    let (mut peer, name) = pair();
    let m = SerialManager::new();
    open(&m, &name);
    let mut pending = Box::pin(m.request(&name, Default::default()).unwrap().expect_send(
        b"READY",
        b"NO",
        ExpectOptions {
            timeout_ms: 60_000,
            consume: true,
            match_scope: MatchScope::New,
            ignore_ansi: false,
        },
    ));
    start_pending(pending.as_mut()).await;
    peer.write_all(b"tail").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while m.available(&name).buffered_bytes < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("先确认读线程已接收尾部");
    drop(peer);
    let result = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.reason, ExpectReason::DeviceError);
    assert!(!result.matched);
    assert_eq!(result.written, 0);
    assert!(result.read_error.is_some());
    let read = m
        .request(&name, Default::default())
        .unwrap()
        .read(1000, 4096, 60_000)
        .await
        .unwrap();
    assert_eq!(read.reason, ReadReason::DeviceError);
    assert_eq!(read.page.data, b"tail");
    m.close(&name).await.unwrap();
}

#[tokio::test]
async fn pty_hangup_wakes_read_and_replay_survives_until_close() {
    let (mut peer, name) = pair();
    let m = SerialManager::new();
    open(&m, &name);
    let mut pending = Box::pin(
        m.request(&name, Default::default())
            .unwrap()
            .page_size(PageSize::try_from(2).unwrap())
            .read(60_000, 4096, 60_000),
    );
    start_pending(pending.as_mut()).await;
    peer.write_all(b"DATA").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while m.available(&name).buffered_bytes < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(peer);
    let first = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.reason, ReadReason::DeviceError);
    assert_eq!(first.page.data, b"DA");
    let id = first.page.snapshot.unwrap().id;
    let next = m
        .request(&name, Default::default())
        .unwrap()
        .read(0, 1, 0)
        .await
        .unwrap();
    assert_eq!(next.page.data, b"TA");
    let replay = m
        .request(&name, Default::default())
        .unwrap()
        .read_snapshot(&id, 0)
        .await
        .unwrap();
    assert_eq!(replay.page.data, b"DATA");
    assert_eq!(replay.reason, ReadReason::DeviceError);
    m.close(&name).await.unwrap();
    assert!(m.available(&name).snapshot.is_none());
}

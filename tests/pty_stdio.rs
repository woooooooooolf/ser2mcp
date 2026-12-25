//! 用真实子进程和 Linux 内核 PTY 验证交换、断线和多页交付的完整路径。
#![cfg(target_os = "linux")]

mod common;
use serialport::{SerialPort, TTYPort};
use std::io::{Read, Write};
use std::time::Duration;

#[tokio::test]
async fn stdio_exchange_recovers_three_mib_after_pty_hangup() {
    tokio::time::timeout(Duration::from_secs(90), exchange_then_hang_up())
        .await
        .expect("PTY 写入、MCP 分页和子进程退出都应在时限内完成");
}

async fn exchange_then_hang_up() {
    use serde_json::json;
    use std::sync::Arc;

    const PAGE: usize = 1024 * 1024;
    const TOTAL: usize = 3 * PAGE;
    // posix_openpt 未指定 O_CLOEXEC。先启动子进程，避免它继承 master 后掩盖挂断。
    // 单独的集成测试进程也避免并行用例创建的 PTY 被这个服务继承。
    let client = common::connect().await.unwrap();
    let (mut peer, slave) = TTYPort::pair().unwrap();
    let name = slave.name().unwrap();
    drop(slave);
    peer.set_timeout(Duration::from_secs(10)).unwrap();
    let opened = common::call(
        &client,
        "uart_open",
        json!({"port": name, "buffer_size": 4 * PAGE}),
    )
    .await
    .unwrap();
    assert_eq!(opened["open"], true);
    assert_eq!(opened["input_discarded"], true);
    assert!(opened["discard_error"].is_null());
    let current = common::call(
        &client,
        "uart_configure",
        json!({"port":name,"read_timeout_ms":250}),
    )
    .await
    .unwrap();
    assert_eq!(current["read_timeout_ms"], 250);
    assert_eq!(current["buffer_size"], 4 * PAGE);
    assert_eq!(current["input_discarded"], true);

    let expected: Arc<[u8]> = (0..TOTAL)
        .map(|i| ((i % 251) ^ (i / PAGE)) as u8)
        .collect::<Vec<_>>()
        .into();
    let payload = Arc::clone(&expected);
    let device = async {
        let peer = tokio::task::spawn_blocking(move || {
            let mut command = [0; 2];
            peer.read_exact(&mut command).unwrap();
            assert_eq!(&command, b"GO");
            peer.write_all(&payload).unwrap();
            peer
        })
        .await
        .unwrap();
        // write_all 只证明内核接受了写入。待所有字节进入服务端的活动环再制造真实挂断。
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let status = common::call(&client, "uart_available", json!({"port": name}))
                    .await
                    .unwrap();
                assert_eq!(status["overflow_total"], 0);
                assert!(status["read_error"].is_null());
                if status["buffered_bytes"] == TOTAL {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("对端关闭前必须确认完整数据已入环");
        drop(peer);
    };
    let exchange = common::call(
        &client,
        "uart_exchange",
        json!({
            "port": name, "data": "GO", "mode": "text", "read_mode": "hex",
            "limit_bytes": PAGE, "max_bytes": 4 * PAGE, "idle_ms": 120_000, "timeout_ms": 120_000,
        }),
    );
    let (response, ()) = tokio::join!(exchange, device);
    let mut page = response.expect("已发送 GO 的 exchange 应返回断线尾数据");
    assert_eq!(page["reason"], "device_error");
    assert!(
        page["read_error"]
            .as_str()
            .is_some_and(|error| !error.is_empty())
    );
    assert_eq!(page["written"], 2);
    assert_eq!(page["draining"], false);
    let id = page["snapshot"]["id"].as_str().unwrap().to_owned();

    for offset in (0..TOTAL).step_by(PAGE) {
        if offset != 0 {
            let next = common::call(
                &client,
                "uart_read",
                json!({
                    "port": name, "snapshot_id": id, "offset": offset,
                    "limit_bytes": PAGE, "read_mode": "hex",
                }),
            )
            .await
            .unwrap();
            page = next;
        }
        assert_eq!(page["offset"], offset);
        assert_eq!(page["bytes"], PAGE);
        assert_eq!(page["mode"], "hex");
        assert_eq!(page["overflow_total"], 0);
        assert_eq!(page["snapshot"]["id"], id);
        assert_eq!(page["snapshot"]["source"], "uart_exchange");
        assert_eq!(page["snapshot"]["total_bytes"], TOTAL);
        assert_eq!(page["snapshot"]["remaining_bytes"], TOTAL - offset - PAGE);
        let bytes = ser2mcp::hex::decode(page["data"].as_str().unwrap()).unwrap();
        assert!(
            bytes.as_slice() == &expected[offset..offset + PAGE],
            "页数据不一致，offset={offset}"
        );
    }

    let file = common::TempFile::new("disconnected-pty", b"must not be sent");
    let error = common::call(
        &client,
        "uart_send_file",
        json!({"port": name, "path": file.path}),
    )
    .await
    .expect_err("挂断后不能开始新文件传输");
    assert_eq!(error["code"], "device_disconnected");
    assert_eq!(error["stage"], "prepare");
    assert_eq!(error["written"], 0);
    let closed = common::call(&client, "uart_close", json!({"port": name}))
        .await
        .unwrap();
    assert_eq!(closed["closed"], true);
    client.cancel().await.unwrap();
}

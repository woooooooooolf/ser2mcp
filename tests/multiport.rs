//! 两个内核 PTY 共享一个真实 stdio 服务，检查端口之间的并行与同一端口的写入顺序。
#![cfg(target_os = "linux")]

mod common;

use common::{TempFile, call};
use rmcp::{Peer, RoleClient};
use serde_json::{Value, json};
use serialport::{SerialPort, TTYPort};
use std::io::{Read, Write};
use std::time::Duration;
use tokio::time::timeout;

fn pair() -> (TTYPort, String) {
    let (mut master, slave) = TTYPort::pair().unwrap();
    let name = slave.name().unwrap();
    drop(slave);
    master.set_timeout(Duration::from_secs(5)).unwrap();
    (master, name)
}

fn expect_bytes(peer: &mut TTYPort, expected: &[u8]) {
    let mut received = vec![0; expected.len()];
    peer.read_exact(&mut received)
        .expect("没有收到预期的串口字节");
    assert!(
        received == expected,
        "收到的字节与预期不同，长度 {}",
        expected.len()
    );
}

/// 只在服务端确认传输已启动、驱动已接受指定数量的字节时返回。
async fn active_transfer(client: &Peer<RoleClient>, port: &str, min_bytes: u64) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            let available = call(client, "uart_available", json!({"port":port}))
                .await
                .unwrap();
            let send = &available["send"];
            if send["active"] == true && send["sent_bytes"].as_u64().unwrap() >= min_bytes {
                return available;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("活动文件传输应继续取得进展")
}

async fn exercise_other_port(client: &Peer<RoleClient>, name: &str, mut peer: TTYPort) {
    // 对端严格依照在线上实际收到的指令作答。直到重开完成，都保留 master。
    let device = tokio::task::spawn_blocking(move || {
        expect_bytes(&mut peer, b"B1B2");
        peer.write_all(b"PAYLOAD").unwrap();
        expect_bytes(&mut peer, b"ARM");
        peer.write_all(b"READY?").unwrap();
        expect_bytes(&mut peer, b"YES");
        peer
    });
    let write = call(
        client,
        "uart_write",
        json!({"port":name,"data":"B1","mode":"text"}),
    )
    .await
    .unwrap();
    assert_eq!(write["written"], 2);
    let exchange = call(
        client,
        "uart_exchange",
        json!({
            "port":name, "data":"B2", "mode":"text", "read_mode":"text",
            "limit_bytes":3, "max_bytes":7, "idle_ms":3000, "timeout_ms":4000,
        }),
    )
    .await
    .unwrap();
    assert_eq!(exchange["written"], 2);
    assert_eq!(exchange["data"], "PAY");
    assert_eq!(exchange["new_data_observed"], true);
    assert_eq!(exchange["snapshot"]["total_bytes"], 7);
    let rest = call(
        client,
        "uart_read",
        json!({
            "port":name, "snapshot_id":exchange["snapshot"]["id"], "offset":3, "read_mode":"text",
        }),
    )
    .await
    .unwrap();
    assert_eq!(rest["data"], "LOAD");

    let ready = call(
        client,
        "uart_expect",
        json!({
            "port":name,"data":"ARM","mode":"text","pattern":"READY","pattern_mode":"text",
            "match_scope":"new","read_mode":"text","timeout_ms":4000,
        }),
    )
    .await
    .unwrap();
    assert_eq!(ready["matched"], true);
    assert_eq!(ready["data"], "READY");
    let reply = call(
        client,
        "uart_expect_send",
        json!({
            "port":name, "pattern":"?", "pattern_mode":"text", "reply":"YES", "reply_mode":"text",
            "timeout_ms":4000,
        }),
    )
    .await
    .unwrap();
    assert_eq!(reply["matched"], true);
    assert_eq!(reply["written"], 3);
    let mut peer = device.await.unwrap();
    let configured = call(
        client,
        "uart_configure",
        json!({"port":name,"read_timeout_ms":250}),
    )
    .await
    .unwrap();
    assert_eq!(configured["read_timeout_ms"], 250);
    let status = call(client, "uart_available", json!({"port":name}))
        .await
        .unwrap();
    assert_eq!(status["port"], name);
    assert_eq!(status["snapshot"]["id"], reply["snapshot"]["id"]);
    assert_eq!(status["send"]["active"], false);
    let noop = call(client, "uart_send_cancel", json!({"port":name}))
        .await
        .unwrap();
    assert_eq!(noop["cancelled"], false);
    let closed = call(client, "uart_close", json!({"port":name}))
        .await
        .unwrap();
    assert_eq!(closed["closed"], true);
    let reopened = call(client, "uart_open", json!({"port":name,"baudrate":9600}))
        .await
        .unwrap();
    assert_eq!(reopened["open"], true);
    assert_eq!(reopened["baudrate"], 9600);
    assert!(reopened["snapshot"].is_null());
    let old_page = call(
        client,
        "uart_read",
        json!({
            "port":name,"snapshot_id":reply["snapshot"]["id"],"offset":0,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(old_page["code"], "invalid_snapshot");
    let fresh = call(
        client,
        "uart_write",
        json!({"port":name,"data":"NEW","mode":"text"}),
    )
    .await
    .unwrap();
    assert_eq!(fresh["written"], 3);
    expect_bytes(&mut peer, b"NEW");
    assert_eq!(
        call(client, "uart_close", json!({"port":name}))
            .await
            .unwrap()["closed"],
        true
    );
}

#[tokio::test]
async fn file_transfer_serializes_its_own_pty_while_another_pty_reopens() {
    timeout(Duration::from_secs(45), exercise_two_ports())
        .await
        .expect("双端口流程超时");
}

async fn exercise_two_ports() {
    // 子进程必须在创建 PTY 之前启动，以免继承 master 并改变关闭语义。
    let client = common::connect().await.unwrap();
    let (mut master_a, a) = pair();
    let (master_b, b) = pair();
    assert_ne!(a, b);
    for port in [&a, &b] {
        assert_eq!(
            call(&client, "uart_open", json!({"port":port}))
                .await
                .unwrap()["open"],
            true
        );
    }
    // 仅发送 0x41。排队的写使用不同字节，因此可以从 PTY 字节顺序检查是否插队。
    let data = vec![b'A'; 4096];
    let file = TempFile::new("multiport", &data);
    let send_args = json!({"port":a,"path":file.path,"chunk_size":1,"gap_ms":40});
    let sender = client.peer().clone();
    let transfer =
        tokio::spawn(async move { call(&sender, "uart_send_file", send_args).await.unwrap() });
    let before = active_transfer(&client, &a, 1).await;
    assert_eq!(before["send"]["total_bytes"], data.len());

    // 先确认 A 的锁确实被活动发送占有，再同时对 A、B 提交普通 I/O。
    let queued_client = client.peer().clone();
    let queued = call(&queued_client, "uart_write", json!({"port":a,"data":"5A"}));
    tokio::pin!(queued);
    let independent = async {
        exercise_other_port(&client, &b, master_b).await;
        let earlier = before["send"]["sent_bytes"].as_u64().unwrap();
        let still_active = active_transfer(&client, &a, earlier + 1).await;
        assert_eq!(still_active["port"], a);
        assert_eq!(still_active["baudrate"], 115200);
        assert!(still_active["snapshot"].is_null());
        assert_eq!(still_active["send"]["total_bytes"], data.len());
    };
    tokio::select! {
        biased;
        result = &mut queued => panic!("同端口写在取消文件发送前返回: {result:?}"),
        result = timeout(Duration::from_secs(12), independent) =>
            result.expect("B 的 I/O、配置和重开不应等待 A 的文件传输"),
    }

    let cancelled = call(&client, "uart_send_cancel", json!({"port":a}))
        .await
        .unwrap();
    assert_eq!(cancelled["cancelled"], true);
    let (outcome, write) = tokio::join!(transfer, &mut queued);
    let outcome = outcome.unwrap();
    assert_eq!(outcome["reason"], "cancelled");
    let count = outcome["sent_bytes"].as_u64().unwrap() as usize;
    assert!((2..data.len()).contains(&count));
    assert_eq!(outcome["chunks"], count);
    assert_eq!(write.unwrap()["written"], 1);

    let mut expected = data[..count].to_vec();
    expected.push(b'Z');
    expect_bytes(&mut master_a, &expected);
    assert_eq!(master_a.bytes_to_read().unwrap(), 0);
    let status = call(&client, "uart_available", json!({"port":a}))
        .await
        .unwrap();
    assert_eq!(status["send"]["last_reason"], "cancelled");
    assert_eq!(status["send"]["active"], false);
    assert_eq!(status["send"]["sent_bytes"], count);
    assert_eq!(
        call(&client, "uart_close", json!({"port":a}))
            .await
            .unwrap()["closed"],
        true
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn stalled_kernel_write_does_not_starve_a_second_pty_on_one_worker() {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_ser2mcp"));
    command.env("TOKIO_WORKER_THREADS", "1");
    let client = common::connect_command(command).await.unwrap();
    let (mut peer_a, a) = pair();
    let (mut peer_b, b) = pair();
    for port in [&a, &b] {
        call(
            &client,
            "uart_open",
            json!({"port":port, "read_timeout_ms":15000}),
        )
        .await
        .unwrap();
    }

    // 向 A 发送远大于 Linux PTY 队列容量的数据。观察到实际出线的字节后仍不读走，
    // 直到 B 的完整事务结束，确保服务不会依赖 A 的写调用返回才处理 B。
    const SIZE: usize = 1024 * 1024;
    let args = json!({"port":a, "mode":"text", "data":"A".repeat(SIZE)});
    let sender = client.peer().clone();
    let writing = tokio::spawn(async move { call(&sender, "uart_write", args).await });
    timeout(Duration::from_secs(5), async {
        while peer_a.bytes_to_read().unwrap() == 0 {
            assert!(!writing.is_finished(), "A 在输出任何字节前就退出了");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("A 未进入驱动写入");

    let echo = tokio::task::spawn_blocking(move || {
        expect_bytes(&mut peer_b, b"PING");
        peer_b.write_all(b"PONG").unwrap();
        peer_b
    });
    let response = timeout(
        Duration::from_secs(5),
        call(
            &client,
            "uart_exchange",
            json!({
                "port":b, "data":"PING", "mode":"text", "read_mode":"text",
                "max_bytes":4, "idle_ms":2000, "timeout_ms":3000
            }),
        ),
    )
    .await
    .expect("A 的内核写入阻塞了 B")
    .unwrap();
    assert_eq!(response["data"], "PONG");
    assert_eq!(response["written"], 4);
    let _peer_b = echo.await.unwrap();
    assert!(!writing.is_finished(), "B 完成前 A 的大写入不应已返回");

    let drain = tokio::task::spawn_blocking(move || {
        expect_bytes(&mut peer_a, &vec![b'A'; SIZE]);
        peer_a
    });
    let (written, peer) = timeout(Duration::from_secs(10), async {
        tokio::join!(writing, drain)
    })
    .await
    .expect("恢复读取后 A 未完成");
    let _peer_a = peer.unwrap();
    assert_eq!(written.unwrap().unwrap()["written"], SIZE);
    for name in [&a, &b] {
        call(&client, "uart_close", json!({"port":name}))
            .await
            .unwrap();
    }
    client.cancel().await.unwrap();
}

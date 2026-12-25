//! 同一 MCP 连接上的跨端口并发。只用内存传输和模拟驱动。
use super::Ser2Mcp;
use super::delivery_tests::{call, connect};
use crate::manager::mock::{Behavior, attach_named};
use rmcp::{Peer, RoleClient};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

async fn success(client: &Peer<RoleClient>, tool: &str, args: Value) -> Value {
    let response = call(client, tool, args).await;
    let mut body = response.structured_content.unwrap();
    assert_eq!(response.is_error, Some(false), "{tool}: {body}");
    assert_eq!(body["ok"], true, "{tool}: {body}");
    body["result"].take()
}

#[tokio::test]
async fn waiting_on_a_allows_b_to_reply_and_replay_across_a_close() {
    let server = Ser2Mcp::new();
    let (tx_a, rx_a) = attach_named(&server.manager, "A", Behavior::Normal, 1024);
    let (tx_b, rx_b) = attach_named(&server.manager, "B", Behavior::Normal, 1024);
    let (client, service) = connect(server).await;

    let waiting = call(
        &client,
        "uart_expect",
        json!({
            "port": "A", "data": "GO", "mode": "text", "pattern": "READY",
            "pattern_mode": "text", "timeout_ms": 30000
        }),
    );
    let exercise_b = async {
        // A 已持锁发送并开始等待。若 B 仍排在 A 的锁后，以下调用将超时。
        while tx_a.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        rx_b.push(b"B:READY!");
        let first = success(
            &client,
            "uart_expect_send",
            json!({
                "port": "B", "pattern": "READY", "pattern_mode": "text",
                "reply": "ACK", "reply_mode": "text", "timeout_ms": 0,
                "read_mode": "text", "limit_bytes": 2
            }),
        )
        .await;
        assert_eq!(first["matched"], true);
        assert_eq!(first["written"], 3);
        assert_eq!(first["data"], "B:");
        assert_eq!(first["snapshot"]["remaining_bytes"], 5);
        let id = first["snapshot"]["id"].as_str().unwrap();

        let closed = success(&client, "uart_close", json!({"port":"A"})).await;
        assert_eq!(closed["closed"], true);
        // 关闭 A 不得使 B 的快照失效，重读也不能再次发送回复或消费实时尾部。
        for (offset, expected) in [(0, "B:"), (2, "READY")] {
            let page = success(
                &client,
                "uart_read",
                json!({
                    "port":"B", "snapshot_id":id, "offset":offset,
                    "limit_bytes":expected.len(), "read_mode":"text"
                }),
            )
            .await;
            assert_eq!(page["snapshot"]["id"], id);
            assert_eq!(page["offset"], offset);
            assert_eq!(page["data"], expected);
        }
        let tail = success(
            &client,
            "uart_read",
            json!({
                "port":"B", "timeout_ms":0, "read_mode":"text"
            }),
        )
        .await;
        assert_eq!(tail["data"], "!");
    };
    let (interrupted, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(waiting, exercise_b)
    })
    .await
    .expect("等待 A 的标记期间 B 应可工作，随后应能关闭 A");
    assert_eq!(interrupted.is_error, Some(true));
    let body = interrupted.structured_content.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], "port_closing");
    assert_eq!(body["error"]["written"], 2);
    assert_eq!(*tx_a.lock().unwrap(), b"GO");
    assert_eq!(*tx_b.lock().unwrap(), b"ACK");
    assert_eq!(rx_a.stats().0, 0);
    assert_eq!(rx_b.stats().0, 0);
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn cancelling_a_file_leaves_b_active_with_its_own_progress() {
    let server = Ser2Mcp::new();
    let (tx_a, _) = attach_named(&server.manager, "A", Behavior::Normal, 1024);
    let (tx_b, _) = attach_named(&server.manager, "B", Behavior::Normal, 1024);
    let (client, service) = connect(server).await;
    // 两边只提交首片，之后都处于长间隔。用当前包的清单，避免临时文件和外部依赖。
    let file = include_bytes!("../../Cargo.toml");
    let send = |port: &str, size: usize| {
        success(
            &client,
            "uart_send_file",
            json!({
                "port":port, "path":"Cargo.toml", "mode":"text", "chunk_size":size, "gap_ms":30000
            }),
        )
    };
    let control = async {
        for (port, size) in [("A", 3), ("B", 7)] {
            loop {
                let info = success(&client, "uart_available", json!({"port":port})).await;
                if info["send"]["chunks"] == 1 {
                    assert_eq!(info["send"]["active"], true);
                    assert_eq!(info["send"]["sent_bytes"], size);
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        let cancel = success(&client, "uart_send_cancel", json!({"port":"A"})).await;
        assert_eq!(cancel["cancelled"], true);
        assert_eq!(cancel["send"]["sent_bytes"], 3);
        loop {
            let info = success(&client, "uart_available", json!({"port":"A"})).await;
            if info["send"]["active"] == false {
                assert_eq!(info["send"]["last_reason"], "cancelled");
                break;
            }
        }
        let cancel_b = success(&client, "uart_send_cancel", json!({"port":"B"})).await;
        assert_eq!(cancel_b["cancelled"], true);
        assert_eq!(cancel_b["send"]["sent_bytes"], 7);
    };
    let (a, b, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(send("A", 3), send("B", 7), control)
    })
    .await
    .expect("两端应能并行发送首片，且能分别取消");
    for (out, size) in [(a, 3), (b, 7)] {
        assert_eq!(out["reason"], "cancelled");
        assert_eq!(out["sent_bytes"], size);
        assert_eq!(out["chunks"], 1);
    }
    assert_eq!(*tx_a.lock().unwrap(), &file[..3]);
    assert_eq!(*tx_b.lock().unwrap(), &file[..7]);
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn concurrent_reads_keep_overflow_cursors_and_disconnects_on_their_own_port() {
    let server = Ser2Mcp::new();
    let (_, rx_a) = attach_named(&server.manager, "A", Behavior::Normal, 8);
    let (_, rx_b) = attach_named(&server.manager, "B", Behavior::Normal, 8);
    let (client, service) = connect(server.clone()).await;
    rx_a.push(b"xxA1234567");
    rx_b.push(b"B1234567");
    let read = |port: &str| {
        success(
            &client,
            "uart_read",
            json!({
                "port":port, "read_mode":"text", "limit_bytes":2, "timeout_ms":0
            }),
        )
    };
    let (a, b) = tokio::join!(read("A"), read("B"));
    assert_eq!(a["data"], "A1");
    assert_eq!(b["data"], "B1");
    assert_eq!(a["overflow_delta"], 2);
    assert_eq!(b["overflow_delta"], 0);
    let id_a = &a["snapshot"]["id"];
    let id_b = &b["snapshot"]["id"];
    assert_ne!(id_a, id_b);
    for (port, own, other) in [("A", id_a, id_b), ("B", id_b, id_a)] {
        let wrong = call(
            &client,
            "uart_read",
            json!({
                "port":port, "snapshot_id":other, "offset":2
            }),
        )
        .await;
        assert_eq!(wrong.is_error, Some(true));
        let error = &wrong.structured_content.unwrap()["error"];
        assert_eq!(error["code"], "invalid_snapshot");
        assert_eq!(&error["snapshot"]["id"], own);
        assert_eq!(error["snapshot"]["next_offset"], 2);
    }
    rx_a.push(b"tail");
    rx_b.push(b"ok");
    crate::manager::mock::disconnect(&server.manager, "A");
    let (a, b) = tokio::join!(read("A"), read("B"));
    assert_eq!(a["reason"], "device_error");
    assert_eq!(b["reason"], "page");
    assert_eq!(a["data"], "23");
    assert_eq!(b["data"], "23");
    assert_eq!(a["overflow_delta"], 0);
    assert_eq!(b["overflow_total"], 0);
    let cleared = success(&client, "uart_clear", json!({"port":"A"})).await;
    assert_eq!(cleared["cleared"], 8);
    let status = success(&client, "uart_available", json!({"port":"B"})).await;
    assert_eq!(&status["snapshot"]["id"], id_b);
    assert_eq!(status["snapshot"]["next_offset"], 4);
    assert_eq!(status["buffered_bytes"], 6);
    assert!(status["read_error"].is_null());
    assert_eq!(rx_b.take_all().0, b"ok");
    client.cancel().await.unwrap();
    service.await.unwrap();
}

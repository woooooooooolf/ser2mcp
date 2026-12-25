//! 经过真实工具分发及请求取消路径，仅把串口驱动换为内存实现。
use super::*;
use crate::manager::mock::{Behavior, attach, wait_for_requests};
use rmcp::ServiceExt;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

async fn send(io: &mut BufReader<DuplexStream>, frame: Value) {
    let mut line = serde_json::to_vec(&frame).unwrap();
    line.push(b'\n');
    io.get_mut().write_all(&line).await.unwrap();
}

async fn response(io: &mut BufReader<DuplexStream>, id: u64) -> Value {
    let mut line = String::new();
    io.read_line(&mut line).await.unwrap();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["id"], id, "{v}");
    assert!(v.get("error").is_none(), "{v}");
    v["result"].clone()
}

#[tokio::test]
async fn mcp_cancellation_stops_pending_reply_and_queued_write() {
    tokio::time::timeout(Duration::from_secs(5), exercise_cancellation())
        .await
        .expect("请求取消应立即解除排队和匹配等待");
}

async fn exercise_cancellation() {
    let server = Ser2Mcp::new();
    let m = server.manager.clone();
    let (sent, rx) = attach(&m, Behavior::Normal);
    let (client, transport) = tokio::io::duplex(32768);
    let service = tokio::spawn(async move {
        server
            .serve(transport)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap()
    });
    let mut io = BufReader::new(client);
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }
    });
    send(&mut io, init).await;
    response(&mut io, 1).await;
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}});
    send(&mut io, initialized).await;

    let wait = json!({
        "port": "mock", "pattern": "READY", "pattern_mode": "text",
        "reply": "YES", "reply_mode": "text", "match_scope": "new", "timeout_ms": 30000
    });
    let write = json!({"port": "mock", "mode": "text", "data": "GO"});
    for (id, name, arguments) in [(2, "uart_expect_send", wait), (3, "uart_write", write)] {
        let call = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        });
        send(&mut io, call).await;
        wait_for_requests(&m, id - 1).await;
    }
    for id in [3, 2] {
        let cancel = json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
        });
        send(&mut io, cancel).await;
    }
    // ping 在同一输入流中排在两次取消之后。仅凭未收到响应无法判断是否有串口副作用。
    send(
        &mut io,
        json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}),
    )
    .await;
    response(&mut io, 4).await;
    rx.push(b"READY");
    wait_for_requests(&m, 0).await;
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(rx.stats(), (5, 0));
    let read = json!({
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {"name": "uart_read", "arguments": {"port":"mock","read_mode":"text","timeout_ms":0}}
    });
    send(&mut io, read).await;
    assert_eq!(
        response(&mut io, 5).await["structuredContent"]["data"],
        "READY"
    );
    drop(io);
    service.await.unwrap();
}

fn file_args(expected: Option<u64>) -> SendFileArgs {
    serde_json::from_value(json!({"port":"mock","path":"Cargo.toml","expected_raw_bytes":expected}))
        .unwrap()
}

#[tokio::test]
async fn close_and_reopen_during_preparation_cannot_redirect_a_file() {
    let server = Ser2Mcp::new();
    let (old, _) = attach(&server.manager, Behavior::Normal);
    let sender = server.clone();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let send = tokio::spawn(async move {
        let options = FileOptions::parse(None, None, None).unwrap();
        sender
            .send_from_file(
                file_args(None),
                &options,
                CancellationToken::new(),
                move |path| {
                    let file = open_send_file(path)?;
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(file)
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(!server.manager.available("mock").send.active);
    server.manager.close("mock").await.unwrap();
    let (new, _) = attach(&server.manager, Behavior::Normal);
    release_tx.send(()).unwrap();
    let error = send.await.unwrap().unwrap_err();
    assert_eq!((error.stage, error.written), ("prepare", 0));
    assert!(old.lock().unwrap().is_empty());
    assert!(new.lock().unwrap().is_empty());
    assert!(server.manager.available("mock").send.last_reason.is_none());
}

#[tokio::test]
async fn send_verifies_raw_length_before_transfer_for_both_modes() {
    let size = include_bytes!("../../Cargo.toml").len() as u64;
    for mode in ["text", "base64"] {
        let server = Ser2Mcp::new();
        let (sent, _) = attach(&server.manager, Behavior::Normal);
        let mut args = file_args(Some(size + 1));
        args.mode = Some(mode.into());
        let r = server
            .uart_send_file(Parameters(args), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r.is_error, Some(true));
        let error = r.structured_content.unwrap();
        assert_eq!(error["stage"], "prepare");
        assert_eq!(error["written"], 0);
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("expected_raw_bytes")
        );
        assert!(sent.lock().unwrap().is_empty());
        assert!(server.manager.available("mock").send.last_reason.is_none());
        let mut args = file_args(Some(size));
        args.mode = Some(mode.into());
        let r = server
            .uart_send_file(Parameters(args), CancellationToken::new())
            .await
            .unwrap();
        let out = r.structured_content.unwrap();
        assert_eq!(out["reason"], "completed");
        assert_eq!(out["raw_bytes"], size);
        assert_eq!(out["sent_bytes"], sent.lock().unwrap().len());
        if mode == "base64" {
            assert!(out["sent_bytes"].as_u64().unwrap() > size);
        }
    }
}

#[tokio::test]
async fn exchange_and_reply_errors_report_progress_to_tools() {
    let server = Ser2Mcp::new();
    let (sent, rx) = attach(&server.manager, Behavior::QueryError);
    let args = serde_json::from_value(json!({"port":"mock","data":"GO","mode":"text","idle_ms":0}))
        .unwrap();
    let r = server
        .uart_exchange(Parameters(args), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(true));
    let err = r.structured_content.unwrap();
    assert_eq!(err["stage"], "read");
    assert_eq!(err["written"], 2);
    assert_eq!(err["consumed_bytes"], 0);
    assert_eq!(*sent.lock().unwrap(), b"GO");
    assert_eq!(rx.take_all().0, b"OK");

    let (_, rx) = attach(&server.manager, Behavior::FlushError);
    rx.push(b"READYtail");
    let args = serde_json::from_value(
        json!({"port":"mock","pattern":"READY","pattern_mode":"text",
        "reply":"YES","reply_mode":"text","timeout_ms":0}),
    )
    .unwrap();
    let r = server
        .uart_expect_send(Parameters(args), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(true));
    let err = r.structured_content.unwrap();
    assert_eq!(err["stage"], "reply_flush");
    assert_eq!(err["written"], 3);
    assert_eq!(err["consumed_bytes"], 5);
    assert_eq!(rx.take_all().0, b"tail");
}

#[tokio::test]
async fn cancellation_during_file_preparation_does_not_wait_for_disk() {
    let server = Ser2Mcp::new();
    let (sent, _) = attach(&server.manager, Behavior::Normal);
    let token = CancellationToken::new();
    let cancel = token.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    let sender = server.clone();
    let send = tokio::spawn(async move {
        let options = FileOptions::parse(None, None, None).unwrap();
        sender
            .send_from_file(file_args(None), &options, token, move |path| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let source = open_send_file(path);
                finished_tx.send(()).unwrap();
                source
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    let err = tokio::time::timeout(Duration::from_secs(2), send)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!((err.stage, err.written), ("prepare", 0));
    release_tx.send(()).unwrap();
    finished_rx.await.unwrap();
    assert!(sent.lock().unwrap().is_empty());
    assert!(server.manager.available("mock").send.last_reason.is_none());
}

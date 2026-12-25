//! Linux PTY 软件回环和可选 TX-RX 硬件回环共用同一套 MCP 交互流程。
//!
//! Linux 常规测试自动创建 PTY。另有一项硬件验证需要 TX-RX 短接的串口（如 COM28）。
//!
//! ```bash
//! SER2MCP_LOOPBACK_PORT=COM28 cargo test --test loopback -- --ignored --nocapture
//! ```
//!
//! 覆盖（单测试函数顺序执行，避免多测试争用同一串口）：
//! - `uart_expect_send` 为 reply 追加 CRLF，并验证回环字节
//! - `match_scope=new` 忽略历史 pattern，且新数据仍可命中
//! - `ignore_ansi=true` 可跨颜色控制序列匹配可见文本，同时保留原始返回字节
//! - 历史缓冲存在时，`uart_exchange` 仍等到并返回本次新响应
//! - `uart_clear` 与 exchange 并发时，空结果只能以 timeout 返回
//! - text 模式发送 64KiB 确定性伪随机文件 → 读回逐字节比对
//! - base64 模式发送 → 读回解码比对（每行 ≤ 76 字符）
//! - 1KiB 小缓冲发送 64KiB → 复核发送结束时的覆盖快照和最终覆盖总量
//! - `uart_send_cancel` 并发中止传输（reason=cancelled + 部分进度）
//! - `max_duration_ms` 在显式时限到达后自动停止（reason=duration_limit）
//! - `uart_close` 并发中断传输并关闭端口
//! - 原始 JSON-RPC `notifications/cancelled` 通知中止传输（客户端取消路径）

mod common;
use common::{TempFile, call, connect};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

use ser2mcp::hex;

fn loopback_port() -> String {
    std::env::var("SER2MCP_LOOPBACK_PORT")
        .expect("需要环境变量 SER2MCP_LOOPBACK_PORT 指定回环串口（如 COM28）")
}

/// 确定性伪随机数据（无需 rand 依赖）。
fn random_file(size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| ((i.wrapping_mul(31) + 7) % 251) as u8)
        .collect()
}

/// 拉取回环缓冲中的全部数据（发送内容应原样返回）。
async fn read_all_hex(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) -> String {
    let mut args = json!({"port":port, "read_mode":"hex","max_bytes":1_000_000,"idle_ms":500, "timeout_ms":15_000});
    let mut pages = Vec::new();
    loop {
        let r = call(client, "uart_read", args).await.unwrap();
        assert!(!r.is_error.unwrap_or(false), "uart_read 报错: {r:?}");
        let v = r.structured_content.expect("应有结构化返回");
        assert!(v["read_error"].is_null());
        pages.push(v["data"].as_str().unwrap().to_owned());
        let snapshot = &v["snapshot"];
        if snapshot["remaining_bytes"].as_u64().unwrap_or_default() == 0 {
            break;
        }
        assert!(v["bytes"].as_u64().unwrap() > 0);
        args = json!({"port":port, "snapshot_id":snapshot["id"],"offset":snapshot["next_offset"]});
    }
    pages.join(" ")
}

async fn open_port(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    open_port_with_buffer(client, port, 1024 * 1024).await;
}

async fn open_port_with_buffer(
    client: &rmcp::Peer<rmcp::RoleClient>,
    port: &str,
    buffer_size: usize,
) {
    let r = call(
        client,
        "uart_open",
        json!({"port": port, "baudrate": 115200, "buffer_size": buffer_size}),
    )
    .await
    .expect("uart_open 调用失败");
    assert!(!r.is_error.unwrap_or(false), "uart_open 报错: {r:?}");
}

async fn wait_for_buffered(client: &rmcp::Peer<rmcp::RoleClient>, port: &str, minimum: u64) {
    for _ in 0..100 {
        let r = call(client, "uart_available", json!({"port": port}))
            .await
            .expect("uart_available 调用失败");
        let v = r.structured_content.expect("应有结构化返回");
        if v["buffered_bytes"].as_u64().unwrap_or_default() >= minimum {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("等待回环数据进入缓冲超时");
}

async fn wait_for_send_active(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    for _ in 0..100 {
        let r = call(client, "uart_available", json!({"port": port}))
            .await
            .expect("uart_available 调用失败");
        let v = r.structured_content.expect("应有结构化返回");
        if v["send"]["active"] == json!(true) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("等待文件发送进入 active 状态超时");
}

#[tokio::test]
#[ignore = "需要真实回环硬件（TX-RX 短接）"]
async fn loopback_send_file_all() {
    exercise_loopback(loopback_port()).await;
}

// 只使用本次创建的伪终端。保持 master 跨多次 slave 关闭、重开，模拟回环线。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_pty_loopback() {
    use serialport::{SerialPort, TTYPort};
    use std::io::{ErrorKind, Read, Write};
    use tokio_util::sync::CancellationToken;

    let (mut master, slave) = TTYPort::pair().unwrap();
    let port = slave.name().unwrap();
    drop(slave);
    master.set_timeout(Duration::from_millis(200)).unwrap();
    let stop = CancellationToken::new();
    let stop_on_drop = stop.clone().drop_guard();
    let echo = tokio::task::spawn_blocking(move || {
        let mut buf = [0; 4096];
        while !stop.is_cancelled() {
            match master.read(&mut buf) {
                Ok(0) => std::thread::sleep(Duration::from_millis(1)),
                Ok(n) => master.write_all(&buf[..n]).expect("PTY 回写失败"),
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::TimedOut | ErrorKind::Interrupted | ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(e)
                    if e.kind() == ErrorKind::BrokenPipe || e.raw_os_error() == Some(libc::EIO) =>
                {
                    // 从端尚未打开，或正在重开。
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => panic!("PTY 回环读取失败 {e}"),
            }
        }
    });
    let result = tokio::time::timeout(Duration::from_secs(90), exercise_loopback(port)).await;
    drop(stop_on_drop);
    echo.await.unwrap();
    result.expect("PTY 回环流程超时");
}

async fn exercise_loopback(port: String) {
    let client = connect().await.expect("连接 ser2mcp 失败");
    let data = random_file(64 * 1024);
    let tmp = TempFile::new("all", &data);

    reply_newline(&client, &port).await;
    match_scope(&client, &port).await;
    ansi_and_utf8(&client, &port).await;
    exchange_history(&client, &port).await;
    concurrent_clear(&client, &port).await;
    send_raw(&client, &port, &tmp, &data).await;
    send_base64(&client, &port, &tmp, &data).await;
    overflow_accounting(&client, &port, &tmp, &data).await;
    cancel_transfer(&client, &port, &tmp, &data).await;
    limited_duration(&client, &port, &tmp, &data).await;
    close_during_transfer(&client, &port, &tmp, &data).await;
    // 原始 JSON-RPC 取消通知（notifications/cancelled）。
    raw_cancelled_notification_test(&port, &tmp.path).await;

    client.cancel().await.expect("关闭客户端失败");
}

async fn reply_newline(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    open_port(client, port).await;
    let marker = "EXPECT-SEND-PATTERN";
    let r = call(
        client,
        "uart_write",
        json!({"port": port, "data": marker, "mode": "text"}),
    )
    .await
    .expect("uart_write 调用失败");
    assert!(!r.is_error.unwrap_or(false), "uart_write 报错: {r:?}");
    let r = call(
        client,
        "uart_expect_send",
        json!({
            "port": port,
            "pattern": marker,
            "pattern_mode": "text",
            "reply": "R",
            "reply_mode": "text",
            "newline": "crlf",
            "read_mode": "text-escaped",
            "timeout_ms": 3000
        }),
    )
    .await
    .expect("uart_expect_send 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["matched"], json!(true), "应命中回环 marker: {v:?}");
    assert_eq!(v["written"], json!(3), "reply 应追加 CRLF: {v:?}");
    assert_eq!(v["newline"], json!("crlf"));
    let reply_hex = read_all_hex(client, port).await;
    assert_eq!(
        hex::decode(&reply_hex).expect("hex 解码失败"),
        b"R\r\n",
        "expect_send reply 回环字节不一致"
    );
}

async fn match_scope(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    let scope_marker = "SCOPE-NEW-MARK";
    let r = call(
        client,
        "uart_write",
        json!({"port": port, "data": scope_marker, "mode": "text"}),
    )
    .await
    .expect("预置 match_scope 历史缓冲失败");
    assert!(!r.is_error.unwrap_or(false));
    wait_for_buffered(client, port, scope_marker.len() as u64).await;

    let r = call(
        client,
        "uart_expect_send",
        json!({
            "port": port,
            "pattern": scope_marker,
            "pattern_mode": "text",
            "reply": "X",
            "reply_mode": "text",
            "match_scope": "new",
            "timeout_ms": 150
        }),
    )
    .await
    .expect("match_scope=new expect_send 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(
        v["matched"],
        json!(false),
        "历史 marker 不应触发 new: {v:?}"
    );
    assert_eq!(v["written"], json!(0), "未命中不得发送 reply: {v:?}");
    assert_eq!(v["match_scope"], json!("new"));
    assert_eq!(
        v["pending"],
        json!(true),
        "未消费的历史 marker 应明确标记 pending: {v:?}"
    );

    let r = call(
        client,
        "uart_expect",
        json!({
            "port": port,
            "data": scope_marker,
            "mode": "text",
            "pattern": scope_marker,
            "pattern_mode": "text",
            "match_scope": "new",
            "read_mode": "text",
            "timeout_ms": 3000
        }),
    )
    .await
    .expect("match_scope=new expect 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["matched"], json!(true), "调用后新 marker 应命中: {v:?}");
    assert_eq!(v["match_scope"], json!("new"));
    assert_eq!(
        v["data"],
        json!(format!("{scope_marker}{scope_marker}")),
        "consume=true 仍应按 FIFO 返回历史前缀和新命中: {v:?}"
    );
}

async fn ansi_and_utf8(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    let ansi_payload = b"\x1b[31mAB\x1b[0m\x1b[32mCD\x1b[0m|ANSI-TAIL";
    let r = call(
        client,
        "uart_expect",
        json!({
            "port": port,
            "data": hex::encode(ansi_payload),
            "mode": "hex",
            "pattern": "ABCD",
            "pattern_mode": "text",
            "match_scope": "new",
            "read_mode": "hex",
            "timeout_ms": 150
        }),
    )
    .await
    .expect("原始 ANSI 匹配调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["matched"], json!(false), "原始匹配不应跨 ANSI: {v:?}");
    assert_eq!(v["pending"], json!(true));

    let r = call(
        client,
        "uart_expect",
        json!({
            "port": port,
            "pattern": "ABCD",
            "pattern_mode": "text",
            "ignore_ansi": true,
            "read_mode": "hex",
            "timeout_ms": 1000
        }),
    )
    .await
    .expect("忽略 ANSI 匹配调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["matched"], json!(true), "应匹配可见 ABCD: {v:?}");
    assert_eq!(v["ignore_ansi"], json!(true));
    assert_eq!(
        hex::decode(v["data"].as_str().expect("应返回 hex data")).unwrap(),
        b"\x1b[31mAB\x1b[0m\x1b[32mCD",
        "忽略 ANSI 只影响匹配，返回应保留原始字节"
    );
    let _ = read_all_hex(client, port).await;

    let text = "\x1b[32m启动完成\x1b[0m READY";
    let v = call(
        client,
        "uart_expect",
        json!({"port":port,"mode":"text","data":text,
        "pattern":"完成 READY","pattern_mode":"text","match_scope":"new",
        "ignore_ansi":true,"read_mode":"text-escaped","timeout_ms":2000}),
    )
    .await
    .unwrap()
    .structured_content
    .unwrap();
    assert_eq!(v["matched"], json!(true), "{v:?}");
    assert_eq!(v["data"], json!(hex::encode_escaped(text.as_bytes())));
}

async fn exchange_history(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    let old = b"OLD-BUFFER|";
    let new = b"NEW-RESPONSE";
    let r = call(
        client,
        "uart_write",
        json!({"port": port, "data": String::from_utf8_lossy(old), "mode": "text"}),
    )
    .await
    .expect("预置历史缓冲失败");
    assert!(!r.is_error.unwrap_or(false), "uart_write 报错: {r:?}");
    wait_for_buffered(client, port, old.len() as u64).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let r = call(
        client,
        "uart_exchange",
        json!({
            "port": port,
            "data": String::from_utf8_lossy(new),
            "mode": "text",
            "read_mode": "hex",
            "idle_ms": 200,
            "timeout_ms": 3000
        }),
    )
    .await
    .expect("uart_exchange 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    let exchange_data =
        hex::decode(v["data"].as_str().expect("应返回 hex data")).expect("exchange hex 解码失败");
    assert_eq!([old.as_slice(), new.as_slice()].concat(), exchange_data);
    assert_eq!(v["overflow_delta"], json!(0));
    assert_eq!(v["new_data_observed"], json!(true));
}

async fn concurrent_clear(client: &rmcp::Peer<rmcp::RoleClient>, port: &str) {
    for round in 0..8 {
        let _ = call(client, "uart_clear", json!({"port": port}))
            .await
            .expect("竞态测试前 uart_clear 失败");
        let race_client = client.clone();
        let race_port = port.to_owned();
        let marker = format!("CLEAR-RACE-{round:02}-{}", "X".repeat(128));
        let exchange_task = tokio::spawn(async move {
            call(
                &race_client,
                "uart_exchange",
                json!({
                    "port": race_port,
                    "data": marker,
                    "mode": "text",
                    "read_mode": "hex",
                    "idle_ms": 0,
                    "timeout_ms": 250
                }),
            )
            .await
        });
        // clear 不持有全局 I/O 锁，反复清理可覆盖“状态判定 → 实际消费”的竞态窗口。
        for _ in 0..20 {
            let _ = call(client, "uart_clear", json!({"port": port}))
                .await
                .expect("并发 uart_clear 失败");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let r = exchange_task
            .await
            .expect("竞态 exchange task 崩溃")
            .expect("竞态 uart_exchange 调用失败");
        let v = r.structured_content.expect("应有结构化返回");
        let bytes = v["bytes"].as_u64().unwrap();
        let reason = v["reason"].as_str().unwrap();
        assert!(
            bytes > 0 || reason == "timeout",
            "空结果只能以 timeout 返回: round={round}, result={v:?}"
        );
    }
}

async fn send_raw(client: &rmcp::Peer<rmcp::RoleClient>, port: &str, tmp: &TempFile, data: &[u8]) {
    let r = call(
        client,
        "uart_send_file",
        json!({"port": port, "path": tmp.path, "expected_raw_bytes": data.len(), "mode": "text", "chunk_size": 1024}),
    )
    .await
    .expect("send_file 调用失败");
    assert!(!r.is_error.unwrap_or(false), "send_file 报错: {r:?}");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["reason"], json!("completed"), "text 发送应完成: {v:?}");
    assert_eq!(v["raw_bytes"], json!(data.len() as u64));
    assert_eq!(v["sent_bytes"], json!(data.len() as u64));
    assert_eq!(v["chunks"], json!(64));
    assert_eq!(
        v["device_error"],
        json!(null),
        "正常回环不应有设备错误: {v:?}"
    );

    let hex_back = read_all_hex(client, port).await;
    let back = hex::decode(&hex_back).expect("hex 解码失败");
    assert_eq!(back.len(), data.len(), "读回长度不一致");
    assert_eq!(back, data, "text 模式回环内容不一致");
}

async fn send_base64(
    client: &rmcp::Peer<rmcp::RoleClient>,
    port: &str,
    tmp: &TempFile,
    data: &[u8],
) {
    let _ = call(client, "uart_clear", json!({"port": port}))
        .await
        .expect("uart_clear 调用失败");
    let r = call(
        client,
        "uart_send_file",
        json!({"port": port, "path": tmp.path, "expected_raw_bytes": data.len(), "mode": "base64", "chunk_size": 57}),
    )
    .await
    .expect("send_file 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["reason"], json!("completed"));
    let sent = v["sent_bytes"].as_u64().unwrap();
    assert!(sent > data.len() as u64, "base64 应膨胀: {sent}");

    let hex_back = read_all_hex(client, port).await;
    let b64_text = String::from_utf8(hex::decode(&hex_back).expect("hex 解码失败"))
        .expect("base64 应可读为文本");
    for line in b64_text.lines() {
        assert!(line.len() <= 76, "base64 行超宽: {}", line.len());
    }
    assert!(b64_text.ends_with('\n'), "base64 应以换行结尾");
    let stripped: Vec<u8> = b64_text.bytes().filter(|&b| b != b'\n').collect();
    let decoded = STANDARD.decode(stripped).expect("base64 解码失败");
    assert_eq!(decoded, data, "base64 模式回环解码后不一致");
}

async fn overflow_accounting(
    client: &rmcp::Peer<rmcp::RoleClient>,
    port: &str,
    tmp: &TempFile,
    data: &[u8],
) {
    let _ = call(client, "uart_close", json!({"port": port}))
        .await
        .expect("uart_close 调用失败");
    open_port_with_buffer(client, port, 1024).await;
    let r = call(
        client,
        "uart_send_file",
        json!({"port": port, "path": tmp.path, "mode": "text", "chunk_size": 1024}),
    )
    .await
    .expect("小缓冲 send_file 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    // 新会话尚无既往溢出。发送返回可能早于回环读线程，不能要求此时已经观察到覆盖。
    assert_eq!(v["overflow_delta"], v["overflow_total"]);
    // 等待最后一批回环数据抵达。精确核对覆盖量，不能只检查是否单调。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let current = call(client, "uart_available", json!({"port":port}))
            .await
            .unwrap()
            .structured_content
            .unwrap();
        let total = current["overflow_total"].as_u64().unwrap()
            + current["buffered_bytes"].as_u64().unwrap();
        if total >= data.len() as u64 {
            assert_eq!(total, data.len() as u64);
            assert_eq!(current["buffered_bytes"], json!(1024));
            assert_eq!(current["overflow_total"], json!(data.len() - 1024));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "未收齐上行缓冲，当前为 {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let r = call(client, "uart_available", json!({"port": port}))
        .await
        .expect("uart_available 调用失败");
    let available = r.structured_content.expect("应有结构化返回");
    assert!(
        available["overflow_total"].as_u64().unwrap() >= v["overflow_total"].as_u64().unwrap(),
        "返回后尾部上行数据只能让累计溢出增长: send={v:?}, available={available:?}"
    );
    let _ = call(client, "uart_close", json!({"port": port}))
        .await
        .expect("uart_close 调用失败");
    open_port(client, port).await;
}

async fn cancel_transfer(
    client: &rmcp::Peer<rmcp::RoleClient>,
    port: &str,
    tmp: &TempFile,
    data: &[u8],
) {
    let _ = call(client, "uart_clear", json!({"port": port}))
        .await
        .expect("uart_clear 调用失败");
    let client2 = client.clone();
    let port2 = port.to_owned();
    let path2 = tmp.path.clone();
    let send_task = tokio::spawn(async move {
        call(
            &client2,
            "uart_send_file",
            json!({"port": port2, "path": path2, "chunk_size": 256, "gap_ms": 100}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    let r = call(client, "uart_send_cancel", json!({"port": port}))
        .await
        .expect("uart_send_cancel 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(
        v["cancelled"],
        json!(true),
        "发送中取消应返回 cancelled=true: {v:?}"
    );
    let r = send_task
        .await
        .expect("send_file task 崩溃")
        .expect("send_file 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(
        v["reason"],
        json!("cancelled"),
        "取消后应返回 cancelled: {v:?}"
    );
    assert!(
        v["sent_bytes"].as_u64().unwrap() < data.len() as u64,
        "应只发送部分: {v:?}"
    );

    let r = call(client, "uart_available", json!({"port": port}))
        .await
        .expect("uart_available 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["send"]["active"], json!(false));
    assert_eq!(v["send"]["last_reason"], json!("cancelled"));
}

async fn limited_duration(
    client: &rmcp::Peer<rmcp::RoleClient>,
    port: &str,
    tmp: &TempFile,
    data: &[u8],
) {
    let _ = call(client, "uart_clear", json!({"port": port}))
        .await
        .expect("时限测试前 uart_clear 调用失败");
    let r = call(
        client,
        "uart_send_file",
        json!({
            "port": port,
            "path": tmp.path,
            "chunk_size": 256,
            "gap_ms": 100,
            "max_duration_ms": 350
        }),
    )
    .await
    .expect("max_duration_ms send_file 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(
        v["reason"],
        json!("duration_limit"),
        "显式时限应在检查点停止: {v:?}"
    );
    assert_eq!(v["max_duration_ms"], json!(350));
    assert!(
        v["sent_bytes"].as_u64().unwrap() > 0,
        "应已有部分进度: {v:?}"
    );
    assert!(
        v["sent_bytes"].as_u64().unwrap() < data.len() as u64,
        "时限停止不应发完整文件: {v:?}"
    );
    let r = call(client, "uart_available", json!({"port": port}))
        .await
        .expect("时限停止后 uart_available 调用失败");
    let available = r.structured_content.expect("应有结构化返回");
    assert_eq!(available["send"]["active"], json!(false));
    assert_eq!(available["send"]["last_reason"], json!("duration_limit"));
}

async fn close_during_transfer(
    client: &rmcp::Peer<rmcp::RoleClient>,
    port: &str,
    tmp: &TempFile,
    data: &[u8],
) {
    let client3 = client.clone();
    let port3 = port.to_owned();
    let path3 = tmp.path.clone();
    let send_task = tokio::spawn(async move {
        call(
            &client3,
            "uart_send_file",
            json!({"port": port3, "path": path3, "chunk_size": 4096, "gap_ms": 60000}),
        )
        .await
    });
    wait_for_send_active(client, port).await;

    let close_client = client.clone();
    let close_port = port.to_owned();
    let close_task = tokio::spawn(async move {
        call(&close_client, "uart_close", json!({"port": close_port})).await
    });

    // 在 close 与 write 并发交叠时，write 要么观察到 closing，要么观察到端口已经
    // 移除；两种结果都必须报错，不能抢在最终释放前产生外部副作用或隐式重开。
    tokio::time::sleep(Duration::from_millis(20)).await;

    let r = call(
        client,
        "uart_write",
        json!({"port": port, "data": "CLOSE-RACE-WRITE", "mode": "text"}),
    )
    .await
    .expect("关闭期间 uart_write 调用失败");
    assert!(
        r.is_error.unwrap_or(false),
        "关闭开始后的 uart_write 必须拒绝执行: {r:?}"
    );
    let error = r
        .structured_content
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        error.contains("正在关闭") || error.contains("未打开"),
        "close/write 交叠时应明确报告关闭中或已关闭: {r:?}"
    );

    let r = close_task
        .await
        .expect("uart_close task 崩溃")
        .expect("uart_close 调用失败");
    assert_eq!(
        r.structured_content.as_ref().and_then(|v| v.get("closed")),
        Some(&json!(true)),
        "close 应成功并中断发送: {r:?}"
    );
    let r = send_task
        .await
        .expect("send_file task 崩溃")
        .expect("send_file 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(
        v["reason"],
        json!("cancelled"),
        "close 中断后 send_file 应返回 cancelled: {v:?}"
    );
    assert!(v["sent_bytes"].as_u64().unwrap() < data.len() as u64);
    let r = call(client, "uart_available", json!({"port": port}))
        .await
        .expect("uart_available 调用失败");
    let v = r.structured_content.expect("应有结构化返回");
    assert_eq!(v["open"], json!(false), "close 后端口应已关闭");

    let r = call(
        client,
        "uart_write",
        json!({"port": port, "data": "AFTER-CLOSE", "mode": "text"}),
    )
    .await
    .expect("close 返回后的 uart_write 调用失败");
    assert!(
        r.is_error.unwrap_or(false),
        "close 返回后的 uart_write 必须报未打开，不能隐式重开: {r:?}"
    );
    assert!(
        r.structured_content
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("未打开"),
        "close 返回后的错误应明确说明端口未打开: {r:?}"
    );
}
/// 手写按行分隔的 JSON-RPC 帧，验证 `notifications/cancelled`
/// 能中止进行中的 `uart_send_file`（rmcp 服务端收到取消通知会 cancel 请求级
/// CancellationToken，发送循环在检查点退出）。
async fn raw_cancelled_notification_test(port: &str, path: &std::path::Path) {
    let bin = env!("CARGO_BIN_EXE_ser2mcp");
    let mut child = Command::new(bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn ser2mcp 失败");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    async fn send_frame(stdin: &mut ChildStdin, v: &Value) {
        // rmcp 3.x 的 stdio transport 是 newline-delimited JSON（非 Content-Length）。
        let mut body = serde_json::to_string(v).unwrap();
        body.push('\n');
        stdin.write_all(body.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    async fn read_frame(reader: &mut BufReader<ChildStdout>) -> Value {
        // 逐行读取，跳过空行，直到解析出合法 JSON（newline-delimited）。
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "MCP 子进程提前关闭 stdout"
            );
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                return v;
            }
            // 非 JSON 行（理论上不会出现）继续读
        }
    }

    async fn read_frame_timeout(reader: &mut BufReader<ChildStdout>, what: &str) -> Value {
        match tokio::time::timeout(Duration::from_secs(10), read_frame(reader)).await {
            Ok(v) => v,
            Err(_) => panic!("读取 {what} 响应超时（子进程未响应）"),
        }
    }

    // initialize
    send_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "loopback-raw", "version": "0.0.0"}
            }
        }),
    )
    .await;
    let resp = read_frame_timeout(&mut reader, "initialize").await;
    assert_eq!(resp["id"], json!(1), "initialize 响应: {resp:?}");

    send_frame(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}),
    )
    .await;

    let mut next_id = 2i64;

    // 打开串口
    send_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "id": next_id, "method": "tools/call",
            "params": {"name": "uart_open", "arguments": {"port": port, "baudrate": 115200}}
        }),
    )
    .await;
    next_id += 1;
    let resp = read_frame_timeout(&mut reader, "uart_open").await;
    assert_eq!(
        resp["result"]["structuredContent"]["open"], true,
        "uart_open 失败: {resp:?}"
    );

    // 发起长发送（gap 拉长，保证取消前仍在发送）
    let send_id = next_id;
    send_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "id": send_id, "method": "tools/call",
            "params": {
                "name": "uart_send_file",
                "arguments": {"port": port, "path": path, "chunk_size": 256, "gap_ms": 200}
            }
        }),
    )
    .await;
    next_id += 1;

    // 使用实际进度同步，避免调度拥挤时将还未进入发送循环的请求取消。
    async fn wait_transfer(
        stdin: &mut ChildStdin,
        reader: &mut BufReader<ChildStdout>,
        port: &str,
        next_id: &mut i64,
        active: bool,
    ) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let id = *next_id;
                *next_id += 1;
                let message = json!({
                    "jsonrpc":"2.0","id":id,"method":"tools/call",
                    "params":{"name":"uart_available","arguments":{"port":port}}
                });
                send_frame(stdin, &message).await;
                let resp = read_frame(reader).await;
                assert_eq!(resp["id"], id, "意外响应 {resp:?}");
                let send = &resp["result"]["structuredContent"]["send"];
                if send["active"] == active && send["sent_bytes"].as_u64().is_some_and(|n| n > 0) {
                    break send.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("等待发送状态变化超时")
    }
    let before = wait_transfer(&mut stdin, &mut reader, port, &mut next_id, true).await;

    // 发送取消通知（中止 send_id 请求）
    send_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": send_id, "reason": "loopback-test-cancel"}
        }),
    )
    .await;

    let after = wait_transfer(&mut stdin, &mut reader, port, &mut next_id, false).await;
    assert_eq!(after["last_reason"], "cancelled");
    assert!(after["sent_bytes"].as_u64().unwrap() >= before["sent_bytes"].as_u64().unwrap());

    // 取消通知已被处理，rmcp 不再交付该发送请求的结果。
    send_frame(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0", "id": next_id, "method": "tools/call",
            "params": {"name": "uart_close", "arguments": {"port": port}}
        }),
    )
    .await;
    let response = read_frame_timeout(&mut reader, "close").await;
    assert_eq!(response["id"], next_id);
    assert_eq!(response["result"]["structuredContent"]["closed"], true);
    stdin.shutdown().await.unwrap();
    let _ = child.kill().await;
    let _ = child.wait().await;
}

//! 用真实 rmcp 双端和默认 JSON 行编解码器验证分页，只替换串口驱动。
#[path = "../../tests/common/schema.rs"]
mod schema;
use super::Ser2Mcp;
use crate::manager::mock::{Behavior, attach_with_capacity};
use rmcp::{
    Peer, RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResponse, CallToolResult},
    service::RunningService,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::task::JoinHandle;

const MIB: usize = 1024 * 1024;
const DEFAULT_PAGE: usize = 8192;

pub(super) async fn connect(server: Ser2Mcp) -> (RunningService<RoleClient, ()>, JoinHandle<()>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let service = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let client = ().serve(client_io).await.unwrap();
    schema::init(client.list_tools(Default::default()).await.unwrap().tools);
    (client, service)
}

pub(super) async fn call(client: &Peer<RoleClient>, name: &str, args: Value) -> CallToolResult {
    let params = CallToolRequestParams::new(name.to_owned())
        .with_arguments(args.as_object().unwrap().clone());
    // 超大的输入行/响应行会被默认 codec 丢弃。限制等待时间，使回归不会挂住 CI。
    let response = tokio::time::timeout(Duration::from_secs(30), client.call_tool_once(params))
        .await
        .expect("MCP 工具响应超时，检查 JSON 行长")
        .expect("调用工具失败");
    match response {
        CallToolResponse::Complete(result) => {
            schema::verify(name, &args, &result);
            result
        }
        _ => panic!("预期工具返回完整结果"),
    }
}

fn success(result: CallToolResult) -> Value {
    assert_ne!(result.is_error, Some(true), "工具调用失败");
    let mut body = result.structured_content.expect("工具应返回结构化数据");
    assert_eq!(body["ok"], true);
    body["result"].take()
}

#[tokio::test]
async fn three_mib_backlog_recovers_lost_pages_and_preserves_later_ingress() {
    let bytes: Vec<u8> = (0..3 * MIB)
        .map(|i| ((i % 251) ^ (i / MIB)) as u8)
        .collect();
    let server = Ser2Mcp::new();
    let (_, rx) = attach_with_capacity(&server.manager, Behavior::Normal, bytes.len());
    rx.push(&bytes);
    let (client, service) = connect(server).await;

    // 假设首个结果未被宿主保存，之后只用状态查询发现快照。
    let first = success(
        call(
            &client,
            "uart_read",
            json!({
                "port": "mock", "timeout_ms": 0, "max_bytes": 1, "limit_bytes": MIB,
            }),
        )
        .await,
    );
    assert_eq!(first["offset"], 0);
    assert_eq!(first["bytes"], MIB);
    drop(first);
    rx.push(b"later");
    let available = success(call(&client, "uart_available", json!({"port": "mock"})).await);
    let snapshot = &available["snapshot"];
    let id = snapshot["id"].as_str().expect("应能发现快照");
    assert_eq!(snapshot["source"], "uart_read");
    assert_eq!(snapshot["total_bytes"], bytes.len());
    assert_eq!(snapshot["next_offset"], MIB);
    assert_eq!(snapshot["remaining_bytes"], 2 * MIB);

    for offset in [0, MIB, 2 * MIB, 2 * MIB] {
        let page = success(
            call(
                &client,
                "uart_read",
                json!({
                    "port": "mock", "snapshot_id": id, "offset": offset,
                    "limit_bytes": MIB, "read_mode": "hex",
                }),
            )
            .await,
        );
        assert_eq!(page["bytes"], MIB);
        assert_eq!(page["offset"], offset);
        assert_eq!(page["mode"], "hex");
        assert_eq!(page["snapshot"]["id"], id);
        let decoded = crate::hex::decode(page["data"].as_str().unwrap()).unwrap();
        assert!(
            decoded == bytes[offset..offset + MIB],
            "原始字节不符，offset={offset}"
        );
    }
    let tail = success(
        call(
            &client,
            "uart_read",
            json!({
                "port": "mock", "timeout_ms": 0, "read_mode": "text",
            }),
        )
        .await,
    );
    assert_eq!(tail["bytes"], 5);
    assert!(tail["data"] == "later", "重读末页不能消费此后到达的数据");
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn maximum_escaped_pages_fit_the_default_client_with_both_json_copies() {
    let server = Ser2Mcp::new();
    let (_, rx) = attach_with_capacity(&server.manager, Behavior::Normal, MIB);
    let (client, service) = connect(server).await;
    for (byte, escaped) in [(0xff, r"\xFF"), (b'\\', r"\\")] {
        rx.push(&vec![byte; MIB]);
        let result = call(
            &client,
            "uart_read",
            json!({
                "port": "mock", "limit_bytes": MIB, "read_mode": "text-escaped", "timeout_ms": 0,
            }),
        )
        .await;
        assert_ne!(result.is_error, Some(true));
        // 实际客户端已经解开整条消息。再核对两份 data 俱在，不能用去掉副本绕过测试。
        let structured = &result.structured_content.as_ref().unwrap()["result"];
        assert_eq!(structured["bytes"], MIB);
        assert_eq!(structured["mode"], "text-escaped");
        let data = structured["data"].as_str().unwrap();
        assert_eq!(data.len(), MIB * escaped.len());
        assert!(
            data.as_bytes()
                .chunks_exact(escaped.len())
                .all(|part| part == escaped.as_bytes())
        );
        let legacy: Value =
            serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
        assert!(
            legacy["result"]["data"].as_str() == Some(data),
            "文本与结构化副本应交付同一页"
        );
    }
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn long_expect_send_replies_once_with_bounded_pattern_echo_and_pages() {
    let prefix = vec![b'P'; 2 * DEFAULT_PAGE + 7];
    let server = Ser2Mcp::new();
    let (sent, rx) = attach_with_capacity(&server.manager, Behavior::Normal, prefix.len() + 6);
    rx.push(&prefix);
    rx.push(b"OKtail");
    let (client, service) = connect(server).await;

    // 解码后只有两字节，原样回显会让 limit_bytes 对整个响应失去约束。
    let pattern = ",".repeat(MIB) + "4F4B";
    let first_result = call(
        &client,
        "uart_expect_send",
        json!({
            "port": "mock", "pattern": pattern, "reply": "21", "timeout_ms": 0,
            "read_mode": "text",
        }),
    )
    .await;
    assert!(first_result.content[0].as_text().unwrap().text.len() < 32 * 1024);
    let first = success(first_result);
    let total = prefix.len() + 2;
    assert_eq!(first["matched"], true);
    assert_eq!(first["written"], 1);
    assert_eq!(first["bytes"], DEFAULT_PAGE);
    assert_eq!(first["offset"], 0);
    assert_eq!(first["pattern_bytes"], 2);
    assert!(first["pattern_truncated"].is_boolean());
    assert!(first["pattern"].as_str().unwrap().len() <= 300);
    assert_eq!(first["snapshot"]["source"], "uart_expect_send");
    assert_eq!(first["snapshot"]["total_bytes"], total);
    let mut restored = first["data"].as_str().unwrap().as_bytes().to_vec();

    let blocked = call(
        &client,
        "uart_expect_send",
        json!({
            "port": "mock", "pattern": "74", "reply": "3F", "timeout_ms": 0,
        }),
    )
    .await;
    assert_eq!(blocked.is_error, Some(true));
    assert_eq!(
        blocked.structured_content.unwrap()["error"]["code"],
        "snapshot_pending"
    );
    for expected_size in [DEFAULT_PAGE, 9] {
        let page = success(
            call(
                &client,
                "uart_read",
                json!({
                    "port": "mock", "read_mode": "text",
                }),
            )
            .await,
        );
        assert_eq!(page["offset"], restored.len());
        assert_eq!(page["bytes"], expected_size);
        restored.extend_from_slice(page["data"].as_str().unwrap().as_bytes());
    }
    assert_eq!(restored.len(), total);
    assert!(restored.starts_with(&prefix) && restored.ends_with(b"OK"));
    let replay = success(
        call(
            &client,
            "uart_read",
            json!({
                "port": "mock", "snapshot_id": first["snapshot"]["id"], "offset": 0,
                "limit_bytes": 1, "read_mode": "text",
            }),
        )
        .await,
    );
    assert!(replay["data"] == "P");
    let tail = success(
        call(
            &client,
            "uart_read",
            json!({
                "port": "mock", "read_mode": "text", "timeout_ms": 0,
            }),
        )
        .await,
    );
    assert!(tail["data"] == "tail");
    assert_eq!(sent.lock().unwrap().as_slice(), b"!");
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn byte_sized_utf8_pages_fall_back_to_hex_and_can_be_replayed_as_text() {
    let server = Ser2Mcp::new();
    let (_, rx) = attach_with_capacity(&server.manager, Behavior::Normal, 64);
    rx.push("雪\\A".as_bytes());
    let (client, service) = connect(server).await;
    let mut restored = Vec::new();
    let mut id = Value::Null;
    for index in 0..5 {
        let page = success(
            call(
                &client,
                "uart_read",
                json!({
                    "port":"mock","limit_bytes":1,"read_mode":"text","timeout_ms":0,
                }),
            )
            .await,
        );
        if index == 0 {
            id = page["snapshot"]["id"].clone();
        }
        assert_eq!(page["snapshot"]["id"], id);
        assert_eq!(page["offset"], index);
        assert_eq!(page["bytes"], 1);
        let data = page["data"].as_str().unwrap();
        if index < 3 {
            assert_eq!(page["mode"], "hex");
            restored.extend(crate::hex::decode(data).unwrap());
        } else {
            assert_eq!(page["mode"], "text");
            restored.extend_from_slice(data.as_bytes());
        }
    }
    assert_eq!(restored, "雪\\A".as_bytes());
    let page = success(
        call(
            &client,
            "uart_read",
            json!({
                "port":"mock","snapshot_id":id,"offset":0,"read_mode":"text",
            }),
        )
        .await,
    );
    assert_eq!(page["mode"], "text");
    assert_eq!(page["data"], "雪\\A");
    assert_eq!(page["pending"], false);
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn bidi_pages_preserve_raw_matching_and_replay_without_visual_reordering() {
    let server = Ser2Mcp::new();
    let (_, rx) = attach_with_capacity(&server.manager, Behavior::Normal, 64);
    // 评审样本以 U+202E 开头。首片在该字符内部截断，匹配则跨过完整原始字节。
    rx.push(b"\xE2\x80\xAE\x41\n!");
    let (client, service) = connect(server).await;
    let first = success(
        call(
            &client,
            "uart_expect",
            json!({
                "port":"mock", "pattern":"E2 80 AE 41 0A", "pattern_mode":"hex",
                "limit_bytes":2, "read_mode":"text-escaped", "timeout_ms":0
            }),
        )
        .await,
    );
    assert_eq!(first["matched"], true);
    assert_eq!(first["data"], r"\xE2\x80");
    assert_eq!(first["snapshot"]["total_bytes"], 5);
    let id = first["snapshot"]["id"].as_str().unwrap();
    for (offset, mode, expected_mode, data) in [
        (2, "text-escaped", "text-escaped", "\\xAEA\n"),
        (0, "text", "hex", "E2 80 AE 41 0A"),
        (0, "text-escaped", "text-escaped", "\\xE2\\x80\\xAEA\n"),
        (0, "hex", "hex", "E2 80 AE 41 0A"),
    ] {
        let page = success(
            call(
                &client,
                "uart_read",
                json!({
                    "port":"mock", "snapshot_id":id, "offset":offset, "read_mode":mode
                }),
            )
            .await,
        );
        assert_eq!(page["snapshot"]["id"], id);
        assert_eq!(page["offset"], offset);
        assert_eq!(page["bytes"], 5 - offset);
        assert_eq!(page["mode"], expected_mode);
        assert_eq!(page["data"], data);
    }
    let tail = success(
        call(
            &client,
            "uart_read",
            json!({
                "port":"mock", "timeout_ms":0, "read_mode":"text"
            }),
        )
        .await,
    );
    assert_eq!(tail["data"], "!");
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn unicode_pattern_preview_truncates_only_at_char_boundary() {
    let server = Ser2Mcp::new();
    let pattern = "雪".repeat(90);
    let (_, rx) = attach_with_capacity(&server.manager, Behavior::Normal, 1024);
    rx.push(pattern.as_bytes());
    let (client, service) = connect(server).await;
    let page=success(call(&client,"uart_expect",json!({
        "port":"mock","pattern":pattern,"pattern_mode":"text","limit_bytes":3,"read_mode":"text",
    })).await);
    assert_eq!(page["pattern_truncated"], true);
    assert_eq!(page["pattern"].as_str().unwrap().len(), 255);
    assert_eq!(page["pattern_bytes"], 270);
    assert_eq!(page["snapshot"]["total_bytes"], 270);
    assert_eq!(page["data"], "雪");
    assert_eq!(page["matched"], true);
    let clear = success(call(&client, "uart_clear", json!({"port":"mock"})).await);
    assert_eq!(clear["cleared"], 267);
    let stale = call(
        &client,
        "uart_read",
        json!({
            "port":"mock","snapshot_id":page["snapshot"]["id"],"offset":0,
        }),
    )
    .await;
    assert_eq!(stale.is_error, Some(true));
    assert_eq!(
        stale.structured_content.unwrap()["error"]["code"],
        "invalid_snapshot"
    );
    client.cancel().await.unwrap();
    service.await.unwrap();
}

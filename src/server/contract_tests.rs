//! 核对工具发现、实际分派与独立 JSON Schema 校验器之间的契约。
use super::delivery_tests::{call, connect};
use super::*;
use crate::manager::mock::{Behavior, attach};
use jsonschema::draft202012;
use serde_json::{Value, json};

fn schemas(name: &str) -> (Value, Value) {
    let tool = Ser2Mcp::router().get(name).unwrap();
    (
        Value::Object((*tool.input_schema).clone()),
        Value::Object((**tool.output_schema.as_ref().unwrap()).clone()),
    )
}

fn apply_defaults(schema: &Value, mut args: Value) -> Value {
    for (name, property) in schema["properties"].as_object().unwrap() {
        if args.get(name).is_none()
            && let Some(value) = property.get("default")
        {
            args[name] = value.clone();
        }
    }
    args
}

#[test]
fn every_tool_has_disjoint_closed_success_and_error_branches() {
    let tools = Ser2Mcp::router().list_all();
    assert_eq!(tools.len(), 14);
    let mut read_only = Vec::new();
    for tool in tools {
        let name = tool.name.as_ref();
        let hints = tool.annotations.as_ref().unwrap();
        if hints.read_only_hint == Some(true) {
            read_only.push(name.to_string())
        }
        let (_, schema) = schemas(name);
        let validator = draft202012::new(&schema).unwrap();
        let error = contract::render::<()>(Err(contract::invalid("port", "bad port")))
            .structured_content
            .unwrap();
        assert!(validator.is_valid(&error), "{name}");
        for untrusted in [
            json!({}),
            json!({"ok":true}),
            json!({"ok":true,"result":null}),
            json!({"ok":false,"error":null}),
            json!({"ok":false,"result":{}}),
            json!({"ok":true,"error":error["error"]}),
            json!({"ok":false,"error":error["error"],"result":{}}),
            json!({"ok":false,"error":error["error"],"other":false}),
        ] {
            assert!(
                !validator.is_valid(&untrusted),
                "{name} 接受了无效外壳 {untrusted}"
            );
        }
        for field in [
            "code",
            "stage",
            "message",
            "field",
            "written",
            "consumed_bytes",
            "chunks",
            "snapshot",
            "device_error",
        ] {
            let mut missing = error.clone();
            missing["error"].as_object_mut().unwrap().remove(field);
            assert!(
                !validator.is_valid(&missing),
                "{name} 错误结果允许缺少 {field}"
            );
        }
        for field in ["code", "stage"] {
            let mut unknown = error.clone();
            unknown["error"][field] = json!("unknown_value");
            assert!(!validator.is_valid(&unknown), "{name} 允许未知 {field}");
        }
    }
    assert_eq!(
        read_only,
        ["uart_available", "uart_list_ports", "uart_send_estimate"]
    );
}

#[tokio::test]
async fn published_schemas_match_all_tools_success_and_validation_failure() {
    let server = Ser2Mcp::new();
    let (sent, rx) = attach(&server.manager, Behavior::Normal);
    let (client, service) = connect(server.clone()).await;
    // Windows 自动化不接触硬件，使用会话内采集值检查 open 成功类型。
    // Linux 集成测试另走真实 uart_open → PTY。
    let opened = contract::render(Ok(server.manager.available("mock")))
        .structured_content
        .unwrap();
    let (_, schema) = schemas("uart_open");
    let validator = draft202012::new(&schema).unwrap();
    assert!(validator.is_valid(&opened));
    for (key, value) in [
        ("parity", json!("evening")),
        ("data_bits", json!(4)),
        ("stop_bits", json!(3)),
        ("buffer_size", json!(0)),
    ] {
        let mut altered = opened.clone();
        altered["result"][key] = value;
        assert!(!validator.is_valid(&altered), "{key} 缺少约束");
    }
    for tool in Ser2Mcp::router().list_all() {
        let bad = call(&client, &tool.name, json!({"unexpected":true})).await;
        let body = bad.structured_content.unwrap();
        assert_eq!(body["error"]["field"], "unexpected");
        assert_eq!(body["error"]["code"], "invalid_argument");
        assert_eq!(body["error"]["stage"], "validate");
        assert_eq!(body["error"]["written"], 0);
    }
    assert!(sent.lock().unwrap().is_empty());
    let size = include_bytes!("../../Cargo.toml").len();
    let calls = [
        ("uart_list_ports", json!({})),
        ("uart_configure", json!({"port":"mock","baudrate":9600.0})),
        ("uart_available", json!({"port":"mock"})),
        ("uart_write", json!({"port":"mock","data":"41"})),
        (
            "uart_exchange",
            json!({"port":"mock","data":"42","timeout_ms":0}),
        ),
        ("uart_read", json!({"port":"mock","timeout_ms":0})),
        (
            "uart_expect",
            json!({"port":"mock","pattern":"43","timeout_ms":0}),
        ),
        (
            "uart_expect_send",
            json!({"port":"mock","pattern":"44","reply":"45","timeout_ms":0}),
        ),
        ("uart_clear", json!({"port":"mock"})),
        (
            "uart_send_estimate",
            json!({"path":"Cargo.toml","baudrate":115200.0}),
        ),
        (
            "uart_send_file",
            json!({"port":"mock","path":"Cargo.toml","expected_raw_bytes":size}),
        ),
        ("uart_send_cancel", json!({"port":"mock"})),
        ("uart_close", json!({"port":"mock"})),
    ];
    for (name, args) in calls {
        if name == "uart_expect_send" {
            rx.push(b"D")
        }
        let reply = call(&client, name, args).await;
        let mut body = reply.structured_content.unwrap();
        assert_eq!(body["ok"], true, "{name} {:?}", body["error"]);
        let (_, out) = schemas(name);
        let validator = draft202012::new(&out).unwrap();
        assert!(validator.is_valid(&body));
        body["result"]["undeclared_field"] = json!(true);
        assert!(!validator.is_valid(&body), "{name} 允许未知输出字段");
    }
    assert_eq!(&sent.lock().unwrap()[..3], b"ABE");
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn schema_and_runtime_agree_after_applying_client_defaults() {
    let server = Ser2Mcp::new();
    let (sent, rx) = attach(&server.manager, Behavior::Normal);
    let (client, service) = connect(server).await;
    rx.push(b"READY");
    let (expect_schema, _) = schemas("uart_expect");
    let args = apply_defaults(
        &expect_schema,
        json!({"port":"mock","pattern":"READY","pattern_mode":"text","limit_bytes":2}),
    );
    assert!(args.get("mode").is_none() && args.get("newline").is_none());
    assert!(draft202012::is_valid(&expect_schema, &args));
    let response = call(&client, "uart_expect", args)
        .await
        .structured_content
        .unwrap();
    assert_eq!(response["result"]["matched"], true);
    let id = &response["result"]["snapshot"]["id"];
    let (read_schema, _) = schemas("uart_read");
    let args = apply_defaults(
        &read_schema,
        json!({"port":"mock","snapshot_id":id,"offset":2.0}),
    );
    assert!(
        args.get("timeout_ms").is_none()
            && args.get("idle_ms").is_none()
            && args.get("max_bytes").is_none()
    );
    assert!(draft202012::is_valid(&read_schema, &args));
    let response = call(&client, "uart_read", args)
        .await
        .structured_content
        .unwrap();
    assert_eq!(response["result"]["data"], "41 44 59");
    assert!(sent.lock().unwrap().is_empty());
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[tokio::test]
async fn schema_rejects_invalid_inputs_before_device_or_file_access() {
    let server = Ser2Mcp::new();
    let (sent, rx) = attach(&server.manager, Behavior::Normal);
    rx.push(b"READY");
    let (client, service) = connect(server).await;
    for (name, args, field) in [
        ("uart_list_ports", json!({"x":1}), "x"),
        ("uart_open", json!({"port":"\u{0}"}), "port"),
        ("uart_configure", json!({"port":"mock"}), ""),
        (
            "uart_configure",
            json!({"port":"mock","baudrate":115200.5}),
            "baudrate",
        ),
        (
            "uart_read",
            json!({"port":"mock","limit_bytes":null}),
            "limit_bytes",
        ),
        (
            "uart_read",
            json!({"port":"mock","offset":1}),
            "snapshot_id",
        ),
        (
            "uart_read",
            json!({"port":"mock","offset":0,"snapshot_id":"x","max_bytes":10}),
            "max_bytes",
        ),
        (
            "uart_exchange",
            json!({"port":"mock","data":"0x1 0x2"}),
            "data",
        ),
        (
            "uart_write",
            json!({"port":"mock","data":"41","mode":{"hex":null}}),
            "mode",
        ),
        (
            "uart_write",
            json!({"port":"mock","data":"41","newline":"LF"}),
            "newline",
        ),
        ("uart_write", json!({"port":"mock","data":""}), "data"),
        (
            "uart_expect",
            json!({"port":"mock","pattern":"41","mode":"text"}),
            "mode",
        ),
        (
            "uart_expect",
            json!({"port":"mock","pattern":"41","data":"zz"}),
            "data",
        ),
        (
            "uart_expect_send",
            json!({"port":"mock","pattern":"READY","pattern_mode":"text","reply":"0x"}),
            "reply",
        ),
        (
            "uart_send_file",
            json!({"port":"mock","path":"Cargo.toml","mode":"BASE64"}),
            "mode",
        ),
        (
            "uart_send_estimate",
            json!({"path":" ","baudrate":115200}),
            "path",
        ),
    ] {
        let (input, _) = schemas(name);
        assert!(
            !draft202012::is_valid(&input, &args),
            "{name} 的输入 Schema 误接受 {args}"
        );
        let body = call(&client, name, args).await.structured_content.unwrap();
        assert_eq!(body["error"]["field"].as_str().unwrap_or_default(), field);
        assert_eq!(body["error"]["code"], "invalid_argument");
    }
    let large = "Z".repeat(100_000);
    let err = call(
        &client,
        "uart_write",
        json!({"port":"mock","data":"41","mode":large}),
    )
    .await;
    assert!(err.content[0].as_text().unwrap().text.len() < 8192);
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(rx.stats().0, 5);
    client.cancel().await.unwrap();
    service.await.unwrap();
}

#[test]
fn integer_fields_accept_exact_numbers_and_reject_saturation() {
    for (token, expected) in [("1e2", 100), ("115200.0", 115200), ("0", 0), ("-0.0", 0)] {
        let value: Limit<u64, 0, 300000, 0> = serde_json::from_str(token).unwrap();
        assert_eq!(value.0, expected);
    }
    type Size = Limit<u64, 0, { u64::MAX }, 0>;
    assert_eq!(
        serde_json::from_str::<Size>("18446744073709551615")
            .unwrap()
            .0,
        u64::MAX
    );
    // A caller supplying an already-rounded Value cannot establish the original digits.
    for bad in [
        "-1",
        "1.5",
        "9007199254740992.0",
        "9007199254740993.0",
        "18446744073709551616",
        "1e30",
        "null",
    ] {
        assert!(serde_json::from_str::<Size>(bad).is_err(), "{bad}");
    }
}

#[test]
fn documented_responses_and_failure_vocabulary_match_the_wire() {
    let docs = include_str!("../../docs/MCP_CONTRACT.md");
    let (_, output) = schemas("uart_write");
    let validator = draft202012::new(&output).unwrap();
    let examples: Vec<Value> = docs
        .split("```json")
        .skip(1)
        .map(|block| serde_json::from_str(block.split("```").next().unwrap().trim()).unwrap())
        .collect();
    assert!(examples.iter().any(|example| example["ok"] == true));
    assert!(examples.iter().any(|example| example["ok"] == false));
    for example in examples {
        assert!(
            validator.is_valid(&example),
            "文档中的 uart_write 响应不符合发布的契约"
        );
    }
    for name in ["ErrorCode", "ErrorStage"] {
        let variants = output["$defs"][name]["enum"].as_array().unwrap();
        for value in variants {
            let variant = value.as_str().unwrap();
            assert!(
                docs.contains(&format!("`{variant}`")),
                "文档缺少 {name} 取值 {variant}"
            );
        }
    }
    for guide in [
        docs,
        include_str!("../../skills/ser2mcp-usage/SKILL.md"),
        include_str!("../../skills/ser2mcp-file-transfer/SKILL.md"),
    ] {
        for word in [
            contract::VERSION,
            "outputSchema.title",
            "structuredContent",
            "isError",
        ] {
            assert!(guide.contains(word), "接入说明缺少 {word}");
        }
    }
}

#[test]
fn readmes_list_registered_tools_and_link_to_detailed_guides() {
    let tools = Ser2Mcp::router().list_all();
    let mut expected: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    expected.sort_unstable();

    for (file, readme) in [
        ("README.md", include_str!("../../README.md")),
        ("README.en.md", include_str!("../../README.en.md")),
    ] {
        let mut listed: Vec<_> = readme
            .lines()
            .filter(|row| row.starts_with('|'))
            .flat_map(|row| row.split('`').skip(1).step_by(2))
            .filter(|name| name.starts_with("uart_"))
            .collect();
        listed.sort_unstable();
        assert_eq!(listed, expected, "{file} 的工具表与注册清单不一致");
        for path in [
            "docs/MCP_CONTRACT.md",
            "skills/ser2mcp-usage/SKILL.md",
            "skills/ser2mcp-file-transfer/SKILL.md",
        ] {
            assert!(readme.contains(&format!("]({path})")), "{file} 缺少 {path}");
        }
    }
}

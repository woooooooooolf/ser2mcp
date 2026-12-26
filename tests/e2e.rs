//! 端到端集成测试：以子进程方式启动 ser2mcp 二进制，通过真实 MCP 协议
//! （JSON-RPC over stdio）验证工具注册、参数校验与错误路径。
//!
//! 不依赖真实串口硬件（打开不存在的端口用于验证错误路径）；
//! 回环硬件自测见 README。

mod common;
use common::{TempFile, call, connect};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const CLOSED: &str = "COM_SER2MCP_NONEXISTENT";

// 用包清单和本机平台共同确定要启动的程序，不执行指向包外的路径。
fn dsh_executable(root: &Path) -> PathBuf {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(root.join("package.json")).expect("发布包缺少 DSH 清单"),
    )
    .expect("DSH 清单不是合法 JSON");
    assert_eq!(manifest["name"], "dsh-ser2mcp");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "linux" => "linux",
        other => panic!("未支持的发布平台 {other}"),
    };
    assert_eq!(manifest["dsh"]["bundle"]["platforms"], json!([platform]));
    assert_eq!(manifest["dsh"]["bundle"]["patch"], "./cordis.patch.yml");
    assert_eq!(manifest["exports"]["./package.json"], "./package.json");
    assert_eq!(manifest["exports"]["./icon"], "./icon.svg");
    assert_eq!(manifest["exports"]["./locale/*.json"], "./locale/*.json");
    assert_eq!(manifest["private"], true);
    assert!(manifest.get("scripts").is_none());
    let binary = format!("ser2mcp{}", std::env::consts::EXE_SUFFIX);
    assert_eq!(manifest["exports"]["./native"], format!("./{binary}"));
    for (file, expected) in [
        (
            "cordis.patch.yml",
            include_str!("../integrations/dsh/cordis.patch.yml"),
        ),
        (
            "locale/en.json",
            include_str!("../integrations/dsh/locale/en.json"),
        ),
        (
            "locale/zh.json",
            include_str!("../integrations/dsh/locale/zh.json"),
        ),
        ("icon.svg", include_str!("../integrations/dsh/icon.svg")),
    ] {
        let contents = std::fs::read_to_string(root.join(file))
            .unwrap_or_else(|e| panic!("读取 {file} 失败: {e}"));
        assert!(
            contents.lines().eq(expected.lines()),
            "包内 {file} 与源码不一致"
        );
    }
    let path = root.join(binary);
    assert!(
        path.is_file() && !path.is_symlink(),
        "发布包缺少独立的本平台程序"
    );
    path
}

#[tokio::test]
async fn e2e_tool_registration_matches_shipped_skills() {
    // 默认验证本次 Cargo 构建。打包时先后用组装目录和解压目录验证同一份契约。
    let package = std::env::var_os("SER2MCP_TEST_PACKAGE_DIR")
        .map(|dir| PathBuf::from(dir).canonicalize().expect("发布包目录不存在"));
    let client = if let Some(root) = &package {
        let binary = dsh_executable(root);
        common::connect_command(tokio::process::Command::new(binary)).await
    } else {
        connect().await
    }
    .expect("连接 ser2mcp 失败");

    // 响应结构与并发能力独立。宿主可通过 initialize 或工具描述确认运行中的实现。
    let info = client.peer_info().expect("缺少服务初始化结果");
    let server = info.server_info.as_ref().expect("缺少 serverInfo");
    assert_eq!(server.name, "ser2mcp");
    assert_eq!(server.version, env!("CARGO_PKG_VERSION"));
    let instructions = info.instructions.as_deref().expect("缺少初始化说明");
    assert!(instructions.contains("不同串口可独立并行"));
    assert!(instructions.contains("实际入队顺序"));

    // 1. 工具注册：应包含全部 14 个工具
    let tools = client
        .list_tools(Default::default())
        .await
        .expect("list_tools 失败");
    let mut names: Vec<String> = tools.tools.iter().map(|t| t.name.to_string()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "uart_available".to_string(),
            "uart_clear".to_string(),
            "uart_close".to_string(),
            "uart_configure".to_string(),
            "uart_exchange".to_string(),
            "uart_expect".to_string(),
            "uart_expect_send".to_string(),
            "uart_list_ports".to_string(),
            "uart_open".to_string(),
            "uart_read".to_string(),
            "uart_send_cancel".to_string(),
            "uart_send_estimate".to_string(),
            "uart_send_file".to_string(),
            "uart_write".to_string(),
        ],
        "工具清单不完整"
    );

    // 直接比较仓库交付的两份 SKILL 和子进程实际公布的 Schema，避免另抄一份参数表。
    let mut documented = std::collections::BTreeSet::new();
    for (path, source) in [
        (
            "skills/ser2mcp-usage/SKILL.md",
            include_str!("../skills/ser2mcp-usage/SKILL.md"),
        ),
        (
            "skills/ser2mcp-file-transfer/SKILL.md",
            include_str!("../skills/ser2mcp-file-transfer/SKILL.md"),
        ),
    ] {
        let packaged;
        let skill = if let Some(root) = &package {
            packaged = std::fs::read_to_string(root.join(path)).expect("发布包缺少 SKILL");
            assert!(
                packaged.lines().eq(source.lines()),
                "发布包 {path} 与对应源码不一致"
            );
            packaged.as_str()
        } else {
            source
        };
        assert!(skill.contains("Ser2McpResponseV1") && skill.contains("error.device_error"));
        assert!(skill.contains("MCP_TOOL_ERROR") && skill.contains("mcp__ser2mcp__uart_available"));
        // 宿主给模型看到的名称加前缀，服务的 tools/list 和参数表始终使用原生短名。
        for alias in skill
            .split('`')
            .filter_map(|word| word.strip_prefix("mcp__ser2mcp__"))
        {
            if !alias.is_empty() {
                assert!(
                    tools.tools.iter().any(|t| t.name == alias),
                    "{path} 中的 DSH 工具名无效：{alias}"
                );
            }
        }
        assert!(skill.contains("`initialize`") && skill.contains("`instructions`"));
        assert!(skill.contains("实际入队") && skill.contains("`port_closing`"));
        let table = skill
            .split_once("## 完整参数清单")
            .unwrap()
            .1
            .split("\n## ")
            .next()
            .unwrap();
        for row in table.lines().filter(|line| line.starts_with("| `uart_")) {
            let cells: Vec<_> = row.trim_matches('|').split('|').map(str::trim).collect();
            assert_eq!(cells.len(), 3, "{row}");
            let name = cells[0].trim_matches('`');
            assert!(
                documented.insert(name.to_owned()),
                "SKILL 中重复列出 {name}"
            );
            let schema = &tools
                .tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("SKILL 包含未注册工具 {name}"))
                .input_schema;
            let required: Vec<_> = schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|v| v.as_str().unwrap())
                .collect();
            let properties = schema.get("properties").and_then(Value::as_object);
            let optional: Vec<_> = properties
                .into_iter()
                .flat_map(|p| p.keys().map(String::as_str))
                .filter(|k| !required.contains(k))
                .collect();
            for (label, cell, mut actual) in
                [("必填", cells[1], required), ("可选", cells[2], optional)]
            {
                let mut fields: Vec<_> = cell.split('`').skip(1).step_by(2).collect();
                actual.sort_unstable();
                fields.sort_unstable();
                assert_eq!(fields, actual, "{name} 的{label}参数与 SKILL 不一致");
            }
        }
    }
    assert_eq!(documented.len(), tools.tools.len(), "SKILL 有遗漏");

    for name in [
        "uart_read",
        "uart_exchange",
        "uart_expect",
        "uart_expect_send",
    ] {
        let tool = tools.tools.iter().find(|t| t.name == name).unwrap();
        let size = &tool.input_schema["properties"]["limit_bytes"];
        assert_eq!(size["minimum"].as_f64(), Some(1.0), "{name} 缺少最小页长");
        assert_eq!(
            size["maximum"].as_f64(),
            Some(1_048_576.0),
            "{name} 缺少最大页长"
        );
    }

    for tool in &tools.tools {
        assert!(tool.description.as_deref().is_some_and(|s| !s.is_empty()));
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&json!(false)),
            "{}",
            tool.name
        );
        let output = tool.output_schema.as_ref().expect("缺少 outputSchema");
        assert_eq!(output["type"], "object");
        assert_eq!(output["title"], "Ser2McpResponseV1");
        let error = &output["$defs"]["IoError"];
        assert_eq!(output["properties"]["error"]["$ref"], "#/$defs/IoError");
        let required = error["required"].as_array().unwrap();
        let expected = [
            "code",
            "stage",
            "message",
            "field",
            "written",
            "consumed_bytes",
            "chunks",
            "snapshot",
            "device_error",
        ];
        assert_eq!(required.len(), expected.len());
        for name in expected {
            assert!(
                required.iter().any(|field| field == name),
                "{} 缺少 {name}",
                tool.name
            );
            assert!(error["properties"][name].is_object());
        }
        let types = error["properties"]["device_error"]["type"]
            .as_array()
            .unwrap();
        assert_eq!(types.len(), 2);
        assert!(types.contains(&json!("null")) && types.contains(&json!("string")));
        // 入站转换最多预留 16 个可展开数字，新增参数时一起检查这个界限。
        let fields = tool.input_schema["properties"].as_object().unwrap();
        assert!(fields.values().filter(|f| f["type"] == "integer").count() <= 16);
        assert!(tool.annotations.is_some(), "{} 缺少 annotations", tool.name);
    }
    let file = tools
        .tools
        .iter()
        .find(|t| t.name == "uart_send_file")
        .unwrap();
    assert!(
        file.description
            .as_deref()
            .unwrap()
            .contains("其他串口可并行")
    );
    assert_eq!(
        file.input_schema["properties"]["expected_raw_bytes"]["minimum"].as_f64(),
        Some(0.0)
    );
    assert!(
        file.description
            .as_deref()
            .unwrap()
            .contains("expected_raw_bytes")
    );
    assert!(
        matches!(
            common::rpc_call(&client, "uart_nonexistent_tool", json!({})).await,
            Err(rmcp::service::ServiceError::McpError(_))
        ),
        "未知工具应返回 JSON-RPC 错误"
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn valid_arguments_reach_the_device_layer() {
    let client = connect().await.unwrap();
    let list = call(&client, "uart_list_ports", json!({})).await.unwrap();
    assert!(list["ports"].is_array());
    let status = call(&client, "uart_available", json!({"port":CLOSED}))
        .await
        .unwrap();
    assert_eq!(status["open"], false);
    assert_eq!(status["pending"], false);
    let open_error = call(&client, "uart_open", json!({"port":CLOSED}))
        .await
        .unwrap_err();
    assert_ne!(open_error["code"], "invalid_argument");
    let status = call(&client, "uart_available", json!({"port":CLOSED}))
        .await
        .unwrap();
    assert_eq!(status["open"], false);

    for (tool, mut args) in [
        (
            "uart_read",
            json!({"read_mode":"text-escaped","timeout_ms":100}),
        ),
        ("uart_read", json!({"snapshot_id":"stale","offset":0})),
        ("uart_write", json!({"data":"41"})),
        ("uart_write", json!({"data":"","newline":"lf"})),
        ("uart_write", json!({"data":"0x41, 4243;0X44"})),
        (
            "uart_exchange",
            json!({"data":"x","mode":"text","newline":"crlf","timeout_ms":100}),
        ),
        (
            "uart_expect",
            json!({"pattern":"41 42","data":"x","mode":"text","newline":"lf","timeout_ms":100}),
        ),
        (
            "uart_expect",
            json!({"pattern":"41 42","match_scope":"new","ignore_ansi":true,"timeout_ms":100}),
        ),
        (
            "uart_expect_send",
            json!({"pattern":"41","reply":"x","reply_mode":"text","newline":"crlf"}),
        ),
        ("uart_configure", json!({"baudrate":115200})),
        ("uart_clear", json!({})),
        ("uart_close", json!({})),
        ("uart_send_cancel", json!({})),
    ] {
        args["port"] = json!(CLOSED);
        let error = call(&client, tool, args).await.unwrap_err();
        assert_eq!(error["code"], "port_not_open", "{tool}");
        let stage = match tool {
            "uart_close" => "close",
            "uart_send_cancel" => "cancel",
            _ => "prepare",
        };
        assert_eq!(error["stage"], stage, "{tool}");
        assert_eq!(error["written"], 0);
    }
    client.cancel().await.unwrap();
}

async fn invalid(
    client: &rmcp::Peer<rmcp::RoleClient>,
    tool: &str,
    args: Value,
    field: Option<&str>,
) {
    let error = call(client, tool, args.clone()).await.unwrap_err();
    assert_eq!(error["code"], "invalid_argument", "{tool} {args}");
    assert_eq!(error["stage"], "validate", "{tool} {args}");
    assert_eq!(error["field"], json!(field), "{tool} {args}");
    assert_eq!(error["written"], 0);
    assert_eq!(error["consumed_bytes"], 0);
    assert!(error["chunks"].is_null() && error["snapshot"].is_null());
}

#[tokio::test]
async fn invalid_arguments_use_one_tool_error_contract_before_io() {
    let client = connect().await.unwrap();
    invalid(
        &client,
        "uart_list_ports",
        json!({"extra":true}),
        Some("extra"),
    )
    .await;
    invalid(&client, "uart_read", json!({}), Some("port")).await;
    invalid(&client, "uart_write", json!({"port":CLOSED}), Some("data")).await;
    invalid(
        &client,
        "uart_available",
        json!({"port":null}),
        Some("port"),
    )
    .await;
    invalid(&client, "uart_open", json!({"port":123}), Some("port")).await;
    invalid(
        &client,
        "uart_expect_send",
        json!({"port":CLOSED,"pattern":"41"}),
        Some("reply"),
    )
    .await;
    for (tool, mut rest, field) in [
        ("uart_configure", json!({}), None),
        (
            "uart_configure",
            json!({"buffer_size":65536}),
            Some("buffer_size"),
        ),
        (
            "uart_configure",
            json!({"read_timeout_ms":300001}),
            Some("read_timeout_ms"),
        ),
        (
            "uart_open",
            json!({"buffer_size":16*1024*1024+1}),
            Some("buffer_size"),
        ),
        (
            "uart_open",
            json!({"discard_on_open":null}),
            Some("discard_on_open"),
        ),
        ("uart_open", json!({"baudrate":"115200"}), Some("baudrate")),
        ("uart_open", json!({"parity":"EVEN"}), Some("parity")),
        (
            "uart_open",
            json!({"flow_control":"HARDWARE"}),
            Some("flow_control"),
        ),
        (
            "uart_read",
            json!({"read_mode":"base64"}),
            Some("read_mode"),
        ),
        ("uart_read", json!({"read_mode":"TeXt"}), Some("read_mode")),
        ("uart_read", json!({"read_mode":null}), Some("read_mode")),
        ("uart_read", json!({"timeout_ms":-1}), Some("timeout_ms")),
        (
            "uart_read",
            json!({"timeout_ms":300001}),
            Some("timeout_ms"),
        ),
        ("uart_read", json!({"idle_ms":300001}), Some("idle_ms")),
        ("uart_read", json!({"max_bytes":0}), Some("max_bytes")),
        (
            "uart_read",
            json!({"max_bytes":16777217}),
            Some("max_bytes"),
        ),
        ("uart_read", json!({"snapshot_id":"stale"}), Some("offset")),
        ("uart_read", json!({"offset":0}), Some("snapshot_id")),
        (
            "uart_read",
            json!({"snapshot_id":"   ","offset":0}),
            Some("snapshot_id"),
        ),
        (
            "uart_read",
            json!({"snapshot_id":"stale","offset":16777216}),
            Some("offset"),
        ),
        (
            "uart_read",
            json!({"snapshot_id":"stale","offset":0,"idle_ms":0}),
            Some("idle_ms"),
        ),
        (
            "uart_read",
            json!({"snapshot_id":"stale","offset":0,"max_bytes":1}),
            Some("max_bytes"),
        ),
        (
            "uart_read",
            json!({"snapshot_id":"stale","offset":0,"timeout_ms":0}),
            Some("timeout_ms"),
        ),
        ("uart_write", json!({"data":"zz"}), Some("data")),
        ("uart_write", json!({"data":""}), Some("data")),
        ("uart_write", json!({"data":"0x1 0x2"}), Some("data")),
        ("uart_write", json!({"data":"0x"}), Some("data")),
        (
            "uart_write",
            json!({"data":"41","mode":"HEX"}),
            Some("mode"),
        ),
        (
            "uart_write",
            json!({"data":"41","mode":"text-escaped"}),
            Some("mode"),
        ),
        (
            "uart_write",
            json!({"data":"41","newline":"cr"}),
            Some("newline"),
        ),
        (
            "uart_exchange",
            json!({"data":"x","mode":"text","timeout_ms":300001}),
            Some("timeout_ms"),
        ),
        ("uart_expect", json!({"pattern":""}), Some("pattern")),
        ("uart_expect", json!({"pattern":"zz"}), Some("pattern")),
        (
            "uart_expect",
            json!({"pattern":"41","pattern_mode":"base64"}),
            Some("pattern_mode"),
        ),
        (
            "uart_expect",
            json!({"pattern":"41","match_scope":"future"}),
            Some("match_scope"),
        ),
        (
            "uart_expect",
            json!({"pattern":"41","timeout_ms":300001}),
            Some("timeout_ms"),
        ),
        (
            "uart_expect",
            json!({"pattern":"41","mode":"text"}),
            Some("mode"),
        ),
        (
            "uart_expect",
            json!({"pattern":"41","newline":"lf"}),
            Some("newline"),
        ),
        (
            "uart_expect_send",
            json!({"pattern":"41","reply":""}),
            Some("reply"),
        ),
        (
            "uart_expect_send",
            json!({"pattern":"41","reply":"","reply_mode":"text","newline":"lf"}),
            Some("reply"),
        ),
        (
            "uart_expect_send",
            json!({"pattern":"41","reply":"42","match_scope":"future"}),
            Some("match_scope"),
        ),
        (
            "uart_expect_send",
            json!({"pattern":"41","reply":"42","newline_typo":"crlf"}),
            Some("newline_typo"),
        ),
        (
            "uart_send_file",
            json!({"path":"missing.bin","chunk_size":0}),
            Some("chunk_size"),
        ),
        (
            "uart_send_file",
            json!({"path":"missing.bin","gap_ms":60001}),
            Some("gap_ms"),
        ),
        (
            "uart_send_file",
            json!({"path":"missing.bin","mode":"hex"}),
            Some("mode"),
        ),
        (
            "uart_send_file",
            json!({"path":"missing.bin","max_duration_ms":0}),
            Some("max_duration_ms"),
        ),
    ] {
        rest["port"] = json!(CLOSED);
        invalid(&client, tool, rest, field).await;
    }
    for (tool, args) in [
        ("uart_read", json!({})),
        ("uart_exchange", json!({"data":"41"})),
        ("uart_expect", json!({"pattern":"41","data":"43"})),
        ("uart_expect_send", json!({"pattern":"41","reply":"42"})),
    ] {
        for size in [0, 1, 1_048_576, 1_048_577] {
            let mut args = args.clone();
            args["port"] = json!(CLOSED);
            args["limit_bytes"] = json!(size);
            if (1..=1_048_576).contains(&size) {
                assert_eq!(
                    call(&client, tool, args).await.unwrap_err()["code"],
                    "port_not_open"
                );
            } else {
                invalid(&client, tool, args, Some("limit_bytes")).await;
            }
        }
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn estimates_and_file_errors_distinguish_validation_files_and_ports() {
    let client = connect().await.unwrap();
    let tmp = TempFile::new("send", b"hello ser2mcp send file 0123456789");
    let file_size = tmp.path.metadata().unwrap().len();
    let raw = call(
        &client,
        "uart_send_estimate",
        json!({"path":tmp.path,"mode":"text","chunk_size":64,"baudrate":115200}),
    )
    .await
    .unwrap();
    assert_eq!(raw["file_size"], file_size);
    assert_eq!(raw["est_sent_bytes"], file_size);
    assert_eq!(raw["mode"], "text");
    assert_eq!(raw["est_chunks"], file_size.div_ceil(64));
    assert!(raw["est_time_ms"].as_u64().unwrap() > 0);
    let encoded = call(
        &client,
        "uart_send_estimate",
        json!({"path":tmp.path,"mode":"base64","chunk_size":64}),
    )
    .await
    .unwrap();
    assert_eq!(encoded["mode"], "base64");
    assert!(encoded["est_sent_bytes"].as_u64().unwrap() > file_size);
    assert_eq!(encoded["est_chunks"], 2);
    let missing = tmp.path.with_extension("missing");
    for path in [missing.as_path(), std::path::Path::new(".")] {
        let error = call(&client, "uart_send_estimate", json!({"path":path}))
            .await
            .unwrap_err();
        assert_eq!(error["code"], "file_access");
        assert_eq!(error["stage"], "file_open");
        assert_eq!(error["written"], 0);
    }
    for (key, value) in [
        ("chunk_size", json!(0)),
        ("chunk_size", json!(1_048_577)),
        ("mode", json!("hex")),
        ("baudrate", json!(49)),
        ("baudrate", json!(4_000_001)),
    ] {
        let mut args = json!({"path": &missing});
        args[key] = value;
        invalid(&client, "uart_send_estimate", args, Some(key)).await;
    }
    for baud in [50, 4_000_000] {
        let result = call(
            &client,
            "uart_send_estimate",
            json!({"path":tmp.path,"baudrate":baud}),
        )
        .await
        .unwrap();
        assert_eq!(result["baudrate"], baud);
    }
    // 绑定关闭的端口应先于文件访问，不泄漏路径是否存在，也不会启动发送。
    for path in [
        tmp.path.as_path(),
        missing.as_path(),
        std::path::Path::new("."),
    ] {
        let error = call(
            &client,
            "uart_send_file",
            json!({"port":CLOSED,"path":path,"expected_raw_bytes":0}),
        )
        .await
        .unwrap_err();
        assert_eq!(error["code"], "port_not_open");
        assert_eq!(error["stage"], "prepare");
        assert_eq!(error["written"], 0);
    }
    client.cancel().await.unwrap();
}

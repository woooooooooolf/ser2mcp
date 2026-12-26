//! 集成测试共用的 stdio 客户端与临时文件。
mod schema;
use rmcp::{
    ClientHandler, RmcpError, ServiceExt,
    model::{CallToolRequestParams, CallToolResponse, CallToolResult},
    transport::TokioChildProcess,
};
use serde_json::Value;
use std::path::PathBuf;
use tokio::process::Command;
#[derive(Clone, Default)]
pub struct TestClient;

impl ClientHandler for TestClient {}

pub async fn connect() -> anyhow::Result<rmcp::service::RunningService<rmcp::RoleClient, TestClient>>
{
    connect_command(Command::new(env!("CARGO_BIN_EXE_ser2mcp"))).await
}

/// 允许用子进程专属的运行时选项验证真实服务，不修改测试进程的环境。
pub async fn connect_command(
    command: Command,
) -> anyhow::Result<rmcp::service::RunningService<rmcp::RoleClient, TestClient>> {
    let client = TestClient
        .serve(
            TokioChildProcess::new(command)
                .map_err(RmcpError::transport_creation::<TokioChildProcess>)?,
        )
        .await?;
    schema::init(client.list_tools(Default::default()).await?.tools);
    Ok(client)
}

pub async fn rpc_call(
    client: &rmcp::Peer<rmcp::RoleClient>,
    name: &str,
    args: Value,
) -> Result<CallToolResult, rmcp::service::ServiceError> {
    match client
        .call_tool_once(
            CallToolRequestParams::new(name.to_string())
                .with_arguments(args.as_object().expect("args 必须是对象").clone()),
        )
        .await?
    {
        CallToolResponse::Complete(r) => {
            schema::verify(name, &args, &r);
            Ok(r)
        }
        other => panic!("意外响应类型: {other:?}"),
    }
}

/// 已知工具的执行错误属于 MCP 结果。协议错误应由直接调用 rpc_call 的用例显式检查。
pub async fn call(
    client: &rmcp::Peer<rmcp::RoleClient>,
    name: &str,
    args: Value,
) -> Result<Value, Value> {
    let reply = rpc_call(client, name, args)
        .await
        .unwrap_or_else(|e| panic!("{name} 返回协议错误: {e}"));
    decode_reply(reply)
}

/// 核对从 stdio 收到的两份完整 JSON，再将业务对象交给测试。大响应不写入断言日志。
pub fn decode_reply(reply: CallToolResult) -> Result<Value, Value> {
    let mut wire = reply.structured_content.expect("缺少 structuredContent");
    let [block] = reply.content.as_slice() else {
        panic!("应有一个 JSON 文本副本")
    };
    let text = &block.as_text().expect("缺少 JSON 文本副本").text;
    let legacy: Value = serde_json::from_str(text).expect("文本副本必须是有效 JSON");
    assert!(legacy == wire, "文本副本与 structuredContent 不一致");
    let object = wire.as_object_mut().expect("外壳必须是对象");
    assert_eq!(object.len(), 2, "外壳只能包含 ok 和相应结果");
    let ok = object
        .remove("ok")
        .and_then(|v| v.as_bool())
        .expect("ok 必须是布尔值");
    assert_eq!(reply.is_error, Some(!ok), "isError 与 ok 不一致");
    if ok {
        let result = object.remove("result").expect("成功响应缺少 result");
        assert!(result.is_object());
        return Ok(result);
    }
    let error = object.remove("error").expect("失败响应缺少 error");
    let fields = error.as_object().expect("error 必须是对象");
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
    assert_eq!(fields.len(), expected.len());
    for key in expected {
        assert!(fields.contains_key(key), "error 缺少 {key}");
    }
    for key in ["code", "stage"] {
        let label = error[key].as_str().unwrap();
        assert!(label.split('_').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }));
    }
    assert!(error["message"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(error["field"].is_null() || error["field"].is_string());
    assert!(error["written"].is_u64() && error["consumed_bytes"].is_u64());
    assert!(error["chunks"].is_null() || error["chunks"].is_u64());
    assert!(error["snapshot"].is_null() || error["snapshot"].is_object());
    assert!(error["device_error"].is_null() || error["device_error"].is_string());
    Err(error)
}

pub struct TempFile {
    pub path: PathBuf,
}

impl TempFile {
    pub fn new(name: &str, content: &[u8]) -> Self {
        // 进程内唯一计数器避免并行测试临时文件命名冲突（as_nanos 可能碰撞）。
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ser2mcp-test-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&path, content).expect("写临时文件失败");
        Self { path }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

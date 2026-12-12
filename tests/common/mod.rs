//! 集成测试共用的 stdio 客户端与临时文件。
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
    let bin = env!("CARGO_BIN_EXE_ser2mcp");
    let client = TestClient
        .serve(
            TokioChildProcess::new(Command::new(bin))
                .map_err(RmcpError::transport_creation::<TokioChildProcess>)?,
        )
        .await?;
    Ok(client)
}

pub async fn call(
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
        CallToolResponse::Complete(r) => Ok(r),
        other => panic!("意外响应类型: {other:?}"),
    }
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

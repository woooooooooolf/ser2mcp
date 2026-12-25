//! 延迟探针：通过真实 MCP 协议（JSON-RPC over stdio）驱动 ser2mcp，
//! 访问真实串口设备（例如 COM27 上的 Linux 开发板），测量各工具的往返延迟，
//! 用于评估“AI 助手通过 ser2mcp 访问串口设备”的端到端延迟是否可接受。
//!
//! 用法:
//! ```bash
//! cargo build --locked --release                     # 先构建 ser2mcp 本体
//! cargo run --locked --release --example latency_probe -- COM27 [baudrate] [idle_ms] [iters]
//! cargo run --locked --release --example latency_probe -- bench  COM27 [baudrate] [idle_ms] [iters] [read_timeout_ms]
//! # read_timeout_ms 缺省时使用 ser2mcp 服务端默认值，也可显式传入（如 100 / 1000）做对比
//! cargo run --locked --release --example latency_probe -- benchw COM27 [iters]            # 只测 uart_write 路径
//! # 默认: COM27 115200 idle_ms=300 iters=5
//! ```
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use rmcp::{
    ClientHandler, RmcpError, ServiceExt,
    model::{CallToolRequestParams, CallToolResult},
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use tokio::process::Command;

#[derive(Clone, Default)]
struct TestClient;

impl ClientHandler for TestClient {}

fn server_bin() -> PathBuf {
    if let Some(p) = std::env::var_os("CARGO_BIN_EXE_ser2mcp") {
        return PathBuf::from(p);
    }
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    let name = format!("ser2mcp{suffix}");
    let release = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("release")
        .join(&name);
    if release.exists() {
        return release;
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("debug")
        .join(name)
}

async fn connect() -> anyhow::Result<rmcp::service::RunningService<rmcp::RoleClient, TestClient>> {
    let bin = server_bin();
    println!("启动 ser2mcp: {}", bin.display());
    let mut cmd = Command::new(bin);
    cmd.env("RUST_LOG", "error");
    let client = TestClient
        .serve(
            TokioChildProcess::new(cmd)
                .map_err(RmcpError::transport_creation::<TokioChildProcess>)?,
        )
        .await?;
    Ok(client)
}

async fn call(
    client: &rmcp::service::RunningService<rmcp::RoleClient, TestClient>,
    name: &str,
    args: Value,
) -> Result<CallToolResult, rmcp::service::ServiceError> {
    client
        .call_tool(
            CallToolRequestParams::new(name.to_string())
                .with_arguments(args.as_object().expect("args 必须是对象").clone()),
        )
        .await
}

fn stats(label: &str, samples: &[f64]) {
    if samples.is_empty() {
        println!("{label}: (无样本)");
        return;
    }
    let mut s = samples.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let min = s[0];
    let max = s[s.len() - 1];
    let avg = s.iter().sum::<f64>() / s.len() as f64;
    let mid = (s[(s.len() - 1) / 2] + s[s.len() / 2]) / 2.0;
    let p95 = s[(s.len() * 95).div_ceil(100) - 1];
    println!(
        "{label}: n={} min={:.1}ms median={:.1}ms avg={:.1}ms p95={:.1}ms max={:.1}ms",
        s.len(),
        min,
        mid,
        avg,
        p95,
        max
    );
}

fn short_text(v: &Value, max: usize) -> String {
    let t = v
        .get("data")
        .and_then(|d| d.as_str())
        .unwrap_or("(无 data)")
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    if t.len() <= max {
        t
    } else {
        let mut end = max;
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...({}B)", &t[..end], t.len())
    }
}

async fn exchange_once(
    client: &rmcp::service::RunningService<rmcp::RoleClient, TestClient>,
    port: &str,
    data: &str,
    idle_ms: u64,
    timeout_ms: u64,
) -> Result<(f64, Value), String> {
    let t0 = Instant::now();
    let r = call(
        client,
        "uart_exchange",
        json!({
            "port": port,
            "data": data,
            "mode": "text",
            "idle_ms": idle_ms,
            "timeout_ms": timeout_ms,
            "limit_bytes": ser2mcp::manager::DEFAULT_BUFFER_SIZE,
            "read_mode": "text-escaped",
        }),
    )
    .await
    .map_err(|e| format!("call_tool 失败: {e:?}"))?;
    let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
    if r.is_error.unwrap_or(false) {
        return Err(format!("工具返回错误: {r:?}"));
    }
    let v = r.structured_content.ok_or("工具缺少结构化结果")?;
    Ok((elapsed, v))
}

// 由 shell 拼出本轮独有的完整标记，避免命令回显或上一轮的响应被计入。
fn tagged_command(command: &str, sequence: usize) -> (String, String) {
    let marker = format!("S{sequence}X");
    let echo = format!("echo S'{sequence}'X\r");
    let data = if command == "echo" {
        echo
    } else {
        format!("{command} && {echo}")
    };
    (data, marker)
}

#[derive(Debug, PartialEq, Eq)]
enum Sample {
    Success,
    Timeout,
    EchoOnly,
    Overflow,
    MissingResponse,
}

fn classify_sample(response: &Value, command: &str, marker: &str) -> Sample {
    if response["reason"] == "device_error"
        || !response["read_error"].is_null()
        || response["snapshot"]["remaining_bytes"]
            .as_u64()
            .unwrap_or_default()
            > 0
    {
        return Sample::MissingResponse;
    }
    if response["reason"] == "timeout" {
        return Sample::Timeout;
    }
    if response["overflow_delta"] != 0 {
        return Sample::Overflow;
    }
    let data = response["data"].as_str().unwrap_or_default();
    if response["new_data_observed"] == true && data.contains(marker) {
        Sample::Success
    } else if data.contains(command.trim_end_matches('\r')) {
        Sample::EchoOnly
    } else {
        Sample::MissingResponse
    }
}

async fn measure_exchanges(
    client: &rmcp::service::RunningService<rmcp::RoleClient, TestClient>,
    port: &str,
    command: &str,
    idle_ms: u64,
    iters: usize,
    sequence: &mut usize,
) -> Vec<f64> {
    let mut samples = Vec::new();
    let mut timeouts = 0;
    let mut echoes = 0;
    println!("\n--- uart_exchange {command} (idle={idle_ms}ms) ---");
    for i in 0..iters {
        *sequence += 1;
        let (data, marker) = tagged_command(command, *sequence);
        match exchange_once(client, port, &data, idle_ms, 5000).await {
            Ok((elapsed, response)) => {
                let status = classify_sample(&response, &data, &marker);
                match status {
                    Sample::Success => samples.push(elapsed),
                    Sample::Timeout => timeouts += 1,
                    Sample::EchoOnly => echoes += 1,
                    _ => {}
                }
                println!(
                    "  [{i:>2}] {status:?} {elapsed:8.1}ms bytes={} reason={} overflow={} data={}",
                    response["bytes"],
                    response["reason"],
                    response["overflow_delta"],
                    short_text(&response, 80),
                );
            }
            Err(e) => println!("  [{i:>2}] ERROR {e}"),
        }
    }
    stats(
        &format!("uart_exchange {command} (idle={idle_ms}ms)"),
        &samples,
    );
    println!(
        "有效 {}，超时 {timeouts}，仅回显 {echoes}，其他失败 {}",
        samples.len(),
        iters - samples.len() - timeouts - echoes
    );
    samples
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.first().map(|s| s.as_str()) == Some("bench") {
        bench_mode(&args[1..]).await;
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("benchw") {
        bench_write_mode(&args[1..]).await;
        return;
    }

    let port = args.first().cloned().unwrap_or_else(|| "COM27".to_string());
    let baudrate: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(115200);
    let idle_ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(300);
    let iters: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(5);

    println!("=== ser2mcp 延迟探针 ===");
    println!("端口={port} 波特率={baudrate} idle_ms={idle_ms} iters={iters}");

    let client = connect().await.expect("连接 ser2mcp 失败");

    // 1. 协议/工具层开销
    let t0 = Instant::now();
    let tools = client
        .list_tools(Default::default())
        .await
        .expect("list_tools 失败");
    println!(
        "list_tools: {:.1}ms, {} 个工具",
        t0.elapsed().as_secs_f64() * 1000.0,
        tools.tools.len()
    );

    let t0 = Instant::now();
    let r = call(&client, "uart_list_ports", json!({}))
        .await
        .expect("uart_list_ports 失败");
    println!(
        "uart_list_ports: {:.1}ms",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    if let Some(v) = &r.structured_content {
        println!("  ports: {v}");
    }

    // 2. 打开串口
    let t0 = Instant::now();
    let r = call(
        &client,
        "uart_open",
        json!({
            "port": port,
            "baudrate": baudrate,
            "buffer_size": 1048576,
            "discard_on_open": true,
        }),
    )
    .await
    .expect("uart_open 失败");
    println!(
        "uart_open: {:.1}ms, is_error={}",
        t0.elapsed().as_secs_f64() * 1000.0,
        r.is_error.unwrap_or(false)
    );
    if let Some(v) = &r.structured_content {
        println!("  {v}");
    }
    if r.is_error.unwrap_or(false) {
        eprintln!("打开串口失败，中止。");
        return;
    }

    // 3. 状态查询（无串口等待，近似 MCP 协议净开销）
    let mut avail = Vec::new();
    for i in 0..iters {
        let t0 = Instant::now();
        match call(&client, "uart_available", json!({"port": port})).await {
            Ok(r) if !r.is_error.unwrap_or(false) => {
                avail.push(t0.elapsed().as_secs_f64() * 1000.0);
                if avail.len() == 1 {
                    println!(
                        "  uart_available: {}",
                        r.structured_content.unwrap_or_default()
                    );
                }
            }
            other => eprintln!("  [{i:>2}] uart_available 失败 {other:?}"),
        }
    }
    stats("uart_available (协议净开销)", &avail);

    // 4–5. Linux shell 往返延迟，含短 idle 的对照组。
    let mut sequence = 0;
    for (command, idle) in [
        ("echo", idle_ms),
        ("uname -a", idle_ms),
        ("ls /", idle_ms),
        ("cat /proc/cpuinfo | head -3", idle_ms),
        ("echo", 50),
        ("uname -a", 50),
        ("echo", 30),
        ("uname -a", 30),
    ] {
        measure_exchanges(&client, &port, command, idle, iters, &mut sequence).await;
    }

    // 6. 只写（fire-and-forget）与无数据读取的延迟
    let t0 = Instant::now();
    let r = call(
        &client,
        "uart_write",
        json!({"port": port, "data": "echo fire_and_forget\r", "mode": "text"}),
    )
    .await
    .expect("uart_write 失败");
    println!(
        "\nuart_write (只发不等): {:.1}ms, {r:?}",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    let t0 = Instant::now();
    let r = call(
        &client,
        "uart_read",
        json!({"port": port, "idle_ms": 100, "timeout_ms": 1500, "read_mode": "text"}),
    )
    .await
    .expect("uart_read 失败");
    let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
    println!("uart_read (排空上一条命令): {elapsed:.1}ms, {r:?}");
    if let Some(v) = &r.structured_content {
        println!("  data={}", short_text(v, 120));
    }

    // 7. 关闭
    let t0 = Instant::now();
    let r = call(&client, "uart_close", json!({"port": port}))
        .await
        .expect("uart_close 失败");
    println!(
        "uart_close: {:.1}ms, {r:?}",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    client.cancel().await.expect("关闭客户端失败");
    println!("\n=== 探针完成 ===");
}

async fn bench_mode(args: &[String]) {
    let port = args.first().cloned().unwrap_or_else(|| "COM27".to_string());
    let baudrate: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(115200);
    let idle_ms: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(300);
    let iters: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(30);
    let read_timeout_ms: Option<u64> = args.get(4).and_then(|s| s.parse().ok());

    println!(
        "=== bench: 端口={port} 波特率={baudrate} idle_ms={idle_ms} iters={iters} read_timeout_ms={} ===",
        read_timeout_ms.map(|v| v.to_string()).unwrap_or_else(|| {
            format!("默认({}ms)", ser2mcp::manager::DEFAULT_READ_TIMEOUT_MS)
        })
    );

    let client = connect().await.expect("连接 ser2mcp 失败");
    let mut open_args = json!({
        "port": port,
        "baudrate": baudrate,
        "buffer_size": 1048576,
        "discard_on_open": true,
    });
    if let Some(v) = read_timeout_ms {
        open_args["read_timeout_ms"] = json!(v);
    }
    let r = call(&client, "uart_open", open_args)
        .await
        .expect("uart_open 失败");
    if r.is_error.unwrap_or(false) {
        eprintln!("打开串口失败: {r:?}");
        return;
    }

    let mut sequence = 0;
    let samples = measure_exchanges(&client, &port, "echo", idle_ms, iters, &mut sequence).await;
    let spikes = samples.iter().filter(|t| **t > 1000.0).count();
    println!(
        ">1s 尖峰: {spikes}/{} ({:.1}%)",
        samples.len(),
        spikes as f64 / samples.len().max(1) as f64 * 100.0
    );

    let _ = call(&client, "uart_close", json!({"port": port}))
        .await
        .expect("uart_close 失败");
    client.cancel().await.expect("关闭客户端失败");
}

async fn bench_write_mode(args: &[String]) {
    let port = args.first().cloned().unwrap_or_else(|| "COM27".to_string());
    let iters: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(30);

    println!("=== benchw: 端口={port} iters={iters}（仅 uart_write，不含 idle 等待）===");
    let client = connect().await.expect("连接 ser2mcp 失败");
    let r = call(
        &client,
        "uart_open",
        json!({
            "port": port,
            "baudrate": 115200,
            "buffer_size": 1048576,
            "discard_on_open": true,
        }),
    )
    .await
    .expect("uart_open 失败");
    if r.is_error.unwrap_or(false) {
        eprintln!("打开串口失败: {r:?}");
        return;
    }

    let mut samples = Vec::new();
    let command = "echo ok\r";
    for i in 0..iters {
        let t0 = Instant::now();
        let result = call(
            &client,
            "uart_write",
            json!({"port": port, "data": command, "mode": "text"}),
        )
        .await;
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok(r)
                if !r.is_error.unwrap_or(false)
                    && r.structured_content
                        .as_ref()
                        .is_some_and(|v| v["written"] == command.len()) =>
            {
                samples.push(elapsed);
                println!("  [{i:>2}] {elapsed:8.1}ms  written={}", command.len());
            }
            other => eprintln!("  [{i:>2}] 写入失败或字节数不符 {other:?}"),
        }
    }
    println!("写入失败 {} 次", iters - samples.len());
    stats("uart_write 汇总（MCP+写入净开销）", &samples);

    let _ = call(&client, "uart_close", json!({"port": port}))
        .await
        .expect("uart_close 失败");
    client.cancel().await.expect("关闭客户端失败");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_respects_utf8_boundaries() {
        let data = json!({"data": "A中🙂"});
        assert_eq!(short_text(&data, 2), "A...(8B)");
        assert_eq!(short_text(&data, 7), "A中...(8B)");
        assert_eq!(short_text(&data, 8), "A中🙂");
    }

    #[test]
    fn only_current_output_counts_as_a_response() {
        for command in ["echo", "ls /"] {
            let (sent, marker) = tagged_command(command, 12);
            let (_, old_marker) = tagged_command(command, 1);
            assert!(!sent.contains(&marker));
            let mut response = json!({
                "reason": "idle", "overflow_delta": 0, "new_data_observed": true,
                "data": sent.trim_end(),
            });
            assert_eq!(classify_sample(&response, &sent, &marker), Sample::EchoOnly);
            response["data"] = json!(old_marker);
            assert_eq!(
                classify_sample(&response, &sent, &marker),
                Sample::MissingResponse
            );
            response["data"] = json!(marker);
            assert_eq!(classify_sample(&response, &sent, &marker), Sample::Success);
        }
    }

    #[test]
    fn excludes_unreliable_timing_samples() {
        let (command, marker) = tagged_command("echo", 1);
        let mut response = json!({
            "data": marker, "new_data_observed": true, "reason": "timeout", "overflow_delta": 0
        });
        assert_eq!(
            classify_sample(&response, &command, &marker),
            Sample::Timeout
        );
        response["reason"] = json!("idle");
        response["overflow_delta"] = json!(4);
        assert_eq!(
            classify_sample(&response, &command, &marker),
            Sample::Overflow
        );
        response["overflow_delta"] = json!(0);
        response["reason"] = json!("device_error");
        assert_eq!(
            classify_sample(&response, &command, &marker),
            Sample::MissingResponse
        );
        response["reason"] = json!("idle");
        response["snapshot"] = json!({"remaining_bytes":1});
        assert_eq!(
            classify_sample(&response, &command, &marker),
            Sample::MissingResponse
        );
        response["snapshot"] = Value::Null;
        response["new_data_observed"] = json!(false);
        assert_eq!(
            classify_sample(&response, &command, &marker),
            Sample::MissingResponse
        );
    }
}

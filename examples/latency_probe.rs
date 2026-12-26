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
//! # 必须指定端口，探针会向设备发送 Linux shell 命令并清除打开时的旧输入。
//! # 超时与仅回显继续计数，检测到覆盖、设备异常或未取余页时停止后续发送。
//! # benchw 每次写入后在计时外查询 uart_available。
//! # 省略可选项时使用 115200、idle_ms=300，普通模式 5 轮，bench/benchw 30 轮。
//! # iters 允许 1..=1000000。默认运行与探针同一构建目录下的服务，可用
//! # CARGO_BIN_EXE_ser2mcp 指定路径。启动后先检查服务版本及所需工具的输出契约。
//! ```
use std::{path::PathBuf, time::Instant};

use anyhow::{Context, ensure};
use rmcp::{
    ClientHandler, RmcpError, ServiceExt,
    model::{CallToolRequestParams, JsonObject, Tool},
    transport::TokioChildProcess,
};
use ser2mcp::manager;
use serde_json::{Value, json};
use tokio::process::Command;

#[derive(Clone, Default)]
struct TestClient;

impl ClientHandler for TestClient {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Probe,
    Bench,
    BenchWrite,
}

impl Mode {
    fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Probe => &[
                "uart_list_ports",
                "uart_open",
                "uart_available",
                "uart_exchange",
                "uart_write",
                "uart_read",
                "uart_close",
            ],
            Self::Bench => &["uart_open", "uart_exchange", "uart_close"],
            Self::BenchWrite => &["uart_open", "uart_write", "uart_available", "uart_close"],
        }
    }
}

#[derive(Debug)]
struct Options<'a> {
    mode: Mode,
    port: &'a str,
    baudrate: u32,
    idle_ms: u64,
    iters: usize,
    read_timeout_ms: Option<u64>,
}

fn number(value: &str, name: &str, min: u64, max: u64) -> anyhow::Result<u64> {
    let n = value
        .parse::<u64>()
        .with_context(|| format!("{name} 需要整数，收到 {value:?}"))?;
    ensure!(
        (min..=max).contains(&n),
        "{name} 要求 {min}..={max}，收到 {value:?}"
    );
    Ok(n)
}

fn parse_args(args: &[String]) -> anyhow::Result<Options<'_>> {
    let (mode, rest) = match args.split_first() {
        Some((flag, rest)) if flag == "bench" => (Mode::Bench, rest),
        Some((flag, rest)) if flag == "benchw" => (Mode::BenchWrite, rest),
        _ => (Mode::Probe, args),
    };
    let (port, params) = rest.split_first().context("缺少端口")?;
    ensure!(
        !port.is_empty()
            && port.trim() == port
            && !port.starts_with('-')
            && !port.contains(char::is_control),
        "请明确指定非空串口名称"
    );
    let mut options = Options {
        mode,
        port,
        baudrate: manager::DEFAULT_BAUDRATE,
        idle_ms: manager::DEFAULT_IDLE_MS,
        iters: if mode == Mode::Probe { 5 } else { 30 },
        read_timeout_ms: None,
    };
    let mut values = params.iter();
    if mode != Mode::BenchWrite {
        if let Some(baud) = values.next() {
            options.baudrate = number(
                baud,
                "baudrate",
                manager::MIN_BAUDRATE.into(),
                manager::MAX_BAUDRATE.into(),
            )? as u32;
        }
        if let Some(idle) = values.next() {
            options.idle_ms = number(idle, "idle_ms", 0, manager::MAX_READ_TIMEOUT_MS)?;
        }
    }
    if let Some(iters) = values.next() {
        options.iters = number(iters, "iters", 1, 1_000_000)? as usize;
    }
    if mode == Mode::Bench
        && let Some(timeout) = values.next()
    {
        options.read_timeout_ms = Some(number(
            timeout,
            "read_timeout_ms",
            0,
            manager::MAX_READ_TIMEOUT_MS,
        )?);
    }
    ensure!(values.next().is_none(), "多余的命令行参数");
    Ok(options)
}

fn server_bin() -> anyhow::Result<PathBuf> {
    let path = match std::env::var_os("CARGO_BIN_EXE_ser2mcp") {
        Some(path) => PathBuf::from(path),
        None => {
            // Cargo 将示例置于 <profile>/examples/，与当前构建使用相同的目标和配置。
            let exe = std::env::current_exe()?;
            exe.parent()
                .and_then(|p| p.parent())
                .context("无法确定示例构建目录")?
                .join(format!("ser2mcp{}", std::env::consts::EXE_SUFFIX))
        }
    };
    ensure!(
        path.is_file(),
        "找不到服务程序 {}，请先用相同构建配置编译 ser2mcp",
        path.display()
    );
    Ok(path.canonicalize()?)
}

type Client = rmcp::service::RunningService<rmcp::RoleClient, TestClient>;

async fn connect() -> anyhow::Result<Client> {
    let bin = server_bin()?;
    println!("服务程序: {}", bin.display());
    let mut cmd = Command::new(bin);
    cmd.env("RUST_LOG", "error");
    let client = TestClient
        .serve(
            TokioChildProcess::new(cmd)
                .map_err(RmcpError::transport_creation::<TokioChildProcess>)?,
        )
        .await?;
    let info = client.peer_info().context("缺少服务初始化结果")?;
    let server = info
        .server_info
        .as_ref()
        .context("initialize 缺少 serverInfo")?;
    println!(
        "服务: {} {}，MCP {}",
        server.name, server.version, info.protocol_version
    );
    ensure!(
        server.name == "ser2mcp" && server.version == env!("CARGO_PKG_VERSION"),
        "需要与探针匹配的 ser2mcp {}，请重新构建服务",
        env!("CARGO_PKG_VERSION")
    );
    Ok(client)
}

// 早期开发版沿用相同标题。打开端口前同时核对当前错误字段。
const ERROR_FIELDS: [&str; 9] = [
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

fn current_contract(schema: &JsonObject) -> bool {
    if schema.get("title").and_then(Value::as_str) != Some("Ser2McpResponseV1") {
        return false;
    }
    let Some(mut error) = schema.get("properties").and_then(|p| p.get("error")) else {
        return false;
    };
    if let Some(reference) = error.get("$ref") {
        let Some(name) = reference.as_str().and_then(|s| s.strip_prefix("#/$defs/")) else {
            return false;
        };
        let Some(resolved) = schema.get("$defs").and_then(|defs| defs.get(name)) else {
            return false;
        };
        error = resolved;
    }
    let Some(required) = error["required"].as_array() else {
        return false;
    };
    let fields = &error["properties"];
    let kinds = &fields["device_error"]["type"];
    ERROR_FIELDS
        .iter()
        .all(|&key| fields[key].is_object() && required.iter().any(|field| field == key))
        && (kinds == &json!(["string", "null"]) || kinds == &json!(["null", "string"]))
}

fn check_tools(mode: Mode, tools: &[Tool]) -> anyhow::Result<()> {
    for &name in mode.tools() {
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .with_context(|| format!("服务缺少工具 {name}"))?;
        ensure!(
            tool.output_schema.as_deref().is_some_and(current_contract),
            "{name} 缺少 Ser2McpResponseV1 或错误字段不匹配（含可空的 device_error），请使用配套构建"
        );
    }
    Ok(())
}

async fn call(client: &Client, name: &str, args: Value) -> anyhow::Result<Value> {
    let reply = client
        .call_tool(
            CallToolRequestParams::new(name.to_owned())
                .with_arguments(args.as_object().expect("args 必须是对象").clone()),
        )
        .await?;
    let mut envelope = reply
        .structured_content
        .ok_or_else(|| anyhow::anyhow!("{name} 缺少 structuredContent"))?;
    let ok = envelope["ok"]
        .as_bool()
        .ok_or_else(|| anyhow::anyhow!("{name} 缺少 ok，请使用与探针匹配的 ser2mcp 构建"))?;
    anyhow::ensure!(
        reply.is_error == Some(!ok),
        "{name} 的 ok 与 isError 不一致"
    );
    if !ok {
        let error = &envelope["error"];
        anyhow::bail!(
            "{name} {} / {}: {} (written={}, device_error={})",
            error["code"],
            error["stage"],
            error["message"],
            error["written"],
            error["device_error"]
        );
    }
    anyhow::ensure!(envelope["result"].is_object(), "{name} 缺少业务结果");
    Ok(envelope["result"].take())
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
    client: &Client,
    port: &str,
    data: &str,
    idle_ms: u64,
    timeout_ms: u64,
) -> anyhow::Result<(f64, Value)> {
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
            "limit_bytes": manager::MAX_PAGE_BYTES,
            "read_mode": "text-escaped",
        }),
    )
    .await?;
    let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
    Ok((elapsed, r))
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

// 超时和仅回显本身是测量样本。读错、覆盖或余页则会影响下一笔命令的判定。
fn check_sample_health(r: &Value) -> anyhow::Result<()> {
    ensure!(
        r["reason"] != "device_error"
            && r.get("read_error") == Some(&Value::Null)
            && r["draining"] == false
            && r["open"] != false,
        "设备不可用，停止测量，read_error={}",
        r["read_error"]
    );
    ensure!(
        r["overflow_total"] == 0 && r.get("overflow_delta").is_none_or(|n| n == 0),
        "输入发生覆盖或缺少溢出状态，停止测量"
    );
    ensure!(
        r.get("snapshot")
            .is_some_and(|snapshot| snapshot.is_null() || snapshot["remaining_bytes"] == 0),
        "接收快照有未取回的余页或缺少分页状态，停止测量"
    );
    Ok(())
}

async fn measure_exchanges(
    client: &Client,
    port: &str,
    command: &str,
    idle_ms: u64,
    iters: usize,
    sequence: &mut usize,
) -> anyhow::Result<Vec<f64>> {
    let mut samples = Vec::new();
    let mut timeouts = 0;
    let mut echoes = 0;
    println!("\n--- uart_exchange {command} (idle={idle_ms}ms) ---");
    for i in 0..iters {
        *sequence += 1;
        let (data, marker) = tagged_command(command, *sequence);
        let (elapsed, response) =
            exchange_once(client, port, &data, idle_ms, manager::DEFAULT_TIMEOUT_MS).await?;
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
        check_sample_health(&response)?;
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
    Ok(samples)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| anyhow::anyhow!("参数需要有效的 UTF-8 文本"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let options = parse_args(&args).context(
        "用法：latency_probe PORT [baudrate] [idle_ms] [iters] | bench PORT [baudrate] [idle_ms] [iters] [read_timeout_ms] | benchw PORT [iters]"
    )?;
    println!(
        "模式={:?} 端口={} 波特率={} iters={}",
        options.mode, options.port, options.baudrate, options.iters
    );
    if options.mode != Mode::BenchWrite {
        println!(
            "idle_ms={} read_timeout_ms={}",
            options.idle_ms,
            options
                .read_timeout_ms
                .unwrap_or(manager::DEFAULT_READ_TIMEOUT_MS)
        );
    }
    let client = connect().await?;
    let result = run(&client, &options).await;
    let shutdown = client.cancel().await;
    result?;
    shutdown?;
    println!("探针完成");
    Ok(())
}

async fn run(client: &Client, options: &Options<'_>) -> anyhow::Result<()> {
    let t0 = Instant::now();
    let tools = client.list_tools(Default::default()).await?;
    let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
    check_tools(options.mode, &tools.tools)?;
    println!(
        "list_tools: {elapsed:.1}ms, {} 个工具，所需工具的 Ser2McpResponseV1 标识和错误字段均已核对",
        tools.tools.len()
    );

    if options.mode == Mode::Probe {
        let t0 = Instant::now();
        let r = call(client, "uart_list_ports", json!({})).await?;
        println!(
            "uart_list_ports: {:.1}ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        println!("  ports: {}", r["ports"]);
    }
    let port = options.port;
    let mut open = json!({
        "port": port, "baudrate": options.baudrate, "buffer_size": manager::DEFAULT_BUFFER_SIZE,
        "discard_on_open": true,
    });
    if let Some(timeout) = options.read_timeout_ms {
        open["read_timeout_ms"] = json!(timeout);
    }
    let t0 = Instant::now();
    let info = call(client, "uart_open", open).await?;
    println!(
        "uart_open: {:.1}ms, {info}",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    let measured = async {
        check_open(&info, port)?;
        check_sample_health(&info)?;
        match options.mode {
            Mode::Probe => probe(client, port, options.idle_ms, options.iters).await,
            Mode::Bench => bench_mode(client, port, options.idle_ms, options.iters).await,
            Mode::BenchWrite => bench_write_mode(client, port, options.iters).await,
        }
    }
    .await;
    // 就绪检查失败或中途测量失败时也要尝试释放本次打开的端口。
    let t0 = Instant::now();
    let closed = call(client, "uart_close", json!({"port": port})).await;
    measured?;
    let closed = closed?;
    ensure!(closed["closed"] == true, "未确认端口已关闭");
    println!(
        "uart_close: {:.1}ms, {closed}",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

fn check_open(info: &Value, port: &str) -> anyhow::Result<()> {
    ensure!(
        info["open"] == true && info["port"] == port,
        "无法确认已打开目标端口"
    );
    ensure!(
        info["input_discarded"] == true,
        "驱动没有确认清空旧输入，停止测量"
    );
    ensure!(
        info.get("read_error") == Some(&Value::Null) && info["draining"] == false,
        "读线程不可用，停止测量"
    );
    Ok(())
}

async fn probe(client: &Client, port: &str, idle_ms: u64, iters: usize) -> anyhow::Result<()> {
    // 状态查询（无串口等待，近似 MCP 协议净开销）
    let mut avail = Vec::new();
    for i in 0..iters {
        let t0 = Instant::now();
        let r = call(client, "uart_available", json!({"port": port})).await?;
        avail.push(t0.elapsed().as_secs_f64() * 1000.0);
        check_sample_health(&r)?;
        if i == 0 {
            println!("  uart_available: {r}");
        }
    }
    stats("uart_available (协议净开销)", &avail);

    // Linux shell 往返延迟，含短 idle 的对照组。
    let mut sequence = 0;
    let mut valid = 0;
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
        valid += measure_exchanges(client, port, command, idle, iters, &mut sequence)
            .await?
            .len();
    }

    ensure!(valid > 0, "没有有效往返样本");

    // 只写与排空回复的延迟
    let t0 = Instant::now();
    let r = call(
        client,
        "uart_write",
        json!({"port": port, "data": "echo fire_and_forget\r", "mode": "text"}),
    )
    .await?;
    println!(
        "\nuart_write (只发不等): {:.1}ms, {r:?}",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    let t0 = Instant::now();
    let r = call(
        client,
        "uart_read",
        json!({"port": port, "idle_ms": 100, "timeout_ms": 1500, "read_mode": "text"}),
    )
    .await?;
    let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
    check_sample_health(&r)?;
    println!(
        "uart_read (排空上一条命令): {elapsed:.1}ms, data={}",
        short_text(&r, 120)
    );

    Ok(())
}

async fn bench_mode(client: &Client, port: &str, idle_ms: u64, iters: usize) -> anyhow::Result<()> {
    let mut sequence = 0;
    let samples = measure_exchanges(client, port, "echo", idle_ms, iters, &mut sequence).await?;
    let spikes = samples.iter().filter(|t| **t > 1000.0).count();
    println!(
        ">1s 尖峰: {spikes}/{} ({:.1}%)",
        samples.len(),
        spikes as f64 / samples.len().max(1) as f64 * 100.0
    );

    ensure!(!samples.is_empty(), "没有有效往返样本");
    Ok(())
}

async fn bench_write_mode(client: &Client, port: &str, iters: usize) -> anyhow::Result<()> {
    println!("仅 uart_write，不含 idle 等待");
    let mut samples = Vec::new();
    let command = "echo ok\r";
    for i in 0..iters {
        let t0 = Instant::now();
        let result = call(
            client,
            "uart_write",
            json!({"port": port, "data": command, "mode": "text"}),
        )
        .await?;
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        ensure!(
            result["written"] == command.len(),
            "写入字节数不符 {result}"
        );
        samples.push(elapsed);
        println!("  [{i:>2}] {elapsed:8.1}ms  written={}", command.len());
        // 只写响应不含接收状态。核对在计时区间之外，不将状态查询计入写入延迟。
        let state = call(client, "uart_available", json!({"port": port})).await?;
        check_sample_health(&state)?;
    }
    stats("uart_write 汇总（MCP+写入净开销）", &samples);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn all_modes_require_explicit_ports_and_reject_surplus_arguments() {
        for prefix in [&[][..], &["bench"], &["benchw"]] {
            for tail in [&[][..], &[""], &["  "], &["--help"], &["COM3", ""]] {
                let input = [prefix, tail].concat();
                assert!(parse_args(&args(&input)).is_err(), "{input:?}");
            }
        }
        for input in [
            &["COM3", "115200", "300", "2", "9"][..],
            &["bench", "COM3", "115200", "300", "2", "9", "1"],
            &["benchw", "COM3", "30", "1"],
        ] {
            assert!(parse_args(&args(input)).is_err(), "{input:?}");
        }
    }

    #[test]
    fn invalid_numbers_never_select_defaults() {
        for input in [
            &["COM3", "abc"][..],
            &["COM3", "49"],
            &["bench", "COM3", "4000001"],
            &["COM3", "9600", "-1"],
            &["bench", "COM3", "9600", "300001"],
            &["COM3", "9600", "200", "0"],
            &["bench", "COM3", "9600", "0", "1", "x"],
            &["bench", "COM3", "9600", "0", "1", "300001"],
            &["benchw", "COM3", "1.0"],
            &["benchw", "COM3", "0"],
            &["benchw", "COM3", "1000001"],
            &["benchw", "COM3", "18446744073709551616"],
        ] {
            assert!(parse_args(&args(input)).is_err(), "{input:?}");
        }
    }

    #[test]
    fn defaults_apply_only_to_omitted_options_and_zero_timeouts_are_explicit() {
        let input = args(&["/dev/ttyUSB0"]);
        let probe = parse_args(&input).unwrap();
        assert_eq!(probe.port, "/dev/ttyUSB0");
        assert_eq!(
            (probe.mode, probe.baudrate, probe.idle_ms, probe.iters),
            (Mode::Probe, 115200, 300, 5)
        );
        let input = args(&["bench", "COM3", "4000000", "300000", "1", "0"]);
        let bench = parse_args(&input).unwrap();
        assert_eq!(
            (
                bench.mode,
                bench.baudrate,
                bench.idle_ms,
                bench.iters,
                bench.read_timeout_ms
            ),
            (Mode::Bench, 4000000, 300000, 1, Some(0))
        );
        assert_eq!(
            parse_args(&args(&["bench", "COM3"]))
                .unwrap()
                .read_timeout_ms,
            None
        );
        assert_eq!(parse_args(&args(&["benchw", "COM3"])).unwrap().iters, 30);
        let input = args(&["benchw", "COM3", "37"]);
        let write = parse_args(&input).unwrap();
        assert_eq!(
            (write.mode, write.iters, write.baudrate),
            (Mode::BenchWrite, 37, 115200)
        );
    }

    #[test]
    fn every_used_tool_must_declare_the_current_contract_before_open() {
        for mode in [Mode::Probe, Mode::Bench, Mode::BenchWrite] {
            let mut tools: Vec<Tool> = mode
                .tools()
                .iter()
                .map(|name| {
                    let mut fields: JsonObject = ERROR_FIELDS
                        .into_iter()
                        .map(|key| (key.to_owned(), json!({})))
                        .collect();
                    fields.insert("device_error".into(), json!({"type":["null","string"]}));
                    serde_json::from_value(json!({
                        "name": name, "inputSchema": {"type":"object"},
                        "outputSchema": {"type":"object", "title":"Ser2McpResponseV1",
                            "properties": {"error":{"$ref":"#/$defs/IoError"}},
                            "$defs":{"IoError":{"required":ERROR_FIELDS,"properties":fields}}}
                    }))
                    .unwrap()
                })
                .collect();
            check_tools(mode, &tools).unwrap();
            let mut close = tools.pop().unwrap();
            assert!(check_tools(mode, &tools).is_err());
            let mut legacy = close.output_schema.take().unwrap();
            tools.push(close);
            assert!(check_tools(mode, &tools).is_err());
            for change in ["missing", "optional", "wrong_type"] {
                let mut altered = (*legacy).clone();
                let error = &mut altered.get_mut("$defs").unwrap()["IoError"];
                match change {
                    "missing" => {
                        error["properties"]
                            .as_object_mut()
                            .unwrap()
                            .remove("device_error");
                    }
                    "optional" => {
                        error["required"].as_array_mut().unwrap().pop();
                    }
                    _ => error["properties"]["device_error"]["type"] = json!("string"),
                }
                tools.last_mut().unwrap().output_schema = Some(altered.into());
                assert!(check_tools(mode, &tools).is_err());
            }
            std::sync::Arc::make_mut(&mut legacy).insert("title".into(), json!("legacy"));
            tools.last_mut().unwrap().output_schema = Some(legacy);
            assert!(check_tools(mode, &tools).is_err());
        }
    }

    #[test]
    fn stale_or_disconnected_session_is_rejected_before_probing() {
        let ready = json!({"open":true,"port":"mock","input_discarded":true,"read_error":null,"draining":false});
        check_open(&ready, "mock").unwrap();
        for (key, value) in [
            ("open", json!(false)),
            ("port", json!("other")),
            ("input_discarded", json!(false)),
            ("input_discarded", Value::Null),
            ("draining", json!(true)),
            ("read_error", json!("disconnected")),
        ] {
            let mut info = ready.clone();
            info[key] = value;
            assert!(check_open(&info, "mock").is_err());
        }
    }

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
    fn continue_only_while_the_receive_stream_is_intact() {
        let baseline = json!({"read_error":null,"reason":"timeout","draining":false,
            "overflow_delta":0,"overflow_total":0,"snapshot":null});
        check_sample_health(&baseline).unwrap();
        for (key, value) in [
            ("overflow_delta", json!(1)),
            ("overflow_total", json!(1)),
            ("reason", json!("device_error")),
            ("open", json!(false)),
            ("read_error", json!("offline")),
            ("draining", json!(true)),
            ("snapshot", json!({"remaining_bytes":1})),
        ] {
            let mut r = baseline.clone();
            r[key] = value;
            assert!(check_sample_health(&r).is_err(), "{key}");
        }
        let mut echo = baseline;
        echo["reason"] = json!("idle");
        echo["data"] = json!("echo only");
        echo["snapshot"] = json!({"remaining_bytes":0});
        check_sample_health(&echo).unwrap();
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

//! 直接向真实 stdio 子进程写入 JSON 数值词元，不能先经客户端 Value/f64 构造测试输入。
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

// 按已公布的原始行上限验收，不借用实现中的内部转换余量。
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

struct Wire {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Wire {
    async fn connect() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ser2mcp"))
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut wire = Self {
            child,
            input,
            output,
        };
        wire.request(r#"{"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"number-input","version":"1"}}}"#,"init").await;
        wire.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#)
            .await;
        wire
    }

    async fn send(&mut self, line: &str) {
        self.input.write_all(line.as_bytes()).await.unwrap();
        self.input.write_all(b"\n").await.unwrap();
        self.input.flush().await.unwrap();
    }

    async fn request(&mut self, line: &str, id: &str) -> Value {
        timeout(Duration::from_secs(60), async {
            self.send(line).await;
            let mut response = String::new();
            assert_ne!(self.output.read_line(&mut response).await.unwrap(), 0);
            let value: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(value["id"], id);
            value
        })
        .await
        .expect("没有收到数字测试的对应 JSON-RPC 响应")
    }

    async fn call(&mut self, name: &str, args: &str) -> Value {
        let id = "raw-9007199254740993.0";
        let frame = format!(
            r#"{{"jsonrpc":"2.0","id":"{id}","method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
        );
        let mut response = self.request(&frame, id).await;
        assert!(response.get("error").is_none(), "已知工具不应返回协议错误");
        let body = response["result"]["structuredContent"].take();
        assert_eq!(
            response["result"]["isError"].as_bool(),
            body["ok"].as_bool().map(|ok| !ok)
        );
        body
    }

    async fn finish(mut self) {
        drop(self.input);
        assert!(
            timeout(Duration::from_secs(10), self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test]
async fn numeric_tokens_and_objects_are_distinguished_on_stdio() {
    let mut wire = Wire::connect().await;
    for field in ["max_duration_ms", "expected_raw_bytes"] {
        for token in [
            "9007199254740993.0",
            "9007199254740993e3",
            "18446744073709551615",
            "18446744073709551615.0",
        ] {
            let args = format!(
                r#"{{"port":"unopened-number-test","path":"Cargo.toml","{field}":{token}}}"#
            );
            let body = wire.call("uart_send_file", &args).await;
            assert_eq!(body["error"]["code"], "port_not_open", "{field}={token}");
        }
        for token in [
            "9007199254740993.000000000000001",
            "18446744073709551616",
            "18446744073709551615.00001",
            "1e30000",
            "1e-30000",
            r#"{"$serde_json::private::Number":"123"}"#,
            r#"{"$serde_json::private::RawValue":"123"}"#,
        ] {
            let args = format!(
                r#"{{"port":"unopened-number-test","path":"Cargo.toml","{field}":{token}}}"#
            );
            let body = wire.call("uart_send_file", &args).await;
            assert_eq!(body["error"]["code"], "invalid_argument", "{field}={token}");
            assert_eq!(body["error"]["field"], field);
            assert_eq!(body["error"]["written"], 0);
        }
    }
    for (raw, expected) in [("1e2", 100), ("115200.0", 115200), ("50.00", 50)] {
        let body = wire
            .call(
                "uart_send_estimate",
                &format!(r#"{{"baudrate":{raw},"path":"Cargo.toml"}}"#),
            )
            .await;
        assert_eq!(body["result"]["baudrate"], expected);
    }
    let fractional = wire
        .call(
            "uart_send_estimate",
            r#"{"baudrate":50.0000000000000000000001,"path":"Cargo.toml"}"#,
        )
        .await;
    assert_eq!(fractional["error"]["field"], "baudrate");
    wire.finish().await;
}

#[tokio::test]
async fn original_frame_limit_and_correlated_errors_survive_normalization() {
    let mut wire = Wire::connect().await;
    let id = "near-limit";
    let head = r#"{"jsonrpc":"2.0","id":"near-limit","method":"tools/call","params":{"name":"uart_send_file","arguments":{"port":"unopened-number-test","path":""#;
    // 最长展开 16 字节。合法原始行即使已没有空白或剩余空间，仍须精确通过。
    // 反过来，多一个字节也不能靠移除小数尾零变成合法请求。
    for (size, raw, oversized) in [
        (MAX_REQUEST_BYTES - 16, "1e19", false),
        (MAX_REQUEST_BYTES - 15, "1e19", false),
        (MAX_REQUEST_BYTES, "1e19", false),
        (MAX_REQUEST_BYTES + 1, "1.000000000000", true),
        (MAX_REQUEST_BYTES + 257, "1.0", true),
    ] {
        let tail = format!(r#"","max_duration_ms":{raw}}}}}}}"#);
        let fill = size - 1 - head.len() - tail.len();
        let frame = format!("{head}{}{tail}", "x".repeat(fill));
        let result = wire.request(&frame, id).await;
        if oversized {
            assert_eq!(result["error"]["code"], -32600);
        } else {
            assert_eq!(
                result["result"]["structuredContent"]["error"]["code"],
                "port_not_open"
            );
        }
    }
    assert_eq!(
        wire.call("uart_available", r#"{"port":"unopened-number-test"}"#)
            .await["result"]["open"],
        false
    );
    wire.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn empty_transfer_echoes_exact_numbers_on_a_private_pty() {
    use serialport::{SerialPort, TTYPort};
    let mut wire = Wire::connect().await;
    let (_peer, slave) = TTYPort::pair().unwrap();
    let port = serde_json::to_string(&slave.name().unwrap()).unwrap();
    drop(slave);
    assert_eq!(
        wire.call("uart_open", &format!(r#"{{"port":{port}}}"#))
            .await["ok"],
        true
    );
    let mut path = std::env::temp_dir();
    path.push(format!("ser2mcp-empty-number-test-{}", std::process::id()));
    struct EmptyFile(std::path::PathBuf);
    impl Drop for EmptyFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    std::fs::File::create_new(&path).unwrap();
    let _file = EmptyFile(path.clone());
    let file = serde_json::to_string(&path).unwrap();
    for (raw, expected) in [
        ("9007199254740993.0", 9_007_199_254_740_993),
        ("9007199254740993e3", 9_007_199_254_740_993_000),
        ("18446744073709551615.0", u64::MAX),
    ] {
        let args = format!(
            r#"{{"port":{port},"path":{file},"max_duration_ms":{raw},"expected_raw_bytes":0}}"#
        );
        let sent = wire.call("uart_send_file", &args).await;
        assert_eq!(sent["result"]["max_duration_ms"].as_u64(), Some(expected));
        assert_eq!(sent["result"]["sent_bytes"], 0);
        let args = format!(r#"{{"port":{port},"path":{file},"expected_raw_bytes":{raw}}}"#);
        let mismatch = wire.call("uart_send_file", &args).await;
        assert_eq!(mismatch["error"]["code"], "file_changed");
        assert_eq!(mismatch["error"]["written"], 0);
        assert!(
            mismatch["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&expected.to_string())
        );
    }
    assert_eq!(
        wire.call("uart_close", &format!(r#"{{"port":{port}}}"#))
            .await["result"]["closed"],
        true
    );
    wire.finish().await;
}

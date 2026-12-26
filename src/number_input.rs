//! 在 rmcp 构造 Value 前精确处理 tools/call.params.arguments 的直接数字字段。
//! 其余协议解析、消息 ID、超长请求的关联与回复都由 rmcp 负责。
use rmcp::RoleServer;
use rmcp::transport::async_rw::AsyncRwTransport;
use serde::de::IgnoredAny;
use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader, ReadBuf};

// 原始 stdio 请求行的字节上限（含分隔符），与已公布的接口契约保持一致。
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

// 一个合法 u64 数词最多从 1e19 的 4 字节展开到 20 字节。为每个工具预留
// 16 个数字字段的空间。此余量只供内部转换使用，不能放宽原始行长限制。
const HEADROOM: usize = 16 * 16;
const INTERNAL_LIMIT: usize = MAX_REQUEST_BYTES + HEADROOM;

pub fn transport<R, W>(input: R, output: W) -> AsyncRwTransport<RoleServer, NumberInput<R>, W>
where
    R: AsyncRead + Send + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    AsyncRwTransport::new(NumberInput::new(input), output).with_max_line_length(INTERNAL_LIMIT)
}

pub struct NumberInput<R> {
    input: BufReader<R>,
    line: Vec<u8>,
    pending: Range<usize>,
    oversized: bool,
}

impl<R: AsyncRead> NumberInput<R> {
    fn new(input: R) -> Self {
        Self {
            input: BufReader::new(input),
            line: Vec::new(),
            pending: 0..0,
            oversized: false,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for NumberInput<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while out.remaining() != 0 {
            if !this.pending.is_empty() {
                let n = this.pending.len().min(out.remaining());
                let start = this.pending.start;
                out.put_slice(&this.line[start..start + n]);
                this.pending.start += n;
                if this.pending.is_empty() {
                    this.line.clear();
                    this.line.shrink_to(64 * 1024);
                }
                break;
            }
            let input = ready!(Pin::new(&mut this.input).poll_fill_buf(cx))?;
            if input.is_empty() {
                // 保持 rmcp 对没有换行符的末段的处理。
                if this.line.is_empty() {
                    break;
                }
                this.pending = 0..this.line.len();
                continue;
            }
            let take = input
                .iter()
                .position(|&c| c == b'\n')
                .map_or(input.len(), |i| i + 1);
            if this.oversized || this.line.len() + take > MAX_REQUEST_BYTES {
                // 超长原文不做归一化，立即开始流式交给 SDK，保留首部和末尾的 ID。
                // 仅在分隔符前补上内部余量，确保即使原文只超出 1 字节也走原超长处理。
                this.oversized = true;
                if !this.line.is_empty() {
                    this.pending = 0..this.line.len();
                    continue;
                }
                let n = take.min(out.remaining());
                let terminated = input[n - 1] == b'\n';
                if terminated {
                    out.put_slice(&input[..n - 1]);
                    this.oversized = false;
                    this.line.resize(HEADROOM, b' ');
                    this.line.push(b'\n');
                    this.pending = 0..this.line.len();
                } else {
                    out.put_slice(&input[..n]);
                }
                Pin::new(&mut this.input).consume(n);
                if terminated && n == 1 {
                    continue;
                }
                break;
            }
            this.line.extend_from_slice(&input[..take]);
            Pin::new(&mut this.input).consume(take);
            if this.line.last() == Some(&b'\n') {
                if let Some(normal) = normalize(&this.line) {
                    this.line = normal;
                }
                this.pending = 0..this.line.len();
            }
        }
        Poll::Ready(Ok(()))
    }
}

// 由 serde_json 跳过每个成员值（包括嵌套对象和带转义的字符串），
// 用流式解析的 byte_offset 定位原始数词，不构建中间 Value。
fn members(object: &[u8], mut visit: impl FnMut(&[u8], Range<usize>)) -> Option<()> {
    let skip_space = |i: &mut usize| {
        while object.get(*i).is_some_and(u8::is_ascii_whitespace) {
            *i += 1;
        }
    };
    let mut i = 0;
    skip_space(&mut i);
    if *object.get(i)? != b'{' {
        return None;
    }
    i += 1;
    loop {
        skip_space(&mut i);
        if *object.get(i)? == b'}' {
            return Some(());
        }
        if *object.get(i)? != b'"' {
            return None;
        }
        let key_start = i;
        let mut key = serde_json::Deserializer::from_slice(&object[i..]).into_iter::<IgnoredAny>();
        key.next()?.ok()?;
        i += key.byte_offset();
        let name = &object[key_start..i];
        skip_space(&mut i);
        if *object.get(i)? != b':' {
            return None;
        }
        i += 1;
        skip_space(&mut i);
        let mut value =
            serde_json::Deserializer::from_slice(&object[i..]).into_iter::<IgnoredAny>();
        value.next()?.ok()?;
        let end = i + value.byte_offset();
        visit(name, i..end);
        i = end;
        skip_space(&mut i);
        match *object.get(i)? {
            b'}' => return Some(()),
            b',' => i += 1,
            _ => return None,
        }
    }
}

fn json_string_is(token: &[u8], plain: &str) -> bool {
    if token
        .strip_prefix(b"\"")
        .and_then(|s| s.strip_suffix(b"\""))
        == Some(plain.as_bytes())
    {
        return true;
    }
    token.contains(&b'\\') && serde_json::from_slice::<String>(token).is_ok_and(|s| s == plain)
}

fn arguments(frame: &[u8]) -> Option<Range<usize>> {
    let base = usize::from(frame.starts_with(b"\xef\xbb\xbf")) * 3;
    let json = &frame[base..];
    let mut tool_call = false;
    let mut params = None;
    members(json, |key, value| {
        if json_string_is(key, "method") {
            tool_call = json_string_is(&json[value], "tools/call");
        } else if json_string_is(key, "params") {
            params = Some(value);
        }
    })?;
    if !tool_call {
        return None;
    }
    let params = params?;
    let mut args = None;
    members(&json[params.clone()], |key, value| {
        if json_string_is(key, "arguments") {
            let start = base + params.start;
            args = Some(start + value.start..start + value.end);
        }
    })?;
    args
}

// 只接收 serde_json 已验证语法的数字。先消去尾零再计算十进制位移，
// 不按指数大小分配空间，也不经过浮点舍入。
fn exact_u64(raw: &[u8]) -> Option<u64> {
    let negative = raw[0] == b'-';
    let raw = &raw[usize::from(negative)..];
    let split = raw
        .iter()
        .position(|b| matches!(b, b'e' | b'E'))
        .unwrap_or(raw.len());
    let mantissa = &raw[..split];
    let Some(last) = mantissa.iter().rposition(|b| matches!(b, b'1'..=b'9')) else {
        return Some(0);
    };
    if negative {
        return None;
    }
    let mut exponent = 0i64;
    if split != raw.len() {
        let digits = &raw[split + 1..];
        for &c in &digits[usize::from(matches!(digits[0], b'+' | b'-'))..] {
            exponent = exponent
                .saturating_mul(10)
                .saturating_add(i64::from(c - b'0'));
        }
        if digits[0] == b'-' {
            exponent = -exponent;
        }
    }
    let fraction = mantissa
        .iter()
        .position(|&c| c == b'.')
        .map_or(0, |p| mantissa.len() - p - 1);
    let trailing = mantissa[last + 1..].iter().filter(|&&c| c != b'.').count();
    let zeros = exponent
        .saturating_sub(fraction as i64)
        .saturating_add(trailing as i64);
    if !(0..=19).contains(&zeros) {
        return None;
    }
    let mut n = 0u64;
    for &c in mantissa[..=last].iter().filter(|&&c| c != b'.') {
        n = n.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    n.checked_mul(10u64.pow(zeros as u32))
}

fn replacement(raw: &[u8]) -> Option<String> {
    if !matches!(raw.first(), Some(b'-' | b'0'..=b'9')) {
        return None;
    }
    if raw.len() <= 19 && raw.iter().all(u8::is_ascii_digit) {
        return None;
    }
    // 工具参数里的数字全是无符号整数。负数、非整数或溢出统一交回原有
    // 字段校验路径，保留 invalid_argument、field 与零写入保证。
    let Some(n) = exact_u64(raw) else {
        return Some("-1".into());
    };
    let normal = n.to_string();
    (normal.as_bytes() != raw).then_some(normal)
}

fn normalize(frame: &[u8]) -> Option<Vec<u8>> {
    let args = arguments(frame)?;
    let mut output = Vec::new();
    let mut last = 0;
    members(&frame[args.clone()], |_, range| {
        let start = args.start + range.start;
        let end = args.start + range.end;
        if let Some(text) = replacement(&frame[start..end]) {
            output.extend_from_slice(&frame[last..start]);
            // 大量重复键或未知字段也不能令转换无限扩张。预留未处理的原文空间；
            // 只有在包含过多会展开的数字时，才可能走到这条字段拒绝路径。
            if output.len() + text.len() + (frame.len() - end) > INTERNAL_LIMIT {
                output.extend_from_slice(b"-1");
            } else {
                output.extend_from_slice(text.as_bytes());
            }
            last = end;
        }
    })?;
    if last == 0 {
        return None;
    }
    output.extend_from_slice(&frame[last..]);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn only_direct_call_arguments_are_normalized() {
        let input=br#"{"id":"9007199254740993.0","params":{"_meta":{"number":1.2300},"argum\u0065nts":{"expected_raw_bytes":9007199254740993.0,"max_duration_ms":18446744073709551615.0,"data":"escaped \" 55.000 and \\ 99e1","object":{"$serde_json::private::Number":"9007199254740993.0"},"nested":[50.00000000000000001]}},"method":"tools\/call"}"#;
        let output = normalize(input).unwrap();
        let original = std::str::from_utf8(input).unwrap();
        let expected = original
            .replace(":9007199254740993.0,", ":9007199254740993,")
            .replace(":18446744073709551615.0,", ":18446744073709551615,");
        assert_eq!(std::str::from_utf8(&output).unwrap(), expected);
        let parsed: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            parsed["params"]["arguments"]["expected_raw_bytes"].as_u64(),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(
            parsed["params"]["arguments"]["max_duration_ms"].as_u64(),
            Some(u64::MAX)
        );
        let other = original.replace(r#"tools\/call"#, "other/method");
        assert!(normalize(other.as_bytes()).is_none());
    }

    #[tokio::test]
    async fn oversized_input_streams_before_newline_and_preserves_the_following_frame() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        use tokio::sync::oneshot;
        let (source, mut writer) = duplex(4096);
        let mut input = NumberInput::new(source);
        let (release, wait) = oneshot::channel();
        let send = tokio::spawn(async move {
            // 确认超长前缀已交给 SDK 后才写换行符。
            writer
                .write_all(&vec![b'x'; MAX_REQUEST_BYTES + 1])
                .await
                .unwrap();
            wait.await.unwrap();
            writer.write_all(b"\nunterminated").await.unwrap();
        });
        let mut first = [0; 1];
        tokio::time::timeout(Duration::from_secs(10), input.read_exact(&mut first))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, [b'x']);
        release.send(()).unwrap();
        let mut rest = Vec::new();
        input.read_to_end(&mut rest).await.unwrap();
        send.await.unwrap();
        assert_eq!(rest.len(), INTERNAL_LIMIT + b"\nunterminated".len());
        assert!(rest[..MAX_REQUEST_BYTES].iter().all(|&b| b == b'x'));
        assert!(
            rest[MAX_REQUEST_BYTES..INTERNAL_LIMIT]
                .iter()
                .all(|&b| b == b' ')
        );
        assert_eq!(&rest[INTERNAL_LIMIT..], b"\nunterminated");
    }

    #[tokio::test]
    async fn fragmented_input_preserves_bom_crlf_escapes_and_non_tool_frames() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        let stream = concat!(
            "\u{feff}",
            r#"{"params":{"argum\u0065nts":{"value":1e19,"other":0.99999999999999999999,"text":"1e19 \"3.0\""}},"method":"tools\/call"}"#,
            "\r\n",
            r#"{"method":"other","params":{"arguments":{"value":1e19}}}"#,
            "\n",
            r#"{"method":"tools/call","params":{"arguments":{"value":-0.000e99999999999999999999}}}"#,
            "\n",
        );
        let expected = stream
            .replacen("1e19", "10000000000000000000", 1)
            .replace("0.99999999999999999999", "-1")
            .replace("-0.000e99999999999999999999", "0");
        let (source, mut writer) = duplex(1);
        let mut input = NumberInput::new(source);
        let send = tokio::spawn(async move { writer.write_all(stream.as_bytes()).await.unwrap() });
        let mut output = Vec::new();
        let mut byte = [0];
        while input.read(&mut byte).await.unwrap() != 0 {
            output.push(byte[0]);
        }
        send.await.unwrap();
        assert_eq!(output, expected.as_bytes());
    }

    #[test]
    fn decimal_scale_is_exact_even_with_long_coefficients_and_exponents() {
        for (raw, expected) in [
            ("1.0000000000000000000000000000000001", None),
            ("100000000000000000000000000000000000000e-38", Some(1)),
            ("-0.000e999999999999999999999999999999", Some(0)),
            ("1e-999999999999999999999999999999", None),
            ("1e999999999999999999999999999999", None),
            ("-1e-9999", None),
            ("1.8446744073709551615e19", Some(u64::MAX)),
            ("1844674407370955161500e-2", Some(u64::MAX)),
            ("18446744073709551616.0", None),
        ] {
            assert_eq!(exact_u64(raw.as_bytes()), expected, "{raw}");
        }
    }
}

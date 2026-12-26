//! 二进制数据与 hex 字符串的编解码。
//!
//! MCP 的 JSON-RPC 通道只保证 UTF-8 文本，因此串口二进制数据一律以
//! hex 字符串形式在工具参数/返回值中传递（如 `"41 54 0D 0A"`），
//! 文本模式作为便捷选项。

/// 将字节序列编码为大写、空格分隔的 hex 字符串。
///
/// ```
/// assert_eq!(ser2mcp::hex::encode(b"AT\r\n"), "41 54 0D 0A");
/// assert_eq!(ser2mcp::hex::encode(&[]), "");
/// ```
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        push_hex_byte(&mut out, b);
    }
    out
}

/// 将 hex 字符串解码为字节序列。每一组必须独立包含完整字节，不能跨分隔符拼接半字节。
///
/// 接受以下形式（可混用）：
/// - 空格/逗号/分号/换行分隔的字节组：`"41 54"`、`"41,54"`、`"41;54"`
/// - 连续 hex 串（偶数长度）：`"4154"`、`"41540d0a"`
/// - 带 `0x` 前缀的字节组：`"0x41 0x54"`
///
/// 解析失败返回描述性错误。
///
/// ```
/// assert_eq!(ser2mcp::hex::decode("41 54 0D 0A").unwrap(), b"AT\r\n");
/// assert_eq!(ser2mcp::hex::decode("41540d0a").unwrap(), b"AT\r\n");
/// assert_eq!(ser2mcp::hex::decode("0x41,0x54").unwrap(), b"AT");
/// assert!(ser2mcp::hex::decode("41 5").is_err());
/// assert!(ser2mcp::hex::decode("zz").is_err());
/// ```
pub fn decode(s: &str) -> Result<Vec<u8>, String> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for (i, group) in s
        .split([' ', '\t', '\r', '\n', ',', ';'])
        .filter(|word| !word.is_empty())
        .enumerate()
    {
        let digits = group
            .strip_prefix("0x")
            .or_else(|| group.strip_prefix("0X"))
            .unwrap_or(group);
        if digits.is_empty()
            || !digits.len().is_multiple_of(2)
            || !digits.as_bytes().iter().all(u8::is_ascii_hexdigit)
        {
            return Err(format!(
                "第 {} 组 hex 无效，每组需含偶数个十六进制数字，0x 前缀可省略",
                i + 1
            ));
        }
        for pair in digits.as_bytes().as_chunks::<2>().0 {
            out.push(
                (hex_val(pair[0].to_ascii_uppercase()) << 4)
                    | hex_val(pair[1].to_ascii_uppercase()),
            );
        }
    }
    if out.is_empty() {
        return Err("hex 不能只有分隔符".into());
    }
    Ok(out)
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'A'..=b'F' => b - b'A' + 10,
        _ => unreachable!("已在 decode 中过滤"),
    }
}

/// 判断字节序列是否为可打印文本（用于 text 模式返回）。
///
/// 接受有效 UTF-8，保留换行、回车和制表符。拒绝其他控制字符、
/// Unicode 双向控制字符及零宽空格、字连接符、BOM。
pub fn is_text(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|text| text.chars().all(is_text_char))
}

fn is_text_char(ch: char) -> bool {
    // 仅限制显示层。保留自然语言和 emoji 组合中的 ZWNJ、ZWJ。
    match ch {
        '\r' | '\n' | '\t' => true,
        // Unicode Bidi_Control：方向标记、嵌入、覆盖和隔离。
        '\u{061C}'
        | '\u{200E}'
        | '\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2066}'..='\u{2069}' => false,
        '\u{200B}' | '\u{2060}' | '\u{FEFF}' => false,
        _ => !ch.is_control(),
    }
}

/// 将字节序列编码为"文本为主、非文本字节转义"的字符串（text-escaped 模式返回）。
///
/// 与 [`is_text`] 的"全有或全无"降级不同，本函数对每个字节独立处理，
/// 整段数据中只要包含可读文本就保留文本，仅将无法安全展示的字节转义：
/// - 合法 UTF-8 的可打印字符（含空格）原样保留；
/// - `\r`、`\n`、`\t` 原样保留（维持行结构，日志/终端输出天然可读）；
/// - 字面反斜杠 `\` 转义为 `\\`（保证转义结果无歧义、可逆）；
/// - 其余控制字符、上述双向控制及不可见格式字符与非法 UTF-8
///   字节转义为 `\xNN`（大写十六进制，如 `\x1B`）。
///
/// 输出始终是合法文本，不会降级为 hex；如需精确原始字节请用 [`encode`]。
///
/// ```
/// assert_eq!(
///     ser2mcp::hex::encode_escaped(b"\x1b[31mBoot ok\x1b[0m\r\n"),
///     "\\x1B[31mBoot ok\\x1B[0m\r\n"
/// );
/// assert_eq!(ser2mcp::hex::encode_escaped("中文".as_bytes()), "中文");
/// assert_eq!(ser2mcp::hex::encode_escaped(b"a\\b\x00c"), "a\\\\b\\x00c");
/// ```
pub fn encode_escaped(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    // 每个合法片段只解析一次，片段后的非法字节不改变前面文本的转义规则。
    for chunk in bytes.utf8_chunks() {
        let text = chunk.valid();
        let mut start = 0;
        for (index, ch) in text.char_indices() {
            if ch != '\\' && is_text_char(ch) {
                continue;
            }
            // 普通文本整段复制。控制字符保留原始字节，含 UTF-8 表达的 C1。
            out.push_str(&text[start..index]);
            start = index + ch.len_utf8();
            if ch == '\\' {
                out.push_str("\\\\");
            } else {
                for &byte in &text.as_bytes()[index..start] {
                    push_hex_escape(&mut out, byte);
                }
            }
        }
        out.push_str(&text[start..]);
        for &byte in chunk.invalid() {
            push_hex_escape(&mut out, byte);
        }
    }
    out
}

fn push_hex_escape(out: &mut String, byte: u8) {
    out.push_str("\\x");
    push_hex_byte(out, byte);
}

fn push_hex_byte(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out.push(HEX[(byte >> 4) as usize] as char);
    out.push(HEX[(byte & 0x0F) as usize] as char);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_basic() {
        assert_eq!(encode(b"AT\r\n"), "41 54 0D 0A");
        assert_eq!(encode(b""), "");
        assert_eq!(encode(&[0x00, 0xFF, 0x10]), "00 FF 10");
    }

    #[test]
    fn decode_various_forms() {
        assert_eq!(decode("41 54 0D 0A").unwrap(), b"AT\r\n");
        assert_eq!(decode("41540d0a").unwrap(), b"AT\r\n");
        assert_eq!(decode("41,54").unwrap(), b"AT");
        assert_eq!(decode("41;54").unwrap(), b"AT");
        assert_eq!(decode("0x41 0x54").unwrap(), b"AT");
        assert_eq!(decode(" 41\t54\n0D ").unwrap(), b"AT\r");
        assert_eq!(decode("").unwrap(), b"");
        // 大小写混用
        assert_eq!(decode("4a bC dE").unwrap(), b"J\xbc\xde");
    }

    #[test]
    fn decode_invalid() {
        assert!(decode("41 5").is_err(), "奇数长度应报错");
        assert!(decode("zz").is_err(), "非法字符应报错");
        assert!(decode("0x4").is_err());
        assert!(decode("41 5G").is_err());
        for invalid in [
            "0x1 0x2", "0x", ";, ", "A;B", "410x42", "0X 41", "1\t2", "１Ａ",
        ] {
            assert!(decode(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(
            decode("0x4102, 0Xff;ABcd").unwrap(),
            [0x41, 2, 255, 0xab, 0xcd]
        );
    }

    #[test]
    fn roundtrip() {
        let data: Vec<u8> = (0..=255u8).collect();
        assert_eq!(decode(&encode(&data)).unwrap(), data);
    }

    #[test]
    fn text_detection() {
        assert!(is_text(b"AT+OK\r\n"));
        assert!(is_text("中文测试".as_bytes()));
        assert!(!is_text(&[0x00, 0x01, 0x02]));
        assert!(!is_text(&[0xFF, 0xFE]));
    }

    #[test]
    fn escaped_plain_text_unchanged() {
        assert_eq!(encode_escaped(b"AT+OK\r\n"), "AT+OK\r\n");
        assert_eq!(encode_escaped("中文测试".as_bytes()), "中文测试");
        assert_eq!(encode_escaped(b""), "");
        // \r \n \t 保留，空格原样
        assert_eq!(encode_escaped(b"a\tb\r\nc"), "a\tb\r\nc");
    }

    #[test]
    fn escaped_control_bytes() {
        // ESC 与 ANSI 颜色码
        assert_eq!(
            encode_escaped(b"\x1b[31mBoot\x1b[0m"),
            "\\x1B[31mBoot\\x1B[0m"
        );
        // NUL 与 0x7F
        assert_eq!(encode_escaped(b"a\x00b\x7f"), "a\\x00b\\x7F");
        // 全字节扫描：除 \r \n \t 与可打印 ASCII 外均转义
        let all: Vec<u8> = (0..=0x7Fu8).collect();
        let s = encode_escaped(&all);
        assert!(!s.contains('\u{1}'));
        assert!(!s.contains('\u{7F}'));
        assert!(s.contains("\\x00"));
        assert!(s.contains("\\x1B"));
    }

    #[test]
    fn escaped_invalid_utf8() {
        // 0xFF 0xFE 非法 UTF-8
        assert_eq!(encode_escaped(&[0xFF, 0xFE]), "\\xFF\\xFE");
        // 截断的多字节序列：0xE4 后缺字节
        assert_eq!(encode_escaped(&[0xE4, 0xB8]), "\\xE4\\xB8");
        // 合法 UTF-8 前缀 + 非法字节混排
        assert_eq!(encode_escaped("中".as_bytes()), "中");
        assert_eq!(encode_escaped(&[0xE4, 0xB8, 0xAD, 0xFF]), "中\\xFF");
    }

    #[test]
    fn escaped_backslash() {
        assert_eq!(encode_escaped(b"a\\b"), "a\\\\b");
        // 反斜杠后跟 hex 样式文本：\\x1B 是字面量而非转义
        assert_eq!(encode_escaped(b"\\x1B"), "\\\\x1B");
    }

    #[test]
    fn bidi_controls_and_invisible_separators_escape_the_original_bytes() {
        for ch in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{200B}', '\u{2060}',
            '\u{FEFF}',
        ] {
            let input = format!("中{ch}A\n");
            let escaped = encode(ch.to_string().as_bytes()).replace(' ', r"\x");
            assert!(!is_text(input.as_bytes()), "{ch:?}");
            assert_eq!(
                encode_escaped(input.as_bytes()),
                format!("中\\x{escaped}A\n")
            );
        }
        let ordinary = "中文 العربية עברית می\u{200C}روم 👩\u{200D}💻";
        assert!(is_text(ordinary.as_bytes()));
        assert_eq!(encode_escaped(ordinary.as_bytes()), ordinary);
    }

    #[test]
    fn escaped_c1_controls() {
        // U+0085 (C1 控制符, UTF-8: C2 85) 应转义
        assert_eq!(encode_escaped(&[0xC2, 0x85]), "\\xC2\\x85");
        // 合法前缀含 C1 + 后跟非法字节：前缀内的 C1 同样应转义
        assert_eq!(encode_escaped(&[0xC2, 0x85, 0xFF]), "\\xC2\\x85\\xFF");
        // 合法前缀含 C1 + 后跟合法文本
        assert_eq!(encode_escaped(&[0xC2, 0x85, b'a']), "\\xC2\\x85a");
    }

    #[test]
    fn escaped_composite() {
        // 模拟真实终端输出：ANSI 颜色 + 文本 + 换行 + 提示符
        let input = b"\x1b[1;34mbin\x1b[m  \x1b[1;36mlib32\x1b[m\r\n# ";
        assert_eq!(
            encode_escaped(input),
            "\\x1B[1;34mbin\\x1B[m  \\x1B[1;36mlib32\\x1B[m\r\n# "
        );
    }

    #[test]
    fn escaped_invalid_suffix_preserves_printable_prefix_rules() {
        let literal = b"\xe4\xb8\xad\\xFF\xfe";
        let binary = b"\xe4\xb8\xad\xff\xfe";
        assert_eq!(encode_escaped(literal), r"中\\xFF\xFE");
        assert_eq!(encode_escaped(binary), r"中\xFF\xFE");
        assert_eq!(
            encode_escaped(b"\xe4\xb8\xad\r\n\t\\\xc2\x9b\xe4\xb8"),
            "中\r\n\t\\\\\\xC2\\x9B\\xE4\\xB8"
        );
    }

    #[test]
    fn escaped_bytes_roundtrip_mixed_text_and_binary() {
        // 独立解码转义，确保混合日志中任何字节都可还原。
        fn unescape(text: &str) -> Vec<u8> {
            let mut bytes = text.bytes();
            let mut result = Vec::new();
            while let Some(byte) = bytes.next() {
                if byte == b'\\' {
                    match bytes.next() {
                        Some(b'\\') => result.push(b'\\'),
                        Some(b'x') => {
                            let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
                            result.push(
                                u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16)
                                    .unwrap(),
                            );
                        }
                        _ => panic!("未知转义"),
                    }
                } else {
                    result.push(byte);
                }
            }
            result
        }

        let mut mixed = Vec::new();
        for byte in 0..=u8::MAX {
            mixed.extend_from_slice("中文🚀\\x00\r\n\t".as_bytes());
            mixed.extend_from_slice(&[byte, byte.wrapping_add(1), 0xff]);
        }
        assert_eq!(unescape(&encode_escaped(&mixed)), mixed);
    }
}

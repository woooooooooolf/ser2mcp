//! 文件流式发送：分块读取 + 可选 base64 编码（每 76 字符换行）+ 耗时估算。
//!
//! 设计原则（透明原则）：只负责"把文件字节发出去"，不解析数据格式、
//! 不做 CRC/固件协议、不主动发 EOF——需要时由模型在宿主侧或对话内组织。

use crate::manager::{ErrorCode, ErrorStage, IoError};
use std::fs::File;
use std::io::Read;

use base64::{Engine as _, engine::general_purpose::STANDARD};

/// base64 每行字符数（MIME 惯例；对端 `cat > file` 在 icanon 模式下按行读）。
pub const BASE64_LINE_WIDTH: usize = 76;
/// 默认分片大小（字节）：保守默认值（宁小勿大）。
/// 模型应依据对端 tty 缓冲限制与波特率显式覆盖（见工具描述）。
pub const DEFAULT_CHUNK_SIZE: usize = 256;
/// 分片允许的最大原始字节数，避免用户参数导致进程级 OOM。
pub const MAX_CHUNK_SIZE: usize = 1024 * 1024;

/// 发送编码模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum SendMode {
    /// 原样按字节发送（默认）。
    Text,
    /// 服务器 base64 编码后发送，每 76 字符自动插入 `\n`，文件末尾补 `\n`。
    Base64,
}

// 只接受与 Schema 一致的小写 JSON 字符串，拒绝外部标签对象等枚举替代写法。
impl<'de> serde::Deserialize<'de> for SendMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl SendMode {
    /// 严格按接口声明的小写字符串解析发送模式。
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "text" => Ok(Self::Text),
            "base64" => Ok(Self::Base64),
            _ => Err("mode 必须为 text 或 base64".into()),
        }
    }

    /// 模式的规范化名称（text / base64）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Base64 => "base64",
        }
    }
}

/// 耗时/字节数估算结果（`uart_send_estimate` 返回值）。
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Estimate {
    /// 原始文件字节数。
    pub file_size: u64,
    /// 编码模式（text/base64）。
    pub mode: SendMode,
    /// 分片大小（原始字节）。
    #[schemars(range(min = 1, max = MAX_CHUNK_SIZE))]
    pub chunk_size: usize,
    /// 两个非空输出片之间的间隔（毫秒）。末片之后不等待。
    #[schemars(range(max = crate::manager::MAX_SEND_GAP_MS))]
    pub gap_ms: u64,
    /// 波特率。
    #[schemars(range(min = crate::manager::MIN_BAUDRATE, max = crate::manager::MAX_BAUDRATE))]
    pub baudrate: u32,
    /// 预计写入串口的字节数（base64 模式含换行）。
    pub est_sent_bytes: u64,
    /// 预计实际写入串口的分片数；base64 模式包含文件末尾的编码收尾/换行片。
    pub est_chunks: u64,
    /// 预计耗时（毫秒）。
    pub est_time_ms: u64,
    /// 估算公式说明。
    pub formula: String,
}

/// 按波特率估算发送耗时与字节数（8N1：每字节 10 bit；未计片间 flush 开销，
/// 实际耗时通常略高于估算值）。
pub fn estimate(
    mode: SendMode,
    file_size: u64,
    chunk_size: usize,
    gap_ms: u64,
    baudrate: u32,
) -> Result<Estimate, IoError> {
    if !(1..=MAX_CHUNK_SIZE).contains(&chunk_size) {
        return Err(IoError::new(
            ErrorCode::InvalidArgument,
            ErrorStage::Validate,
            "分片长度超出范围",
        )
        .with_field("chunk_size"));
    }
    crate::manager::parse_baudrate(baudrate).map_err(|e| {
        IoError::new(ErrorCode::InvalidArgument, ErrorStage::Validate, e).with_field("baudrate")
    })?;
    if gap_ms > crate::manager::MAX_SEND_GAP_MS {
        return Err(IoError::new(
            ErrorCode::InvalidArgument,
            ErrorStage::Validate,
            "片间间隔超出范围",
        )
        .with_field("gap_ms"));
    }
    let raw_chunks = file_size.div_ceil(chunk_size as u64);
    let (sent_bytes, chunks, formula) = match mode {
        SendMode::Text => (
            u128::from(file_size),
            raw_chunks,
            "text: sent = file_size; chunks = ceil(file_size/chunk_size); time_ms = floor(sent × 10000 / baudrate) + max(chunks - 1, 0) × gap_ms",
        ),
        SendMode::Base64 => {
            let enc = u128::from(file_size).div_ceil(3) * 4;
            let newlines = enc.div_ceil(BASE64_LINE_WIDTH as u128);
            (
                enc + newlines,
                estimate_base64_chunks(file_size, chunk_size as u64),
                "base64: sent = ceil(file_size/3)×4 + 换行数; chunks = 实际编码写入片数（含末尾收尾/换行片）; time_ms = floor(sent × 10000 / baudrate) + max(chunks - 1, 0) × gap_ms",
            )
        }
    };
    // 稀疏文件的字节数乘 10000 后可能超出 u64，即使最终的商仍能表示。
    let overflow = || {
        IoError::new(
            ErrorCode::EstimateOverflow,
            ErrorStage::Estimate,
            "文件字节数或耗时超出可表示范围",
        )
    };
    let time_ms = (sent_bytes * 10_000 / u128::from(baudrate))
        .checked_add(u128::from(chunks.saturating_sub(1)) * u128::from(gap_ms))
        .ok_or_else(overflow)?;
    Ok(Estimate {
        file_size,
        mode,
        chunk_size,
        gap_ms,
        baudrate,
        est_sent_bytes: u64::try_from(sent_bytes).map_err(|_| overflow())?,
        est_chunks: chunks,
        est_time_ms: u64::try_from(time_ms).map_err(|_| overflow())?,
        formula: formula.into(),
    })
}

/// 根据文件大小和原始分片大小，计算 [`ChunkIter`] 在 base64 模式下实际产出的
/// 非空写入片数。编码会跨原始分片保留 1–2 个尾字节，并为任何非空文件额外产出
/// 一个末尾收尾/换行片，因此不能直接使用原始分片数。
fn estimate_base64_chunks(file_size: u64, chunk_size: u64) -> u64 {
    if file_size == 0 {
        return 0;
    }
    if chunk_size < 3 {
        // 每次最多新增一个完整的 3 字节编码组；其余字节及末尾换行在收尾片输出。
        return file_size / 3 + 1;
    }

    let full_chunks = file_size / chunk_size;
    let remainder = file_size % chunk_size;
    let final_raw_chunk_emits = remainder > 0 && (full_chunks * chunk_size) % 3 + remainder >= 3;
    full_chunks + u64::from(final_raw_chunk_emits) + 1
}

/// 分片迭代器：从文件流式读取并编码。
///
/// - `Text` 模式：每片为 `chunk_size` 原始字节（EOF 短片除外）。
/// - `Base64` 模式：每片为 `chunk_size` 原始字节编码后的 base64 文本，按
///   `BASE64_LINE_WIDTH` 行宽跨片连续断行（`\n`），文件末尾补 `\n` 保证
///   对端 icanon 行读能收到最后一行。
///
/// 读取文件失败时产出 `Err` 后终止（`None`）。
pub struct ChunkIter {
    file: File,
    mode: SendMode,
    chunk_size: usize,
    /// base64 模式下当前行已输出的字符数（跨片连续）。
    line_pos: usize,
    /// base64 模式下尚未凑满 3 字节的尾部，跨原始文件分片保留。
    base64_tail: Vec<u8>,
    raw_bytes: u64,
    remaining: u64,
    done: bool,
}

fn file_changed(message: String) -> IoError {
    IoError::new(ErrorCode::FileChanged, ErrorStage::FileRead, message).with_field("path")
}

fn file_read_failed(message: String) -> IoError {
    IoError::new(ErrorCode::FileReadFailed, ErrorStage::FileRead, message).with_field("path")
}

impl ChunkIter {
    /// 创建分片迭代器（`chunk_size` 限制在 1..=`MAX_CHUNK_SIZE`）。
    /// raw_bytes 必须来自打开时的同一文件句柄。文件指针应在起点。
    pub fn new(file: File, mode: SendMode, chunk_size: usize, raw_bytes: u64) -> Self {
        let chunk_size = chunk_size.clamp(1, MAX_CHUNK_SIZE);
        Self {
            file,
            mode,
            chunk_size,
            line_pos: 0,
            base64_tail: Vec::with_capacity(2),
            raw_bytes,
            remaining: raw_bytes,
            done: false,
        }
    }

    /// 打开句柄时约定的原始长度。
    pub fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

    fn verify_length(&self) -> Result<(), IoError> {
        let len = self
            .file
            .metadata()
            .map_err(|e| file_read_failed(format!("复核文件长度失败: {e}")))?
            .len();
        if len != self.raw_bytes {
            return Err(file_changed(format!(
                "源文件长度变化，预期 {} 字节，当前 {len} 字节",
                self.raw_bytes
            )));
        }
        Ok(())
    }

    fn verify_eof(&mut self) -> Result<(), IoError> {
        self.verify_length()?;
        // 某些系统伪文件报告为零长度普通文件，实际仍能读到内容。
        let mut extra = [0];
        if self
            .file
            .read(&mut extra)
            .map_err(|e| file_read_failed(format!("检查文件结尾失败: {e}")))?
            != 0
        {
            return Err(file_changed(format!(
                "源文件内容超过约定的 {} 字节",
                self.raw_bytes
            )));
        }
        Ok(())
    }

    /// 只在成功刷新一个输出片后调用。不预读下一片。Base64 的最后一次原始读取
    /// 之后还可能有 padding 和换行，须等到编码器确已收尾再复核 EOF。
    pub(crate) fn confirm_final_output(&mut self) -> Result<bool, IoError> {
        if self.remaining != 0 || (self.mode == SendMode::Base64 && !self.done) {
            return Ok(false);
        }
        self.verify_eof()?;
        self.done = true;
        Ok(true)
    }

    fn read_full(&mut self) -> Result<Option<Vec<u8>>, IoError> {
        if self.remaining == 0 {
            self.verify_eof()?;
            return Ok(None);
        }
        if self.remaining == self.raw_bytes {
            self.verify_length()?;
        }
        let n = self.remaining.min(self.chunk_size as u64) as usize;
        let mut data = vec![0; n];
        self.file.read_exact(&mut data).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                file_changed(format!("源文件提前结束，预期 {} 字节", self.raw_bytes))
            } else {
                file_read_failed(format!("读取文件失败: {e}"))
            }
        })?;
        self.remaining -= n as u64;
        Ok(Some(data))
    }

    /// 对不含 padding 的完整 base64 输入编码并按行宽断行。
    fn wrap_base64(&mut self, enc: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(enc.len() + enc.len() / BASE64_LINE_WIDTH + 1);
        for b in enc.bytes() {
            if self.line_pos >= BASE64_LINE_WIDTH {
                out.push(b'\n');
                self.line_pos = 0;
            }
            out.push(b);
            self.line_pos += 1;
        }
        out
    }

    /// base64 编码一个原始分片，同时把 1-2 个尾部字节保留到下一分片。
    /// 这样 padding 只会出现在整个文件的末尾，而不会出现在分片中间。
    fn encode_chunk(&mut self, raw: &[u8]) -> Vec<u8> {
        let mut input = std::mem::take(&mut self.base64_tail);
        input.extend_from_slice(raw);
        let complete_len = input.len() / 3 * 3;
        self.base64_tail = input[complete_len..].to_vec();
        if complete_len == 0 {
            return Vec::new();
        }
        let enc = STANDARD.encode(&input[..complete_len]);
        self.wrap_base64(&enc)
    }

    /// 编码文件尾部并补齐最后一行换行。
    fn finish_base64(&mut self) -> Vec<u8> {
        let mut out = if self.base64_tail.is_empty() {
            Vec::new()
        } else {
            let tail = std::mem::take(&mut self.base64_tail);
            let enc = STANDARD.encode(tail);
            self.wrap_base64(&enc)
        };
        if self.line_pos > 0 {
            out.push(b'\n');
            self.line_pos = 0;
        }
        out
    }
}

impl Iterator for ChunkIter {
    type Item = Result<Vec<u8>, IoError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            let raw = match self.read_full() {
                Ok(Some(v)) => v,
                Ok(None) => {
                    self.done = true;
                    return match self.mode {
                        SendMode::Text => None,
                        SendMode::Base64 => {
                            let tail = self.finish_base64();
                            (!tail.is_empty()).then_some(Ok(tail))
                        }
                    };
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            let chunk = match self.mode {
                SendMode::Text => raw,
                SendMode::Base64 => self.encode_chunk(&raw),
            };
            if !chunk.is_empty() {
                return Some(Ok(chunk));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 进程内唯一计数器：并行测试在同一纳秒创建临时文件时避免命名冲突
    /// （as_nanos 命名在并行下可能碰撞，导致 create(true) 覆盖损坏数据）。
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 创建临时文件（写入数据后指针回到开头），返回 (File, path) 供测试后清理。
    fn tempfile_with(data: &[u8]) -> (File, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "ser2mcp-sendfile-test-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut f = std::fs::File::options()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.write_all(data).unwrap();
        f.flush().unwrap();
        f.seek(std::io::SeekFrom::Start(0)).unwrap();
        (f, path)
    }

    fn chunks_of(data: &[u8], mode: SendMode, chunk_size: usize) -> Vec<Vec<u8>> {
        let (f, path) = tempfile_with(data);
        let out: Vec<Vec<u8>> = ChunkIter::new(f, mode, chunk_size, data.len() as u64)
            .map(|c| c.unwrap())
            .collect();
        let _ = std::fs::remove_file(&path);
        out
    }

    #[test]
    fn send_mode_json_is_a_lowercase_string() {
        for expected in [SendMode::Text, SendMode::Base64] {
            let value = serde_json::to_value(expected).unwrap();
            assert_eq!(value, expected.as_str());
            assert_eq!(serde_json::from_value::<SendMode>(value).unwrap(), expected);
        }
        for invalid in [r#""TEXT""#, r#""Base64""#, r#"{"text":null}"#, "0", "null"] {
            assert!(
                serde_json::from_str::<SendMode>(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn text_chunks_split_by_size() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let chunks = chunks_of(&data, SendMode::Text, 256);
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0].len(), 256);
        assert_eq!(chunks[3].len(), 1000 - 3 * 256);
        let joined: Vec<u8> = chunks.into_iter().flatten().collect();
        assert_eq!(joined, data);
    }

    #[test]
    fn base64_roundtrip_with_newlines() {
        // 覆盖：非 3 倍数长度 + 跨行边界（76 字符 = 57 原始字节）。
        let data: Vec<u8> = (0..500u32).map(|i| (i % 251) as u8).collect();
        let out: Vec<u8> = chunks_of(&data, SendMode::Base64, 57)
            .into_iter()
            .flatten()
            .collect();
        let s = String::from_utf8(out.clone()).unwrap();
        // 每行 ≤ 76 字符，以 \n 结尾。
        assert!(s.ends_with('\n'));
        for line in s.lines() {
            assert!(line.len() <= BASE64_LINE_WIDTH);
        }
        // 解码（去掉换行后）与原始一致。
        let stripped: Vec<u8> = out.into_iter().filter(|&b| b != b'\n').collect();
        let decoded = STANDARD.decode(stripped).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn base64_roundtrip_with_non_multiple_of_three_chunks() {
        // 默认 chunk_size=256 不是 3 的倍数，padding 只能出现在整个文件末尾。
        let data: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
        let out: Vec<u8> = chunks_of(&data, SendMode::Base64, 256)
            .into_iter()
            .flatten()
            .collect();
        assert!(out.ends_with(b"\n"));
        let stripped: Vec<u8> = out.into_iter().filter(|&b| b != b'\n').collect();
        let decoded = STANDARD.decode(stripped).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn base64_line_width_respected_across_chunks() {
        // chunk_size=76 原始字节 → 编码 104 字符：第一片 76 字符行满插 \n，余 28 字符续行。
        let data = vec![0x41u8; 76];
        let chunks = chunks_of(&data, SendMode::Base64, 76);
        assert_eq!(chunks.len(), 2); // 编码块 + 末尾补 \n 片
        let out: Vec<u8> = chunks.into_iter().flatten().collect();
        let s = String::from_utf8(out).unwrap();
        assert!(s.ends_with('\n'));
        assert_eq!(s.matches('\n').count(), 2); // 行满换行 + 末尾补换行
        let stripped: Vec<u8> = s.bytes().filter(|&b| b != b'\n').collect();
        let decoded = STANDARD.decode(stripped).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn empty_file_produces_nothing() {
        let (f, path) = tempfile_with(b"");
        assert_eq!(ChunkIter::new(f, SendMode::Base64, 256, 0).count(), 0);
        let (f, path2) = tempfile_with(b"");
        assert_eq!(ChunkIter::new(f, SendMode::Text, 256, 0).count(), 0);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path2);
    }

    #[test]
    fn changing_file_length_rejects_growth_and_early_eof() {
        for mode in [SendMode::Text, SendMode::Base64] {
            for grow in [false, true] {
                let (file, path) = tempfile_with(b"ABCDEFGH");
                let mut writer = File::options().write(true).open(&path).unwrap();
                let mut chunks = ChunkIter::new(file, mode, 4, 8);
                let first = chunks.next().unwrap().unwrap();
                assert_eq!(first.len(), 4);
                if grow {
                    writer.seek(std::io::SeekFrom::End(0)).unwrap();
                    writer.write_all(b"IJKL").unwrap();
                } else {
                    writer.set_len(4).unwrap();
                }
                drop(writer);
                let rest: Vec<_> = chunks.collect();
                let _ = std::fs::remove_file(path);
                assert!(
                    matches!(rest.last(), Some(Err(_))),
                    "{mode:?} grow={grow} {rest:?}"
                );
                assert!(rest.iter().flatten().map(Vec::len).sum::<usize>() <= 4);
            }
        }
    }

    #[test]
    fn estimate_does_not_wrap_for_large_sparse_inputs() {
        let e = estimate(SendMode::Text, 2_000_000_000_000_000, 256, 0, 4_000_000).unwrap();
        assert_eq!(e.est_time_ms, 5_000_000_000_000);
        for mode in [SendMode::Text, SendMode::Base64] {
            let e = estimate(mode, u64::MAX, 1, 60_000, 50).unwrap_err();
            assert_eq!(
                (e.code, e.stage),
                (ErrorCode::EstimateOverflow, ErrorStage::Estimate)
            );
        }
    }

    #[test]
    fn estimate_formula_sane() {
        let e = estimate(SendMode::Text, 1152, 256, 0, 115200).unwrap();
        assert_eq!(e.est_sent_bytes, 1152);
        assert_eq!(e.est_chunks, 5);
        // 1152 字节 × 10 bit / 115200 = 0.1s = 100ms
        assert_eq!(e.est_time_ms, 100);
        let e = estimate(SendMode::Base64, 3, 256, 0, 115200).unwrap();
        // 3 字节 → 4 字符 base64，1 行换行
        assert_eq!(e.est_sent_bytes, 5);
        assert_eq!(e.est_chunks, 2); // 编码片 + 末尾换行片
        assert_eq!(e.est_time_ms, 0); // 5*10/115200*1000 = 0.43 → 0
    }

    #[test]
    fn estimates_count_gaps_only_between_nonempty_output_chunks() {
        for mode in [SendMode::Text, SendMode::Base64] {
            for size in [0, 1, 2, 3, 4, 5, 56, 57, 58, 114, 115, 257] {
                for chunk in [1, 2, 3, 4, 57, 256] {
                    let output = chunks_of(&vec![0x55; size], mode, chunk);
                    let count = output.len() as u64;
                    let bytes = output.iter().map(|c| c.len() as u64).sum::<u64>();
                    let e = estimate(mode, size as u64, chunk, 71, 115200).unwrap();
                    assert_eq!((e.est_chunks, e.est_sent_bytes), (count, bytes));
                    assert_eq!(
                        e.est_time_ms,
                        bytes * 10000 / 115200 + count.saturating_sub(1) * 71
                    );
                }
            }
        }
    }

    #[test]
    fn base64_estimated_chunks_match_iterator() {
        for size in 0..=300usize {
            let data = vec![0x41; size];
            for chunk_size in [1usize, 2, 3, 4, 5, 7, 57, 76, 256] {
                let actual = chunks_of(&data, SendMode::Base64, chunk_size).len() as u64;
                let estimated = estimate(SendMode::Base64, size as u64, chunk_size, 0, 115200)
                    .unwrap()
                    .est_chunks;
                assert_eq!(estimated, actual, "size={size}, chunk_size={chunk_size}");
            }
        }
    }
}

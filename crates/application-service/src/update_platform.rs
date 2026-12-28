//! 跨平台 GitHub Releases 在线更新下载、校验与原子替换重启适配器
//!
//! 遵循 ADR-0004 与 ADR-0006：
//! - 零新增外部 Crate，纯 Rust 实现 SHA-256、最小 RFC 8259 JSON 解析与 ZIP 中央目录校验
//! - 使用系统 `curl` 执行匿名只读 HTTPS 请求，逐跳手动检查重定向并校验官方域名白名单
//! - 拒绝路径遍历、绝对路径与逃逸根目录的符号/硬链接，限制下载与解压体积
//! - 仅在校验与暂存全部成功后启动脱离主进程的替换脚本，失败时完整保留旧版与用户数据
//! - 诊断错误与进程输出不携带原始 URL 查询参数、剪切板数据或本地文件路径

use crate::update::{
    validate_update_url, DownloadedUpdate, ReleaseCheckResponse, UpdateAssetInfo,
    UpdateCheckRequest, UpdateError, UpdateErrorCode, UpdatePort, UpdateReleaseInfo,
};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Release 元数据 API 响应允许的最大字节数（2 MiB）
pub const MAX_RELEASE_JSON_BYTES: u64 = 2 * 1024 * 1024;

/// `.sha256` 校验文件允许的最大字节数（64 KiB）
pub const MAX_CHECKSUM_BYTES: u64 = 64 * 1024;

/// 更新归档下载允许的最大字节数（256 MiB）
pub const MAX_UPDATE_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// 解压后全部常规文件总字节上限（512 MiB，防压缩炸弹）
pub const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;

/// 手动重定向跟踪允许的最大跳数
pub const MAX_REDIRECT_HOPS: usize = 5;

/// JSON 嵌套最大深度，避免恶意输入触发栈溢出
const MAX_JSON_DEPTH: usize = 64;

/// TAR 扩展头（GNU longname/longlink、PAX）最大允许字节数
const MAX_TAR_METADATA_BYTES: u64 = 64 * 1024;

/// ZIP 中央目录最大允许字节数（4 MiB）
const MAX_ZIP_CENTRAL_DIR_BYTES: u64 = 4 * 1024 * 1024;

/// Linux / Windows 托管安装标记文件名
const MANAGED_MARKER_FILE: &str = ".lumaclip-managed";

/// 私有临时下载目录前缀（清理时仅在匹配此前缀时删除父目录）
const DOWNLOAD_DIR_PREFIX: &str = "lumaclip-update-";

/// 私有同文件系统暂存目录前缀
const STAGING_DIR_PREFIX: &str = ".lumaclip-update-staging-";

/// HTTP 连接超时（秒）
const CURL_CONNECT_TIMEOUT_SECS: &str = "10";

/// API 元数据请求总超时（秒）
const API_MAX_TIME_SECS: u32 = 30;

/// 更新载荷下载总超时（秒）
const DOWNLOAD_MAX_TIME_SECS: u32 = 300;

/// 轮询下载进程进度与体积上限的间隔
const DOWNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// 生成唯一临时目录名的进程内递增序号
static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// SHA-256 初始哈希值（FIPS 180-4）
const SHA256_INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// SHA-256 轮常量（FIPS 180-4）
const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// 纯 Rust 流式 SHA-256 计算器（零 `unsafe`）
struct Sha256Hasher {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256Hasher {
    fn new() -> Self {
        Self {
            state: SHA256_INITIAL_STATE,
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(input.len() as u64);
        if self.buffer_len > 0 {
            let needed = 64 - self.buffer_len;
            let take = needed.min(input.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress_block(&block);
                self.buffer_len = 0;
            }
        }
        while input.len() >= 64 {
            let (head, tail) = input.split_at(64);
            let mut block = [0u8; 64];
            block.copy_from_slice(head);
            self.compress_block(&block);
            input = tail;
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..].fill(0);
            let block = self.buffer;
            self.compress_block(&block);
            self.buffer_len = 0;
        }
        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress_block(&block);

        let mut digest = [0u8; 32];
        for (idx, word) in self.state.iter().enumerate() {
            digest[idx * 4..(idx + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress_block(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (idx, word) in w.iter_mut().take(16).enumerate() {
            let start = idx * 4;
            *word = u32::from_be_bytes([
                block[start],
                block[start + 1],
                block[start + 2],
                block[start + 3],
            ]);
        }
        for idx in 16..64 {
            let s0 =
                w[idx - 15].rotate_right(7) ^ w[idx - 15].rotate_right(18) ^ (w[idx - 15] >> 3);
            let s1 = w[idx - 2].rotate_right(17) ^ w[idx - 2].rotate_right(19) ^ (w[idx - 2] >> 10);
            w[idx] = w[idx - 16]
                .wrapping_add(s0)
                .wrapping_add(w[idx - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for idx in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_ROUND_CONSTANTS[idx])
                .wrapping_add(w[idx]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// 将 32 字节摘要编码为小写十六进制字符串
fn encode_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 计算字节切片的 SHA-256 原始摘要
pub fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

/// 计算字节切片的 SHA-256 小写十六进制摘要
pub fn sha256_hex(bytes: &[u8]) -> String {
    encode_hex(&sha256_digest(bytes))
}

/// 流式计算文件的 SHA-256 小写十六进制摘要
pub fn sha256_file_hex(path: &Path) -> Result<String, UpdateError> {
    let mut file =
        File::open(path).map_err(|_| UpdateError::new(UpdateErrorCode::ChecksumMismatch))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|_| UpdateError::new(UpdateErrorCode::ChecksumMismatch))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(encode_hex(&hasher.finalize()))
}

// ============================================================================
// 最小 RFC 8259 JSON 解析器（用于 GitHub Releases latest API 响应）
// ============================================================================

#[derive(Debug, PartialEq, Eq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    fn get(&self, key: &str) -> Option<&JsonValue> {
        let Self::Object(entries) = self else {
            return None;
        };
        entries.iter().find_map(|(k, v)| (k == key).then_some(v))
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value.as_str()),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(raw) => {
                if raw.starts_with('-') || raw.contains(['.', 'e', 'E']) {
                    return None;
                }
                raw.parse::<u64>().ok()
            }
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn parse(mut self) -> Result<JsonValue, UpdateErrorCode> {
        self.skip_ws();
        let value = self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(UpdateErrorCode::InvalidResponse);
        }
        Ok(value)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Result<u8, UpdateErrorCode> {
        let byte = self
            .bytes
            .get(self.pos)
            .copied()
            .ok_or(UpdateErrorCode::InvalidResponse)?;
        self.pos += 1;
        Ok(byte)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), UpdateErrorCode> {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(UpdateErrorCode::InvalidResponse)
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, UpdateErrorCode> {
        if depth > MAX_JSON_DEPTH {
            return Err(UpdateErrorCode::InvalidResponse);
        }
        self.skip_ws();
        match self.peek().ok_or(UpdateErrorCode::InvalidResponse)? {
            b'"' => self.parse_string().map(JsonValue::String),
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b't' => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            b'f' => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            b'n' => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            _ => Err(UpdateErrorCode::InvalidResponse),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, UpdateErrorCode> {
        self.next_byte()?; // '{'
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(UpdateErrorCode::InvalidResponse);
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next_byte()? != b':' {
                return Err(UpdateErrorCode::InvalidResponse);
            }
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.next_byte()? {
                b',' => continue,
                b'}' => return Ok(JsonValue::Object(entries)),
                _ => return Err(UpdateErrorCode::InvalidResponse),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, UpdateErrorCode> {
        self.next_byte()?; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let value = self.parse_value(depth)?;
            items.push(value);
            self.skip_ws();
            match self.next_byte()? {
                b',' => continue,
                b']' => return Ok(JsonValue::Array(items)),
                _ => return Err(UpdateErrorCode::InvalidResponse),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, UpdateErrorCode> {
        if self.next_byte()? != b'"' {
            return Err(UpdateErrorCode::InvalidResponse);
        }
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let byte = self.bytes[self.pos];
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.next_byte()?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code_unit = self.parse_hex_u16()?;
                            if (0xD800..=0xDBFF).contains(&code_unit) {
                                if self.next_byte()? != b'\\' || self.next_byte()? != b'u' {
                                    return Err(UpdateErrorCode::InvalidResponse);
                                }
                                let low = self.parse_hex_u16()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(UpdateErrorCode::InvalidResponse);
                                }
                                let high_bits = u32::from(code_unit - 0xD800) << 10;
                                let low_bits = u32::from(low - 0xDC00);
                                let scalar = 0x10000 + high_bits + low_bits;
                                let ch = char::from_u32(scalar)
                                    .ok_or(UpdateErrorCode::InvalidResponse)?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                return Err(UpdateErrorCode::InvalidResponse);
                            } else {
                                let ch = char::from_u32(u32::from(code_unit))
                                    .ok_or(UpdateErrorCode::InvalidResponse)?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(UpdateErrorCode::InvalidResponse),
                    }
                }
                0x00..=0x1F => return Err(UpdateErrorCode::InvalidResponse),
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| UpdateErrorCode::InvalidResponse)?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or(UpdateErrorCode::InvalidResponse)?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(UpdateErrorCode::InvalidResponse)
    }

    fn parse_hex_u16(&mut self) -> Result<u16, UpdateErrorCode> {
        let mut value = 0u16;
        for _ in 0..4 {
            let byte = self.next_byte()?;
            let digit = match byte {
                b'0'..=b'9' => u16::from(byte - b'0'),
                b'a'..=b'f' => u16::from(byte - b'a' + 10),
                b'A'..=b'F' => u16::from(byte - b'A' + 10),
                _ => return Err(UpdateErrorCode::InvalidResponse),
            };
            value = (value << 4) | digit;
        }
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<String, UpdateErrorCode> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next_byte()? {
            b'0' => {}
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(UpdateErrorCode::InvalidResponse),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.next_byte()?.is_ascii_digit() {
                return Err(UpdateErrorCode::InvalidResponse);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.next_byte()?.is_ascii_digit() {
                return Err(UpdateErrorCode::InvalidResponse);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| UpdateErrorCode::InvalidResponse)?;
        Ok(raw.to_owned())
    }
}

/// 解析 GitHub Releases `/releases/latest` JSON 响应
///
/// 拒绝草稿（`draft: true`）与预发布（`prerelease: true`）版本
pub fn parse_github_release_json(json: &str) -> Result<ReleaseCheckResponse, UpdateErrorCode> {
    let root = JsonParser::new(json).parse()?;
    if !matches!(root, JsonValue::Object(_)) {
        return Err(UpdateErrorCode::InvalidResponse);
    }
    if let Some(draft) = root.get("draft") {
        if draft.as_bool().ok_or(UpdateErrorCode::InvalidResponse)? {
            return Err(UpdateErrorCode::InvalidResponse);
        }
    }
    if let Some(prerelease) = root.get("prerelease") {
        if prerelease
            .as_bool()
            .ok_or(UpdateErrorCode::InvalidResponse)?
        {
            return Err(UpdateErrorCode::InvalidResponse);
        }
    }
    let tag_name = root
        .get("tag_name")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or(UpdateErrorCode::InvalidResponse)?
        .to_owned();
    let html_url = root
        .get("html_url")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or(UpdateErrorCode::InvalidResponse)?
        .to_owned();
    let raw_assets = root
        .get("assets")
        .and_then(JsonValue::as_array)
        .ok_or(UpdateErrorCode::InvalidResponse)?;
    let mut assets = Vec::with_capacity(raw_assets.len());
    for item in raw_assets {
        let name = item
            .get("name")
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty())
            .ok_or(UpdateErrorCode::InvalidResponse)?
            .to_owned();
        let download_url = item
            .get("browser_download_url")
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty())
            .ok_or(UpdateErrorCode::InvalidResponse)?
            .to_owned();
        let size_bytes = match item.get("size") {
            Some(JsonValue::Null) | None => None,
            Some(value) => Some(value.as_u64().ok_or(UpdateErrorCode::InvalidResponse)?),
        };
        assets.push(UpdateAssetInfo {
            name,
            download_url,
            size_bytes,
        });
    }
    Ok(ReleaseCheckResponse {
        tag_name,
        html_url,
        assets,
    })
}

// ============================================================================
// HTTPS 单跳传输抽象、手动重定向校验与系统 curl 实现
// ============================================================================

/// 单跳 HTTP 响应摘要（不向调用方暴露完整响应头或原始 URL）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpHopResponse {
    /// HTTP 状态码
    pub status_code: u16,
    /// 可选的 `Location` 重定向目标
    pub location: Option<String>,
    /// 可选的 `Content-Length` 字节数
    pub content_length: Option<u64>,
    /// 写入 `output_path` 的响应体字节数
    pub body_len: u64,
}

/// 单跳与多跳 HTTP 请求共享的传输约束与头选项
#[derive(Clone, Copy, Debug)]
pub struct HttpRequestOptions<'a> {
    /// 可选的 `Accept` 头
    pub accept: Option<&'a str>,
    /// 可选的 `X-GitHub-Api-Version` 头
    pub api_version: Option<&'a str>,
    /// 响应体最大允许字节数
    pub max_bytes: u64,
    /// 单跳超时（秒）
    pub max_time_secs: u32,
    /// 预期的总大小（用于在响应头未解析出 `Content-Length` 时上报进度）
    pub expected_total: Option<u64>,
    /// 请求失败时应返回的错误码
    pub failure_code: UpdateErrorCode,
}

/// 单跳 HTTP 请求参数
#[derive(Clone, Copy, Debug)]
pub struct HttpHopRequest<'a> {
    /// 已经过 [`validate_update_url`] 校验的 HTTPS URL
    pub url: &'a str,
    /// 共享请求约束与可选请求头
    pub options: HttpRequestOptions<'a>,
}

/// 单跳 HTTP 传输边界（便于离线单元测试替换系统 `curl`）
pub trait UpdateHttpTransport: Send {
    /// 执行单跳 HTTPS 请求，严禁自动跟随重定向
    fn fetch_hop(
        &mut self,
        request: &HttpHopRequest<'_>,
        output_path: &Path,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<HttpHopResponse, UpdateError>;
}

/// 解析 HTTP 响应头文本，提取最后一个状态码、`Location` 与 `Content-Length`
pub fn parse_response_headers(
    raw: &str,
) -> Result<(u16, Option<String>, Option<u64>), UpdateErrorCode> {
    let mut status_code = None;
    let mut location = None;
    let mut content_length = None;

    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("HTTP/") {
            let mut parts = rest.split_whitespace();
            let _version = parts.next();
            if let Some(code_str) = parts.next() {
                if let Ok(code) = code_str.parse::<u16>() {
                    status_code = Some(code);
                    // 新的响应头块开始时重置旧头（例如 100 Continue 后跟随正式响应）
                    location = None;
                    content_length = None;
                }
            }
            continue;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let trimmed_value = value.trim();
            if lower == "location" {
                location = (!trimmed_value.is_empty()).then(|| trimmed_value.to_owned());
            } else if lower == "content-length" {
                content_length = trimmed_value.parse::<u64>().ok();
            }
        }
    }

    let status = status_code.ok_or(UpdateErrorCode::InvalidResponse)?;
    Ok((status, location, content_length))
}

/// 解析并规范化重定向目标，随后由调用方执行 [`validate_update_url`]
fn resolve_redirect_url(current_url: &str, location: &str) -> Result<String, UpdateErrorCode> {
    if location.is_empty()
        || location
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || location.contains('\\')
    {
        return Err(UpdateErrorCode::InsecureUrl);
    }
    if location.contains("://") {
        return Ok(location.to_owned());
    }
    if location.starts_with("//") {
        return Ok(format!("https:{location}"));
    }
    if location.starts_with('/') {
        let Some((scheme, rest)) = current_url.split_once("://") else {
            return Err(UpdateErrorCode::InsecureUrl);
        };
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() {
            return Err(UpdateErrorCode::HostDisallowed);
        }
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    Err(UpdateErrorCode::InsecureUrl)
}

/// 多跳重定向请求参数（复用 [`HttpRequestOptions`] 集中承载体积与超时边界）
#[derive(Clone, Copy, Debug)]
pub struct RedirectRequest<'a> {
    /// 初始请求地址
    pub initial_url: &'a str,
    /// 共享请求约束与可选请求头
    pub options: HttpRequestOptions<'a>,
}

/// 逐跳手动检查重定向并校验每一跳 URL 是否满足 HTTPS 与 GitHub 白名单
pub fn fetch_with_redirects(
    transport: &mut dyn UpdateHttpTransport,
    redirect: &RedirectRequest<'_>,
    output_path: &Path,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<HttpHopResponse, UpdateError> {
    let options = redirect.options;
    let mut current_url = redirect.initial_url.to_owned();
    for hop in 0..=MAX_REDIRECT_HOPS {
        validate_update_url(&current_url).map_err(|code| {
            let _ = fs::remove_file(output_path);
            UpdateError::new(code)
        })?;
        let _ = fs::remove_file(output_path);

        let request = HttpHopRequest {
            url: &current_url,
            options,
        };
        let response = match transport.fetch_hop(&request, output_path, on_progress) {
            Ok(response) => response,
            Err(error) => {
                let _ = fs::remove_file(output_path);
                return Err(error);
            }
        };

        if matches!(response.status_code, 301 | 302 | 303 | 307 | 308) {
            let _ = fs::remove_file(output_path);
            if hop == MAX_REDIRECT_HOPS {
                return Err(UpdateError::new(options.failure_code));
            }
            let Some(location) = response.location.as_deref() else {
                return Err(UpdateError::new(options.failure_code));
            };
            let next_url =
                resolve_redirect_url(&current_url, location).map_err(UpdateError::new)?;
            validate_update_url(&next_url).map_err(UpdateError::new)?;
            current_url = next_url;
            continue;
        }

        if (200..=299).contains(&response.status_code) {
            if response.body_len > options.max_bytes {
                let _ = fs::remove_file(output_path);
                return Err(UpdateError::new(options.failure_code));
            }
            return Ok(response);
        }

        let _ = fs::remove_file(output_path);
        return Err(UpdateError::new(options.failure_code));
    }

    let _ = fs::remove_file(output_path);
    Err(UpdateError::new(options.failure_code))
}

/// 基于系统 `curl` 的单跳 HTTPS 传输实现
///
/// 始终传递 `-q` 禁用用户 `.curlrc`，并强制 `--max-redirs 0 --proto =https --proto-redir =https`
/// 且丢弃 `stderr`，避免泄露带查询参数的 URL 或本地路径
pub struct CurlHttpTransport {
    program: PathBuf,
    user_agent: String,
}

impl CurlHttpTransport {
    /// 创建使用当前平台默认系统 `curl` 命令的传输器
    pub fn system(current_version: &str) -> Self {
        let program = if cfg!(windows) {
            PathBuf::from("curl.exe")
        } else {
            PathBuf::from("curl")
        };
        Self::with_program(program, current_version)
    }

    /// 创建使用指定可执行路径的传输器（供离线测试注入桩程序）
    pub fn with_program(program: impl Into<PathBuf>, current_version: &str) -> Self {
        let sanitized_version: String = current_version
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+'))
            .collect();
        let version = if sanitized_version.is_empty() {
            "unknown"
        } else {
            sanitized_version.as_str()
        };
        Self {
            program: program.into(),
            user_agent: format!("LumaClip/{version}"),
        }
    }
}

impl UpdateHttpTransport for CurlHttpTransport {
    fn fetch_hop(
        &mut self,
        request: &HttpHopRequest<'_>,
        output_path: &Path,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<HttpHopResponse, UpdateError> {
        let headers_path = output_path.with_extension("headers.tmp");
        let _header_guard = TempFileGuard::new(headers_path.clone());
        let _ = fs::remove_file(&headers_path);

        let options = request.options;
        let mut command = Command::new(&self.program);
        command
            .arg("-q")
            .arg("--silent")
            .arg("--show-error")
            .arg("--max-redirs")
            .arg("0")
            .arg("--proto")
            .arg("=https")
            .arg("--proto-redir")
            .arg("=https")
            .arg("--connect-timeout")
            .arg(CURL_CONNECT_TIMEOUT_SECS)
            .arg("--max-time")
            .arg(options.max_time_secs.to_string())
            .arg("--max-filesize")
            .arg(options.max_bytes.to_string())
            .arg("--user-agent")
            .arg(&self.user_agent);
        if let Some(accept) = options.accept {
            command.arg("--header").arg(format!("Accept: {accept}"));
        }
        if let Some(api_version) = options.api_version {
            command
                .arg("--header")
                .arg(format!("X-GitHub-Api-Version: {api_version}"));
        }
        command
            .arg("--dump-header")
            .arg(&headers_path)
            .arg("--output")
            .arg(output_path)
            .arg("--url")
            .arg(request.url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = command
            .spawn()
            .map_err(|_| UpdateError::new(options.failure_code))?;

        let mut last_reported = 0u64;
        let mut parsed_total = options.expected_total;
        let deadline = Instant::now() + Duration::from_secs(u64::from(options.max_time_secs) + 5);

        let status = loop {
            if let Ok(raw_headers) = fs::read_to_string(&headers_path) {
                if let Ok((_, _, Some(cl))) = parse_response_headers(&raw_headers) {
                    parsed_total = Some(cl);
                }
            }
            if let Ok(meta) = fs::metadata(output_path) {
                let len = meta.len();
                if len > options.max_bytes {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = fs::remove_file(output_path);
                    return Err(UpdateError::new(options.failure_code));
                }
                if len > last_reported {
                    last_reported = len;
                    on_progress(len, parsed_total);
                }
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|_| UpdateError::new(options.failure_code))?
            {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(output_path);
                return Err(UpdateError::new(options.failure_code));
            }
            thread::sleep(DOWNLOAD_POLL_INTERVAL);
        };

        if !status.success() {
            let _ = fs::remove_file(output_path);
            return Err(UpdateError::new(options.failure_code));
        }

        let raw_headers = fs::read_to_string(&headers_path)
            .map_err(|_| UpdateError::new(options.failure_code))?;
        let (status_code, location, content_length) = parse_response_headers(&raw_headers)
            .map_err(|_| UpdateError::new(options.failure_code))?;
        let body_len = fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
        if body_len > options.max_bytes {
            let _ = fs::remove_file(output_path);
            return Err(UpdateError::new(options.failure_code));
        }
        if (200..=299).contains(&status_code) && body_len > last_reported {
            on_progress(body_len, content_length.or(options.expected_total));
        }

        Ok(HttpHopResponse {
            status_code,
            location,
            content_length,
            body_len,
        })
    }
}

// ============================================================================
// 安装目标探测
// ============================================================================

/// 支持原地原子替换的平台安装形态
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallTarget {
    /// macOS `.app` 应用包（例如 `/Applications/LumaClip.app`）
    MacAppBundle {
        /// `.app` 包根目录
        app_path: PathBuf,
    },
    /// Linux 安装根目录（包含 `bin/lumaclip-native`）
    LinuxInstallDir {
        /// 安装根目录
        install_dir: PathBuf,
    },
    /// Windows 安装根目录（包含 `bin\lumaclip-native.exe`）
    WindowsInstallDir {
        /// 安装根目录
        install_dir: PathBuf,
    },
}

impl InstallTarget {
    /// 返回应被原子替换的目标路径
    pub fn target_path(&self) -> &Path {
        match self {
            Self::MacAppBundle { app_path } => app_path.as_path(),
            Self::LinuxInstallDir { install_dir } | Self::WindowsInstallDir { install_dir } => {
                install_dir.as_path()
            }
        }
    }
}

fn has_managed_marker_file(install_dir: &Path) -> bool {
    let marker = install_dir.join(MANAGED_MARKER_FILE);
    fs::symlink_metadata(&marker).is_ok_and(|meta| meta.file_type().is_file())
}

fn normalize_slash_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim_end_matches('/');
    if trimmed.is_empty() && replaced.starts_with('/') {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_unsafe_shared_install_root(os: &str, install_dir: &Path) -> bool {
    let raw = install_dir.to_string_lossy();
    let normalized = normalize_slash_path(&raw);
    match os {
        "linux" => {
            if matches!(
                normalized.as_str(),
                "" | "/"
                    | "/usr"
                    | "/usr/local"
                    | "/opt"
                    | "/bin"
                    | "/sbin"
                    | "/lib"
                    | "/lib64"
                    | "/etc"
                    | "/var"
                    | "/tmp"
                    | "/home"
                    | "/root"
                    | "/root/.local"
            ) {
                return true;
            }
            if let Some(rest) = normalized.strip_prefix("/home/") {
                let mut parts = rest.split('/');
                let first = parts.next().unwrap_or_default();
                let second = parts.next();
                let third = parts.next();
                if !first.is_empty()
                    && (second.is_none() || (second == Some(".local") && third.is_none()))
                {
                    return true;
                }
            }
            if let Some(home) = std::env::var_os("HOME") {
                let home_norm = normalize_slash_path(&home.to_string_lossy());
                if !home_norm.is_empty()
                    && (normalized == home_norm || normalized == format!("{home_norm}/.local"))
                {
                    return true;
                }
            }
            false
        }
        "windows" => {
            let lower = normalized.to_ascii_lowercase();
            let bytes = lower.as_bytes();
            // 盘符根目录（例如 `c:` 或 `c:/`）
            if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return true;
            }
            if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                let tail = &lower[2..];
                if matches!(
                    tail,
                    "" | "/"
                        | "/program files"
                        | "/program files (x86)"
                        | "/windows"
                        | "/users"
                        | "/programdata"
                ) {
                    return true;
                }
                if let Some(rest) = tail.strip_prefix("/users/") {
                    let segments: Vec<_> = rest.split('/').collect();
                    if matches!(
                        segments.as_slice(),
                        [_] | [_, ".local"]
                            | [_, "appdata"]
                            | [_, "appdata", "local"]
                            | [_, "appdata", "roaming"]
                    ) {
                        return true;
                    }
                }
            }
            for var in [
                "PROGRAMFILES",
                "PROGRAMFILES(X86)",
                "SystemRoot",
                "WINDIR",
                "USERPROFILE",
                "LOCALAPPDATA",
                "APPDATA",
            ] {
                if let Some(val) = std::env::var_os(var) {
                    let env_norm =
                        normalize_slash_path(&val.to_string_lossy()).to_ascii_lowercase();
                    if !env_norm.is_empty() && lower == env_norm {
                        return true;
                    }
                }
            }
            false
        }
        _ => true,
    }
}

/// 根据目标平台与当前可执行文件路径判定是否支持原地替换
///
/// macOS 上非 `.app` 启动（例如 `target/debug/lumaclip-native`）返回 `None`；
/// Linux 与 Windows 必须存在 `.lumaclip-managed` 常规文件且不得指向共享系统根目录
pub fn detect_install_target(os: &str, current_exe: &Path) -> Option<InstallTarget> {
    let normalized_os = os.trim().to_ascii_lowercase();
    match normalized_os.as_str() {
        "macos" | "darwin" => {
            if current_exe.file_name()?.to_str()? != "lumaclip-native" {
                return None;
            }
            let macos_dir = current_exe.parent()?;
            if macos_dir.file_name()?.to_str()? != "MacOS" {
                return None;
            }
            let contents_dir = macos_dir.parent()?;
            if contents_dir.file_name()?.to_str()? != "Contents" {
                return None;
            }
            let app_path = contents_dir.parent()?;
            let ext = app_path.extension()?.to_str()?;
            let stem = app_path.file_stem()?.to_str()?;
            if !ext.eq_ignore_ascii_case("app") || stem.is_empty() {
                return None;
            }
            Some(InstallTarget::MacAppBundle {
                app_path: app_path.to_path_buf(),
            })
        }
        "linux" => {
            if current_exe.file_name()?.to_str()? != "lumaclip-native" {
                return None;
            }
            let bin_dir = current_exe.parent()?;
            if bin_dir.file_name()?.to_str()? != "bin" {
                return None;
            }
            let install_dir = bin_dir.parent()?;
            if install_dir.as_os_str().is_empty()
                || is_unsafe_shared_install_root("linux", install_dir)
                || !has_managed_marker_file(install_dir)
            {
                return None;
            }
            Some(InstallTarget::LinuxInstallDir {
                install_dir: install_dir.to_path_buf(),
            })
        }
        "windows" => {
            let raw = current_exe.to_str()?;
            let normalized = raw.replace('\\', "/");
            let stripped = normalized.strip_suffix("/bin/lumaclip-native.exe")?;
            if stripped.is_empty() {
                return None;
            }
            let install_dir = if raw.contains('\\') {
                let len = stripped.len();
                PathBuf::from(&raw[..len])
            } else {
                PathBuf::from(stripped)
            };
            if is_unsafe_shared_install_root("windows", &install_dir)
                || !has_managed_marker_file(&install_dir)
            {
                return None;
            }
            Some(InstallTarget::WindowsInstallDir { install_dir })
        }
        _ => None,
    }
}

// ============================================================================
// 归档安全校验与解压（TAR.GZ 与 ZIP）
// ============================================================================

/// 校验归档中的相对路径不含绝对前缀、盘符、反斜杠或 `..` 遍历
fn validate_relative_archive_path(
    raw: &str,
    allow_backslash: bool,
) -> Result<Vec<String>, UpdateErrorCode> {
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(|ch| ch.is_control()) {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    if !allow_backslash && raw.contains('\\') {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let normalized = if allow_backslash {
        raw.replace('\\', "/")
    } else {
        raw.to_owned()
    };
    if is_windows_drive_prefix(&normalized) {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let mut parts = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        parts.push(segment.to_owned());
    }
    Ok(parts)
}

fn is_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_windows_reserved_device_name(segment: &str) -> bool {
    let trimmed = segment.trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn has_symlink_ancestor(parts: &[String], seen_symlinks: &HashSet<String>) -> bool {
    for len in 1..parts.len() {
        if seen_symlinks.contains(&parts[..len].join("/")) {
            return true;
        }
    }
    false
}

/// 校验符号链接或硬链接目标解析后不会逃逸归档根目录，也不会经由先前已出现的符号链接链式逃逸
fn validate_link_target(
    entry_parts: &[String],
    target: &str,
    is_hardlink: bool,
    seen_symlinks: &HashSet<String>,
) -> Result<(), UpdateErrorCode> {
    if target.is_empty()
        || target.contains('\0')
        || target.chars().any(|ch| ch.is_control())
        || target.starts_with('/')
        || target.starts_with('\\')
        || target.contains('\\')
        || is_windows_drive_prefix(target)
    {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let mut resolved: Vec<String> = if is_hardlink {
        Vec::new()
    } else {
        entry_parts[..entry_parts.len().saturating_sub(1)].to_vec()
    };
    for segment in target.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if resolved.pop().is_none() {
                return Err(UpdateErrorCode::ApplyFailed);
            }
        } else {
            resolved.push(segment.to_owned());
            if seen_symlinks.contains(&resolved.join("/")) {
                return Err(UpdateErrorCode::ApplyFailed);
            }
        }
    }
    Ok(())
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, UpdateErrorCode> {
    let trimmed = field
        .iter()
        .copied()
        .take_while(|&b| b != 0)
        .skip_while(|&b| b == b' ')
        .collect::<Vec<_>>();
    let end = trimmed
        .iter()
        .position(|&b| b == b' ')
        .unwrap_or(trimmed.len());
    let digits = &trimmed[..end];
    if digits.is_empty() {
        return Ok(0);
    }
    let mut value = 0u64;
    for &byte in digits {
        if !(b'0'..=b'7').contains(&byte) {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        value = value
            .checked_mul(8)
            .and_then(|acc| acc.checked_add(u64::from(byte - b'0')))
            .ok_or(UpdateErrorCode::ApplyFailed)?;
    }
    Ok(value)
}

fn verify_tar_header_checksum(block: &[u8; 512]) -> bool {
    let Ok(expected) = parse_tar_octal(&block[148..156]) else {
        return false;
    };
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(idx, &byte)| {
            if (148..156).contains(&idx) {
                u64::from(b' ')
            } else {
                u64::from(byte)
            }
        })
        .sum();
    sum == expected
}

fn tar_cstr(field: &[u8]) -> Result<String, UpdateErrorCode> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map(str::to_owned)
        .map_err(|_| UpdateErrorCode::ApplyFailed)
}

fn parse_pax_headers(data: &[u8]) -> Result<(Option<String>, Option<String>), UpdateErrorCode> {
    let mut path_override = None;
    let mut link_override = None;
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(space_rel) = data[pos..].iter().position(|&b| b == b' ') else {
            return Err(UpdateErrorCode::ApplyFailed);
        };
        let len_str = std::str::from_utf8(&data[pos..pos + space_rel])
            .map_err(|_| UpdateErrorCode::ApplyFailed)?;
        let record_len = len_str
            .parse::<usize>()
            .map_err(|_| UpdateErrorCode::ApplyFailed)?;
        if record_len == 0 || pos + record_len > data.len() || space_rel + 1 >= record_len {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let record = &data[pos + space_rel + 1..pos + record_len];
        let trimmed = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(eq_pos) = trimmed.iter().position(|&b| b == b'=') {
            let key = &trimmed[..eq_pos];
            let value = &trimmed[eq_pos + 1..];
            // SCHILY.xattr.* 等 macOS 扩展属性包含原始二进制字节，仅对 path/linkpath 要求 UTF-8
            if key == b"path" {
                let text = std::str::from_utf8(value).map_err(|_| UpdateErrorCode::ApplyFailed)?;
                path_override = Some(text.to_owned());
            } else if key == b"linkpath" {
                let text = std::str::from_utf8(value).map_err(|_| UpdateErrorCode::ApplyFailed)?;
                link_override = Some(text.to_owned());
            }
        }
        pos += record_len;
    }
    Ok((path_override, link_override))
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let read = reader.read(&mut buf[filled..])?;
        if read == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated tar",
            ));
        }
        filled += read;
    }
    Ok(true)
}

fn skip_padded(reader: &mut impl Read, size: u64) -> Result<(), UpdateErrorCode> {
    let padding = (512 - (size % 512)) % 512;
    let total = size
        .checked_add(padding)
        .ok_or(UpdateErrorCode::ApplyFailed)?;
    let mut remaining = total;
    let mut sink = [0u8; 8192];
    while remaining > 0 {
        let want = sink.len().min(remaining as usize);
        let read = reader
            .read(&mut sink[..want])
            .map_err(|_| UpdateErrorCode::ApplyFailed)?;
        if read == 0 {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        remaining -= read as u64;
    }
    Ok(())
}

fn read_padded_bytes(reader: &mut impl Read, size: u64) -> Result<Vec<u8>, UpdateErrorCode> {
    if size > MAX_TAR_METADATA_BYTES {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let mut data = vec![0u8; size as usize];
    reader
        .read_exact(&mut data)
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;
    let padding = (512 - (size % 512)) % 512;
    if padding > 0 {
        let mut pad = vec![0u8; padding as usize];
        reader
            .read_exact(&mut pad)
            .map_err(|_| UpdateErrorCode::ApplyFailed)?;
    }
    Ok(data)
}

/// 通过 `gzip -dc` 流式解析并校验 `.tar.gz` 归档中的全部条目
///
/// 独立于 BSD tar 与 GNU tar 的文本输出差异，严格拒绝：
/// 路径遍历（`..`）、绝对路径、设备节点/FIFO、逃逸根目录的符号/硬链接以及超大解压体积
pub fn validate_tar_gz_archive(archive_path: &Path) -> Result<Vec<String>, UpdateErrorCode> {
    let mut child = Command::new("gzip")
        .arg("-dc")
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;

    let result = (|| -> Result<Vec<String>, UpdateErrorCode> {
        let mut stdout = child.stdout.take().ok_or(UpdateErrorCode::ApplyFailed)?;
        let mut header = [0u8; 512];
        let mut entries = Vec::new();
        let mut seen_symlinks = HashSet::new();
        let mut seen_non_symlink_dirs = HashSet::new();
        let mut total_extracted = 0u64;
        let mut gnu_long_name: Option<String> = None;
        let mut gnu_long_link: Option<String> = None;
        let mut pax_path: Option<String> = None;
        let mut pax_link: Option<String> = None;
        let mut consecutive_zero_blocks = 0u8;
        let mut saw_eof_blocks = false;

        while read_exact_or_eof(&mut stdout, &mut header)
            .map_err(|_| UpdateErrorCode::ApplyFailed)?
        {
            if header.iter().all(|&b| b == 0) {
                consecutive_zero_blocks = consecutive_zero_blocks.saturating_add(1);
                if consecutive_zero_blocks >= 2 {
                    saw_eof_blocks = true;
                    break;
                }
                continue;
            }
            if consecutive_zero_blocks > 0 {
                // POSIX tar EOF 必须是连续两个全零块；单个零块后继续出现头块视为畸形归档
                return Err(UpdateErrorCode::ApplyFailed);
            }
            if !verify_tar_header_checksum(&header) {
                return Err(UpdateErrorCode::ApplyFailed);
            }
            let size = parse_tar_octal(&header[124..136])?;
            let typeflag = header[156];

            match typeflag {
                b'L' => {
                    let bytes = read_padded_bytes(&mut stdout, size)?;
                    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
                    gnu_long_name = Some(
                        std::str::from_utf8(trimmed)
                            .map_err(|_| UpdateErrorCode::ApplyFailed)?
                            .to_owned(),
                    );
                    continue;
                }
                b'K' => {
                    let bytes = read_padded_bytes(&mut stdout, size)?;
                    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
                    gnu_long_link = Some(
                        std::str::from_utf8(trimmed)
                            .map_err(|_| UpdateErrorCode::ApplyFailed)?
                            .to_owned(),
                    );
                    continue;
                }
                b'x' => {
                    let bytes = read_padded_bytes(&mut stdout, size)?;
                    let (p, l) = parse_pax_headers(&bytes)?;
                    if p.is_some() {
                        pax_path = p;
                    }
                    if l.is_some() {
                        pax_link = l;
                    }
                    continue;
                }
                b'g' => {
                    let _ = read_padded_bytes(&mut stdout, size)?;
                    continue;
                }
                _ => {}
            }

            let raw_name = if let Some(name) = pax_path.take().or_else(|| gnu_long_name.take()) {
                name
            } else {
                let name = tar_cstr(&header[0..100])?;
                let prefix = tar_cstr(&header[345..500])?;
                if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                }
            };
            let raw_link = if let Some(link) = pax_link.take().or_else(|| gnu_long_link.take()) {
                link
            } else {
                tar_cstr(&header[157..257])?
            };

            let parts = validate_relative_archive_path(&raw_name, false)?;
            if has_symlink_ancestor(&parts, &seen_symlinks) {
                return Err(UpdateErrorCode::ApplyFailed);
            }
            let joined = parts.join("/");
            match typeflag {
                b'0' | 0 => {
                    total_extracted = total_extracted
                        .checked_add(size)
                        .ok_or(UpdateErrorCode::ApplyFailed)?;
                    if total_extracted > MAX_EXTRACTED_BYTES {
                        return Err(UpdateErrorCode::ApplyFailed);
                    }
                    for len in 1..parts.len() {
                        seen_non_symlink_dirs.insert(parts[..len].join("/"));
                    }
                    skip_padded(&mut stdout, size)?;
                }
                b'5' => {
                    for len in 1..=parts.len() {
                        seen_non_symlink_dirs.insert(parts[..len].join("/"));
                    }
                    skip_padded(&mut stdout, size)?;
                }
                b'2' => {
                    if parts.is_empty() || seen_non_symlink_dirs.contains(&joined) {
                        return Err(UpdateErrorCode::ApplyFailed);
                    }
                    validate_link_target(&parts, &raw_link, false, &seen_symlinks)?;
                    seen_symlinks.insert(joined.clone());
                    for len in 1..parts.len() {
                        seen_non_symlink_dirs.insert(parts[..len].join("/"));
                    }
                    skip_padded(&mut stdout, size)?;
                }
                b'1' => {
                    validate_link_target(&parts, &raw_link, true, &seen_symlinks)?;
                    for len in 1..parts.len() {
                        seen_non_symlink_dirs.insert(parts[..len].join("/"));
                    }
                    skip_padded(&mut stdout, size)?;
                }
                _ => {
                    return Err(UpdateErrorCode::ApplyFailed);
                }
            }

            if !parts.is_empty() {
                entries.push(joined);
            }
        }

        if consecutive_zero_blocks == 1 && !saw_eof_blocks {
            return Err(UpdateErrorCode::ApplyFailed);
        }

        if saw_eof_blocks {
            // 消费剩余 EOF 填充块以确保 gzip 完整读到结尾并校验 CRC
            let mut drain = [0u8; 8192];
            while stdout
                .read(&mut drain)
                .map_err(|_| UpdateErrorCode::ApplyFailed)?
                != 0
            {}
        }

        let status = child.wait().map_err(|_| UpdateErrorCode::ApplyFailed)?;
        if !status.success() || entries.is_empty() {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        Ok(entries)
    })();

    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// 校验并安全解压 `.tar.gz` 归档到指定暂存目录
pub fn extract_tar_gz_safe(archive_path: &Path, extract_dir: &Path) -> Result<(), UpdateErrorCode> {
    validate_tar_gz_archive(archive_path)?;
    fs::create_dir_all(extract_dir).map_err(map_fs_error)?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(extract_dir)
        .arg("-o")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;
    if status.success() {
        Ok(())
    } else {
        Err(UpdateErrorCode::ApplyFailed)
    }
}

/// 纯 Rust 校验 `.zip` 中央目录，拒绝路径遍历、绝对路径、符号链接、加密条目与超大解压体积
pub fn validate_zip_archive(archive_path: &Path) -> Result<Vec<String>, UpdateErrorCode> {
    let mut file = File::open(archive_path).map_err(|_| UpdateErrorCode::ApplyFailed)?;
    let file_len = file
        .metadata()
        .map_err(|_| UpdateErrorCode::ApplyFailed)?
        .len();
    if file_len < 22 {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let tail_len = file_len.min(65_535 + 22) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;

    let eocd_offset = tail
        .windows(4)
        .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
        .ok_or(UpdateErrorCode::ApplyFailed)?;
    if eocd_offset + 22 > tail.len() {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let eocd = &tail[eocd_offset..];
    let comment_len = read_u16_le(eocd, 20)? as usize;
    if eocd_offset + 22 + comment_len != tail.len() {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let disk_num = read_u16_le(eocd, 4)?;
    let cd_disk = read_u16_le(eocd, 6)?;
    let total_entries = read_u16_le(eocd, 10)? as usize;
    let cd_size = u64::from(read_u32_le(eocd, 12)?);
    let cd_offset = u64::from(read_u32_le(eocd, 16)?);
    if disk_num != 0 || cd_disk != 0 || total_entries == 0 {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let eocd_file_offset = file_len - (tail.len() - eocd_offset) as u64;
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > eocd_file_offset)
        || cd_size > MAX_ZIP_CENTRAL_DIR_BYTES
    {
        return Err(UpdateErrorCode::ApplyFailed);
    }

    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|_| UpdateErrorCode::ApplyFailed)?;

    let mut pos = 0usize;
    let mut total_uncompressed = 0u64;
    let mut entries = Vec::with_capacity(total_entries);
    let mut seen_entries = HashSet::with_capacity(total_entries);
    for _ in 0..total_entries {
        if pos + 46 > cd.len() || &cd[pos..pos + 4] != b"PK\x01\x02" {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let version_made_by = read_u16_le(&cd[pos..], 4)?;
        let flags = read_u16_le(&cd[pos..], 8)?;
        if flags & 1 != 0 {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let uncompressed_size = u64::from(read_u32_le(&cd[pos..], 24)?);
        let name_len = read_u16_le(&cd[pos..], 28)? as usize;
        let extra_len = read_u16_le(&cd[pos..], 30)? as usize;
        let comment_len = read_u16_le(&cd[pos..], 32)? as usize;
        let external_attr = read_u32_le(&cd[pos..], 38)?;

        // 拒绝 Unix (3)、macOS (19) 或任意非零特殊文件模式位（符号链接、FIFO、设备、socket）
        let creator_os = version_made_by >> 8;
        let unix_file_type = (external_attr >> 16) & 0o170000;
        if unix_file_type != 0 && unix_file_type != 0o100000 && unix_file_type != 0o040000 {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        if matches!(creator_os, 3 | 19) && unix_file_type == 0o120000 {
            return Err(UpdateErrorCode::ApplyFailed);
        }

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let next_pos = name_end + extra_len + comment_len;
        if next_pos > cd.len() {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let name = std::str::from_utf8(&cd[name_start..name_end])
            .map_err(|_| UpdateErrorCode::ApplyFailed)?;
        // 拒绝 NTFS 备用数据流（ADS）与盘符冒号
        if name.contains(':') {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let parts = validate_relative_archive_path(name, true)?;
        if parts
            .iter()
            .any(|segment| is_windows_reserved_device_name(segment))
        {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        total_uncompressed = total_uncompressed
            .checked_add(uncompressed_size)
            .ok_or(UpdateErrorCode::ApplyFailed)?;
        if total_uncompressed > MAX_EXTRACTED_BYTES {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        if !parts.is_empty() {
            let joined = parts.join("/");
            let dedup_key = joined.to_ascii_lowercase();
            if !seen_entries.insert(dedup_key) {
                return Err(UpdateErrorCode::ApplyFailed);
            }
            entries.push(joined);
        }
        pos = next_pos;
    }

    Ok(entries)
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, UpdateErrorCode> {
    let slice = buf
        .get(offset..offset + 2)
        .ok_or(UpdateErrorCode::ApplyFailed)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, UpdateErrorCode> {
    let slice = buf
        .get(offset..offset + 4)
        .ok_or(UpdateErrorCode::ApplyFailed)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

// ============================================================================
// 解压内容校验、原子替换脚本生成与启动
// ============================================================================

/// 替换完成后的重启模式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelaunchMode {
    /// macOS 通过 `open -n <LumaClip.app>` 重启
    MacOsOpen,
    /// Linux 通过 `nohup <install_dir>/bin/lumaclip-native` 重启
    LinuxExec,
    /// Windows 通过 `Start-Process <install_dir>\bin\lumaclip-native.exe` 重启
    WindowsExec,
    /// 不执行重启（仅用于离线冒烟测试）
    None,
}

impl RelaunchMode {
    /// 按安装目标选择生产重启模式
    pub fn for_target(target: &InstallTarget) -> Self {
        match target {
            InstallTarget::MacAppBundle { .. } => Self::MacOsOpen,
            InstallTarget::LinuxInstallDir { .. } => Self::LinuxExec,
            InstallTarget::WindowsInstallDir { .. } => Self::WindowsExec,
        }
    }

    fn as_unix_arg(self) -> &'static str {
        match self {
            Self::MacOsOpen => "macos-open",
            Self::LinuxExec => "linux-exec",
            Self::None | Self::WindowsExec => "none",
        }
    }
}

/// 替换脚本执行方式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperExecutionMode {
    /// 生产模式：脱离主进程启动后立即返回，由主进程优雅退出
    Detached,
    /// 测试模式：等待脚本完成并返回退出码
    WaitForExit,
}

/// Windows PowerShell 脱离式更新脚本配置
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsUpdaterConfig {
    /// 需要等待退出的旧主进程 PID（必须大于 0）
    pub old_pid: u32,
    /// 目标安装目录（如 `C:\Users\alice\AppData\Local\LumaClip`）
    pub target_dir: String,
    /// 已校验的 `.zip` 归档路径
    pub archive_path: String,
    /// 同文件系统暂存目录
    pub staging_dir: String,
    /// 替换完成后需清理的私有下载目录（为空时仅清理 `archive_path`）
    pub cleanup_dir: String,
    /// 是否在替换成功后自动启动新版可执行文件
    pub relaunch: bool,
}

/// 校验进入 Windows PowerShell 脚本的路径不包含危险字符、控制字符或相对遍历
fn validate_windows_script_path(path: &str) -> Result<(), UpdateErrorCode> {
    if path.is_empty()
        || path.chars().any(|ch| ch.is_control())
        || path.chars().any(|ch| {
            matches!(
                ch,
                '"' | ';'
                    | '`'
                    | '$'
                    | '|'
                    | '<'
                    | '>'
                    | '&'
                    | '*'
                    | '?'
                    | '\u{2018}'
                    | '\u{2019}'
                    | '\u{201A}'
                    | '\u{201B}'
            )
        })
    {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    if !is_windows_drive_prefix(path) {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let bytes = path.as_bytes();
    if bytes.len() < 3 || (bytes[2] != b'\\' && bytes[2] != b'/') {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    for segment in path[3..].split(['\\', '/']) {
        if segment == ".." {
            return Err(UpdateErrorCode::ApplyFailed);
        }
    }
    Ok(())
}

fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// 生成安全的 Windows PowerShell 原地原子替换、失败回滚与自动重启脚本
pub fn generate_windows_updater_script(
    config: &WindowsUpdaterConfig,
) -> Result<String, UpdateErrorCode> {
    if config.old_pid == 0 {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    validate_windows_script_path(&config.target_dir)?;
    validate_windows_script_path(&config.archive_path)?;
    validate_windows_script_path(&config.staging_dir)?;
    if !config.cleanup_dir.is_empty() {
        validate_windows_script_path(&config.cleanup_dir)?;
    }

    let relaunch_block = if config.relaunch {
        "    Start-Process -FilePath $RelaunchExe | Out-Null\n"
    } else {
        ""
    };
    let cleanup_dir_literal = ps_single_quote(&config.cleanup_dir);

    Ok(format!(
        r#"$ErrorActionPreference = 'Stop'
$OldPid = {old_pid}
$TargetDir = {target_dir}
$ArchivePath = {archive_path}
$StagingDir = {staging_dir}
$CleanupDir = {cleanup_dir}
$ExtractDir = Join-Path $StagingDir 'extracted'
$BackupDir = Join-Path $StagingDir 'backup'
$RelaunchExe = Join-Path $TargetDir 'bin\lumaclip-native.exe'
$PreserveBackup = $false

function Remove-TempArtifacts {{
    if (Test-Path -LiteralPath $ArchivePath) {{
        Remove-Item -LiteralPath $ArchivePath -Force -ErrorAction SilentlyContinue
    }}
    if (-not [string]::IsNullOrEmpty($CleanupDir) -and (Test-Path -LiteralPath $CleanupDir)) {{
        Remove-Item -LiteralPath $CleanupDir -Recurse -Force -ErrorAction SilentlyContinue
    }}
    if (-not $PreserveBackup -and (Test-Path -LiteralPath $StagingDir)) {{
        Remove-Item -LiteralPath $StagingDir -Recurse -Force -ErrorAction SilentlyContinue
    }}
}}

function Move-WithRetry {{
    param([string]$Source, [string]$Destination)
    for ($attempt = 0; $attempt -lt 5; $attempt++) {{
        try {{
            Move-Item -LiteralPath $Source -Destination $Destination -Force
            return
        }} catch {{
            if ($attempt -eq 4) {{ throw }}
            Start-Sleep -Milliseconds 200
        }}
    }}
}}

try {{
    for ($i = 0; $i -lt 300; $i++) {{
        if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) {{
            break
        }}
        Start-Sleep -Milliseconds 100
    }}
    if (Get-Process -Id $OldPid -ErrorAction SilentlyContinue) {{
        throw 'Old process did not exit in time'
    }}
    if (-not (Test-Path -LiteralPath $TargetDir)) {{
        throw 'Target directory missing'
    }}
    $MarkerSrc = Join-Path $TargetDir '.lumaclip-managed'
    if (-not (Test-Path -LiteralPath $MarkerSrc -PathType Leaf)) {{
        throw 'Managed marker missing'
    }}
    $MarkerItem = Get-Item -LiteralPath $MarkerSrc -Force
    if (($MarkerItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {{
        throw 'Managed marker must not be a symlink'
    }}
    New-Item -ItemType Directory -Force -Path $ExtractDir | Out-Null
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $ExtractDir -Force
    $CandidateExe = Join-Path $ExtractDir 'bin\lumaclip-native.exe'
    if (-not (Test-Path -LiteralPath $CandidateExe)) {{
        throw 'Expected executable missing in update archive'
    }}
    $MarkerDst = Join-Path $ExtractDir '.lumaclip-managed'
    Copy-Item -LiteralPath $MarkerSrc -Destination $MarkerDst -Force

    Move-WithRetry -Source $TargetDir -Destination $BackupDir
    try {{
        Move-WithRetry -Source $ExtractDir -Destination $TargetDir
        if (-not (Test-Path -LiteralPath $RelaunchExe)) {{
            throw 'Expected executable missing after swap'
        }}
    }} catch {{
        $RollbackSucceeded = $false
        if (Test-Path -LiteralPath $TargetDir) {{
            Remove-Item -LiteralPath $TargetDir -Recurse -Force -ErrorAction SilentlyContinue
        }}
        if ((Test-Path -LiteralPath $BackupDir) -and -not (Test-Path -LiteralPath $TargetDir)) {{
            try {{
                Move-Item -LiteralPath $BackupDir -Destination $TargetDir -Force -ErrorAction Stop
                $RollbackSucceeded = Test-Path -LiteralPath $TargetDir
            }} catch {{
                $RollbackSucceeded = $false
            }}
        }}
        if (-not $RollbackSucceeded) {{
            $PreserveBackup = $true
        }}
        throw
    }}
{relaunch_block}}} finally {{
    Remove-TempArtifacts
}}
"#,
        old_pid = config.old_pid,
        target_dir = ps_single_quote(&config.target_dir),
        archive_path = ps_single_quote(&config.archive_path),
        staging_dir = ps_single_quote(&config.staging_dir),
        cleanup_dir = cleanup_dir_literal,
        relaunch_block = relaunch_block,
    ))
}

/// 生成 POSIX `/bin/sh` 脱离式原子替换、回滚与自动重启脚本（全部路径经位置参数传入，零拼接注入）
pub fn unix_updater_script() -> &'static str {
    r#"#!/bin/sh
set -u

old_pid="$1"
target_path="$2"
new_path="$3"
backup_path="$4"
staging_dir="$5"
archive_path="$6"
cleanup_dir="$7"
relaunch_mode="$8"
relaunch_target="$9"

preserve_staging=0

cleanup() {
  if [ -n "$archive_path" ]; then
    rm -f "$archive_path"
  fi
  if [ -n "$cleanup_dir" ]; then
    rm -rf "$cleanup_dir"
  fi
  if [ "$preserve_staging" -eq 0 ] && [ -n "$staging_dir" ]; then
    rm -rf "$staging_dir"
  fi
}

i=0
while kill -0 "$old_pid" 2>/dev/null; do
  i=$((i + 1))
  if [ "$i" -ge 300 ]; then
    cleanup
    exit 1
  fi
  sleep 0.1
done

if [ ! -e "$new_path" ] || [ ! -e "$target_path" ]; then
  cleanup
  exit 1
fi

if ! mv "$target_path" "$backup_path"; then
  cleanup
  exit 1
fi

if ! mv "$new_path" "$target_path"; then
  if ! mv "$backup_path" "$target_path" 2>/dev/null; then
    preserve_staging=1
  fi
  cleanup
  exit 1
fi

if [ -n "$relaunch_target" ] && [ ! -e "$relaunch_target" ]; then
  rm -rf "$target_path" 2>/dev/null || true
  if ! mv "$backup_path" "$target_path" 2>/dev/null; then
    preserve_staging=1
  fi
  cleanup
  exit 1
fi

case "$relaunch_mode" in
  macos-open)
    open -n "$relaunch_target" >/dev/null 2>&1 &
    ;;
  linux-exec)
    nohup "$relaunch_target" >/dev/null 2>&1 &
    ;;
  none)
    ;;
esac

cleanup
exit 0
"#
}

fn verify_regular_file_within(
    root: &Path,
    path: &Path,
    require_exec: bool,
) -> Result<(), UpdateErrorCode> {
    let meta = fs::symlink_metadata(path).map_err(|_| UpdateErrorCode::ApplyFailed)?;
    if !meta.file_type().is_file() {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    let canonical_root = fs::canonicalize(root).map_err(|_| UpdateErrorCode::ApplyFailed)?;
    let canonical_path = fs::canonicalize(path).map_err(|_| UpdateErrorCode::ApplyFailed)?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(UpdateErrorCode::ApplyFailed);
    }
    #[cfg(unix)]
    if require_exec {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(UpdateErrorCode::ApplyFailed);
        }
    }
    #[cfg(not(unix))]
    let _ = require_exec;
    Ok(())
}

fn verify_extracted_unix_target(
    target: &InstallTarget,
    extract_dir: &Path,
) -> Result<(PathBuf, PathBuf), UpdateErrorCode> {
    match target {
        InstallTarget::MacAppBundle { app_path } => {
            let candidate_app = extract_dir.join("LumaClip.app");
            let meta =
                fs::symlink_metadata(&candidate_app).map_err(|_| UpdateErrorCode::ApplyFailed)?;
            if !meta.file_type().is_dir() {
                return Err(UpdateErrorCode::ApplyFailed);
            }
            verify_regular_file_within(
                &candidate_app,
                &candidate_app.join("Contents/MacOS/lumaclip-native"),
                true,
            )?;
            verify_regular_file_within(
                &candidate_app,
                &candidate_app.join("Contents/MacOS/lumaclip-macos-pasteboard-helper"),
                true,
            )?;
            verify_regular_file_within(
                &candidate_app,
                &candidate_app.join("Contents/Info.plist"),
                false,
            )?;
            Ok((candidate_app, app_path.clone()))
        }
        InstallTarget::LinuxInstallDir { install_dir } => {
            let candidate_exe = extract_dir.join("bin/lumaclip-native");
            verify_regular_file_within(extract_dir, &candidate_exe, true)?;
            Ok((
                extract_dir.to_path_buf(),
                install_dir.join("bin/lumaclip-native"),
            ))
        }
        InstallTarget::WindowsInstallDir { .. } => Err(UpdateErrorCode::ApplyFailed),
    }
}

// ============================================================================
// 私有临时目录与清理守卫
// ============================================================================

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct TempDirGuard {
    path: Option<PathBuf>,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn next_unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

fn create_private_dir(parent: &Path, prefix: &str) -> Result<PathBuf, UpdateErrorCode> {
    let dir = parent.join(format!("{prefix}{}", next_unique_suffix()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(map_fs_error)?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(&dir).map_err(map_fs_error)?;
    }
    Ok(dir)
}

fn map_fs_error(error: io::Error) -> UpdateErrorCode {
    match error.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            UpdateErrorCode::PermissionDenied
        }
        _ => UpdateErrorCode::ApplyFailed,
    }
}

fn is_private_download_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(DOWNLOAD_DIR_PREFIX))
}

// ============================================================================
// 真实 GitHubReleasesUpdatePort 实现
// ============================================================================

/// 面向 `kevinjoy89/LumaClip` GitHub Releases 的真实 `UpdatePort` 适配器
pub struct GitHubReleasesUpdatePort {
    install_target: Option<InstallTarget>,
    transport: Box<dyn UpdateHttpTransport>,
    temp_dir: PathBuf,
    relaunch_mode: RelaunchMode,
    helper_execution: HelperExecutionMode,
    wait_pid_override: Option<u32>,
}

impl GitHubReleasesUpdatePort {
    /// 根据当前可执行文件路径与系统 `curl` 构建生产更新适配器
    pub fn for_current_exe(current_version: &str) -> Self {
        let install_target = std::env::current_exe()
            .ok()
            .and_then(|exe| detect_install_target(std::env::consts::OS, &exe));
        let relaunch_mode = install_target
            .as_ref()
            .map(RelaunchMode::for_target)
            .unwrap_or(RelaunchMode::None);
        Self {
            install_target,
            transport: Box::new(CurlHttpTransport::system(current_version)),
            temp_dir: std::env::temp_dir(),
            relaunch_mode,
            helper_execution: HelperExecutionMode::Detached,
            wait_pid_override: None,
        }
    }

    /// 构造可注入传输层、安装目标与执行模式的适配器（供离线端到端冒烟测试使用）
    pub fn with_options(
        install_target: Option<InstallTarget>,
        transport: Box<dyn UpdateHttpTransport>,
        temp_dir: PathBuf,
        relaunch_mode: RelaunchMode,
        helper_execution: HelperExecutionMode,
        wait_pid_override: Option<u32>,
    ) -> Self {
        Self {
            install_target,
            transport,
            temp_dir,
            relaunch_mode,
            helper_execution,
            wait_pid_override,
        }
    }

    fn effective_wait_pid(&self) -> u32 {
        self.wait_pid_override.unwrap_or_else(std::process::id)
    }

    fn cleanup_download_dir(archive_path: &Path) {
        let _ = fs::remove_file(archive_path);
        if let Some(parent) = archive_path.parent() {
            if is_private_download_dir(parent) {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }

    fn apply_unix(
        &self,
        target: &InstallTarget,
        downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateErrorCode> {
        let target_path = target.target_path();
        if !target_path.exists() {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let target_parent = target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(UpdateErrorCode::ApplyFailed)?;
        // 在 target 同父目录（同文件系统）创建私有暂存目录，同时验证写权限
        let staging_dir = create_private_dir(target_parent, STAGING_DIR_PREFIX)?;
        let mut staging_guard = TempDirGuard::new(staging_dir.clone());
        let extract_dir = staging_dir.join("extracted");

        extract_tar_gz_safe(&downloaded.archive_path, &extract_dir)?;
        let (candidate_path, relaunch_target) = verify_extracted_unix_target(target, &extract_dir)?;

        if let InstallTarget::LinuxInstallDir { install_dir } = target {
            // 保留现有 .lumaclip-managed 标记，确保卸载脚本仍可识别该托管安装
            let marker_src = install_dir.join(MANAGED_MARKER_FILE);
            let marker_src_meta =
                fs::symlink_metadata(&marker_src).map_err(|_| UpdateErrorCode::ApplyFailed)?;
            if !marker_src_meta.file_type().is_file() {
                return Err(UpdateErrorCode::ApplyFailed);
            }
            let marker_dst = candidate_path.join(MANAGED_MARKER_FILE);
            if let Ok(dst_meta) = fs::symlink_metadata(&marker_dst) {
                if !dst_meta.file_type().is_file() {
                    return Err(UpdateErrorCode::ApplyFailed);
                }
                fs::remove_file(&marker_dst).map_err(map_fs_error)?;
            }
            fs::copy(&marker_src, &marker_dst).map_err(map_fs_error)?;
        }

        let backup_path = staging_dir.join("backup");
        let script_path = staging_dir.join("apply-update.sh");
        {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o700);
            }
            let mut file = options.open(&script_path).map_err(map_fs_error)?;
            file.write_all(unix_updater_script().as_bytes())
                .map_err(map_fs_error)?;
            file.flush().map_err(map_fs_error)?;
        }

        let wait_pid = self.effective_wait_pid();
        if wait_pid == 0 {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let cleanup_dir = downloaded
            .archive_path
            .parent()
            .filter(|p| is_private_download_dir(p))
            .map(Path::to_path_buf)
            .unwrap_or_default();

        let mut command = Command::new("/bin/sh");
        command
            .arg(&script_path)
            .arg(wait_pid.to_string())
            .arg(target_path)
            .arg(&candidate_path)
            .arg(&backup_path)
            .arg(&staging_dir)
            .arg(&downloaded.archive_path)
            .arg(&cleanup_dir)
            .arg(self.relaunch_mode.as_unix_arg())
            .arg(&relaunch_target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match self.helper_execution {
            HelperExecutionMode::Detached => {
                let mut detached = Command::new("/bin/sh");
                detached
                    .arg("-c")
                    .arg(r#"trap "" HUP; exec /bin/sh "$@""#)
                    .arg("lumaclip-update-launcher")
                    .arg(&script_path)
                    .arg(wait_pid.to_string())
                    .arg(target_path)
                    .arg(&candidate_path)
                    .arg(&backup_path)
                    .arg(&staging_dir)
                    .arg(&downloaded.archive_path)
                    .arg(&cleanup_dir)
                    .arg(self.relaunch_mode.as_unix_arg())
                    .arg(&relaunch_target)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    detached.process_group(0);
                }
                detached.spawn().map_err(|_| UpdateErrorCode::ApplyFailed)?;
                staging_guard.disarm();
                Ok(())
            }
            HelperExecutionMode::WaitForExit => {
                let status = command.status().map_err(|_| UpdateErrorCode::ApplyFailed)?;
                staging_guard.disarm();
                if status.success() {
                    Ok(())
                } else {
                    Err(UpdateErrorCode::ApplyFailed)
                }
            }
        }
    }

    fn apply_windows(
        &self,
        target: &InstallTarget,
        downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateErrorCode> {
        let entries = validate_zip_archive(&downloaded.archive_path)?;
        if !entries
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case("bin/lumaclip-native.exe"))
        {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let target_path = target.target_path();
        if !target_path.exists() || !has_managed_marker_file(target_path) {
            return Err(UpdateErrorCode::ApplyFailed);
        }
        let target_parent = target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or(UpdateErrorCode::ApplyFailed)?;
        let staging_dir = create_private_dir(target_parent, STAGING_DIR_PREFIX)?;
        let mut staging_guard = TempDirGuard::new(staging_dir.clone());
        let cleanup_dir = downloaded
            .archive_path
            .parent()
            .filter(|p| is_private_download_dir(p))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let script = generate_windows_updater_script(&WindowsUpdaterConfig {
            old_pid: self.effective_wait_pid(),
            target_dir: target_path.to_string_lossy().into_owned(),
            archive_path: downloaded.archive_path.to_string_lossy().into_owned(),
            staging_dir: staging_dir.to_string_lossy().into_owned(),
            cleanup_dir,
            relaunch: self.relaunch_mode == RelaunchMode::WindowsExec,
        })?;
        let script_path = staging_dir.join("apply-update.ps1");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&script_path)
            .map_err(map_fs_error)?;
        file.write_all(script.as_bytes()).map_err(map_fs_error)?;
        file.flush().map_err(map_fs_error)?;

        let mut command = Command::new("powershell.exe");
        command
            .arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-WindowStyle")
            .arg("Hidden")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&script_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match self.helper_execution {
            HelperExecutionMode::Detached => {
                command.spawn().map_err(|_| UpdateErrorCode::ApplyFailed)?;
                staging_guard.disarm();
                Ok(())
            }
            HelperExecutionMode::WaitForExit => {
                let status = command.status().map_err(|_| UpdateErrorCode::ApplyFailed)?;
                staging_guard.disarm();
                if status.success() {
                    Ok(())
                } else {
                    Err(UpdateErrorCode::ApplyFailed)
                }
            }
        }
    }
}

/// 校验资产文件名安全无路径分隔符或遍历片段
fn validate_download_asset_filename(name: &str) -> Result<&str, UpdateErrorCode> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None)
            if !name.contains('/') && !name.contains('\\') && name != "." && name != ".." =>
        {
            Ok(name)
        }
        _ => Err(UpdateErrorCode::InvalidResponse),
    }
}

impl UpdatePort for GitHubReleasesUpdatePort {
    fn supports_in_place_update(&self) -> bool {
        self.install_target.is_some()
    }

    fn fetch_latest_release(
        &mut self,
        request: &UpdateCheckRequest,
    ) -> Result<ReleaseCheckResponse, UpdateError> {
        validate_update_url(&request.endpoint).map_err(UpdateError::new)?;
        let work_dir =
            create_private_dir(&self.temp_dir, DOWNLOAD_DIR_PREFIX).map_err(UpdateError::new)?;
        let _dir_guard = TempDirGuard::new(work_dir.clone());
        let json_path = work_dir.join("release.json");
        let mut ignore_progress = |_done: u64, _total: Option<u64>| {};

        fetch_with_redirects(
            self.transport.as_mut(),
            &RedirectRequest {
                initial_url: &request.endpoint,
                options: HttpRequestOptions {
                    accept: Some("application/vnd.github+json"),
                    api_version: Some("2022-11-28"),
                    max_bytes: MAX_RELEASE_JSON_BYTES,
                    max_time_secs: API_MAX_TIME_SECS,
                    expected_total: None,
                    failure_code: UpdateErrorCode::NetworkFailed,
                },
            },
            &json_path,
            &mut ignore_progress,
        )?;

        let json_text = fs::read_to_string(&json_path)
            .map_err(|_| UpdateError::new(UpdateErrorCode::InvalidResponse))?;
        parse_github_release_json(&json_text).map_err(UpdateError::new)
    }

    fn download_release(
        &mut self,
        release: &UpdateReleaseInfo,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<DownloadedUpdate, UpdateError> {
        let asset_name =
            validate_download_asset_filename(&release.asset.name).map_err(UpdateError::new)?;
        let work_dir =
            create_private_dir(&self.temp_dir, DOWNLOAD_DIR_PREFIX).map_err(UpdateError::new)?;
        let mut dir_guard = TempDirGuard::new(work_dir.clone());

        let checksum_path = work_dir.join("release.sha256");
        let mut ignore_progress = |_done: u64, _total: Option<u64>| {};
        fetch_with_redirects(
            self.transport.as_mut(),
            &RedirectRequest {
                initial_url: &release.checksum_asset.download_url,
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: MAX_CHECKSUM_BYTES,
                    max_time_secs: API_MAX_TIME_SECS,
                    expected_total: release.checksum_asset.size_bytes,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &checksum_path,
            &mut ignore_progress,
        )?;
        let checksum_text = fs::read_to_string(&checksum_path)
            .map_err(|_| UpdateError::new(UpdateErrorCode::DownloadFailed))?;
        let _ = fs::remove_file(&checksum_path);

        let archive_path = work_dir.join(asset_name);
        fetch_with_redirects(
            self.transport.as_mut(),
            &RedirectRequest {
                initial_url: &release.asset.download_url,
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: MAX_UPDATE_ARCHIVE_BYTES,
                    max_time_secs: DOWNLOAD_MAX_TIME_SECS,
                    expected_total: release.asset.size_bytes,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &archive_path,
            on_progress,
        )?;

        dir_guard.disarm();
        Ok(DownloadedUpdate {
            archive_path,
            checksum_text,
        })
    }

    fn compute_sha256(&mut self, archive_path: &Path) -> Result<String, UpdateError> {
        sha256_file_hex(archive_path)
    }

    fn cleanup_download(&mut self, downloaded: &DownloadedUpdate) {
        Self::cleanup_download_dir(&downloaded.archive_path);
    }

    fn apply_and_relaunch(
        &mut self,
        release: &UpdateReleaseInfo,
        downloaded: &DownloadedUpdate,
    ) -> Result<(), UpdateError> {
        let Some(target) = self.install_target.as_ref() else {
            return Err(UpdateError::with_release_url(
                UpdateErrorCode::UnsupportedInstall,
                &release.release_url,
            ));
        };
        let result = match target {
            InstallTarget::MacAppBundle { .. } | InstallTarget::LinuxInstallDir { .. } => {
                self.apply_unix(target, downloaded)
            }
            InstallTarget::WindowsInstallDir { .. } => self.apply_windows(target, downloaded),
        };
        result.map_err(UpdateError::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::{
        expected_checksum_asset_name, expected_update_asset_name, UpdateService, UpdateState,
        UPDATE_LATEST_RELEASE_ENDPOINT, UPDATE_REPO,
    };
    use std::collections::{HashMap, VecDeque};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "lumaclip-update-platform-test-{label}-{}",
                next_unique_suffix()
            ));
            fs::create_dir_all(&path).expect("create test dir");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                if let Ok(meta) = fs::metadata(&self.path) {
                    if meta.permissions().mode() & 0o200 == 0 {
                        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
                    }
                }
                // 恢复内部可能被测试设为只读的子目录权限
                if let Ok(entries) = fs::read_dir(&self.path) {
                    for entry in entries.flatten() {
                        if let Ok(meta) = entry.metadata() {
                            if meta.is_dir() && meta.permissions().mode() & 0o200 == 0 {
                                let _ = fs::set_permissions(
                                    entry.path(),
                                    fs::Permissions::from_mode(0o755),
                                );
                            }
                        }
                    }
                }
            }
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(unix)]
    fn exited_pid() -> u32 {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn dummy exited process");
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    #[cfg(unix)]
    fn write_exec_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, content).expect("write file");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    }

    #[cfg(unix)]
    fn create_tar_gz(source_dir: &Path, entry: &str, archive_path: &Path) {
        let status = Command::new("tar")
            .arg("-C")
            .arg(source_dir)
            .arg("-czf")
            .arg(archive_path)
            .arg(entry)
            .status()
            .expect("run tar");
        assert!(status.success(), "tar failed");
    }

    #[cfg(unix)]
    fn build_fake_macos_app(root: &Path, version_marker: &str) -> PathBuf {
        let app = root.join("LumaClip.app");
        write_exec_file(
            &app.join("Contents/MacOS/lumaclip-native"),
            &format!("#!/bin/sh\necho {version_marker}\n"),
        );
        write_exec_file(
            &app.join("Contents/MacOS/lumaclip-macos-pasteboard-helper"),
            &format!("#!/bin/sh\necho helper-{version_marker}\n"),
        );
        fs::create_dir_all(app.join("Contents/Resources")).expect("create Resources");
        fs::write(
            app.join("Contents/Info.plist"),
            format!("<plist>{version_marker}</plist>\n"),
        )
        .expect("write Info.plist");
        app
    }

    #[cfg(unix)]
    fn build_fake_linux_install(root: &Path, version_marker: &str) -> PathBuf {
        fs::create_dir_all(root).expect("create linux install");
        write_exec_file(
            &root.join("bin/lumaclip-native"),
            &format!("#!/bin/sh\necho {version_marker}\n"),
        );
        fs::write(root.join("LICENSE"), format!("MIT {version_marker}\n")).expect("write LICENSE");
        fs::write(
            root.join(".lumaclip-managed"),
            format!("managed-marker-{version_marker}\n"),
        )
        .expect("write managed marker");
        root.to_path_buf()
    }

    /// 构造一个未压缩的最小有效 ZIP 文件（可自定义 creator OS、external attrs 与 EOCD 尾字节）
    fn build_stored_zip_custom(
        entries: &[(&str, &[u8], u16, u32)],
        trailing_bytes: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, version_made_by, ext_attr) in entries {
            let offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method (store)
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (unchecked by directory validator)
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&version_made_by.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
            cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(trailing_bytes);
        out
    }

    /// 构造一个未压缩的最小有效 ZIP 文件（用于纯 Rust ZIP 中央目录校验测试）
    fn build_stored_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mapped: Vec<_> = entries
            .iter()
            .map(|&(name, data, is_symlink)| {
                let version_made_by: u16 = if is_symlink { (3u16 << 8) | 20 } else { 20 };
                let ext_attr: u32 = if is_symlink { 0o120777u32 << 16 } else { 0 };
                (name, data, version_made_by, ext_attr)
            })
            .collect();
        build_stored_zip_custom(&mapped, &[])
    }

    /// 构造包含单条 USTAR 头的 512 字节 tar 块
    #[cfg(unix)]
    fn build_tar_header(name: &str, typeflag: u8, size: u64, linkname: &str) -> [u8; 512] {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000755\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_field = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_field.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = typeflag;
        header[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u64 = header.iter().map(|&b| u64::from(b)).sum();
        let sum_field = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(sum_field.as_bytes());
        header
    }

    #[cfg(unix)]
    fn gzip_bytes(raw: &[u8], out_path: &Path) {
        let mut child = Command::new("gzip")
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(
                File::create(out_path).expect("create gzip file"),
            ))
            .spawn()
            .expect("spawn gzip");
        child
            .stdin
            .as_mut()
            .expect("gzip stdin")
            .write_all(raw)
            .expect("write gzip stdin");
        assert!(child.wait().expect("wait gzip").success());
    }

    struct StubHop {
        status_code: u16,
        location: Option<String>,
        body: Vec<u8>,
        chunks: Option<Vec<usize>>,
    }

    struct FakeTransport {
        responses: HashMap<String, VecDeque<StubHop>>,
        requested_urls: Vec<String>,
    }

    impl FakeTransport {
        fn new() -> Self {
            Self {
                responses: HashMap::new(),
                requested_urls: Vec::new(),
            }
        }

        fn push_ok(&mut self, url: &str, body: Vec<u8>) {
            self.responses
                .entry(url.to_owned())
                .or_default()
                .push_back(StubHop {
                    status_code: 200,
                    location: None,
                    body,
                    chunks: None,
                });
        }

        fn push_redirect(&mut self, url: &str, status: u16, location: &str) {
            self.responses
                .entry(url.to_owned())
                .or_default()
                .push_back(StubHop {
                    status_code: status,
                    location: Some(location.to_owned()),
                    body: b"redirecting".to_vec(),
                    chunks: None,
                });
        }
    }

    impl UpdateHttpTransport for FakeTransport {
        fn fetch_hop(
            &mut self,
            request: &HttpHopRequest<'_>,
            output_path: &Path,
            on_progress: &mut dyn FnMut(u64, Option<u64>),
        ) -> Result<HttpHopResponse, UpdateError> {
            self.requested_urls.push(request.url.to_owned());
            let failure_code = request.options.failure_code;
            let hop = self
                .responses
                .get_mut(request.url)
                .and_then(VecDeque::pop_front)
                .ok_or_else(|| UpdateError::new(failure_code))?;
            let total = Some(hop.body.len() as u64);
            if let Some(chunks) = hop.chunks {
                let mut file =
                    File::create(output_path).map_err(|_| UpdateError::new(failure_code))?;
                let mut written = 0u64;
                for size in chunks {
                    let end = (written as usize + size).min(hop.body.len());
                    file.write_all(&hop.body[written as usize..end])
                        .map_err(|_| UpdateError::new(failure_code))?;
                    written = end as u64;
                    on_progress(written, total);
                }
            } else {
                fs::write(output_path, &hop.body).map_err(|_| UpdateError::new(failure_code))?;
                if (200..=299).contains(&hop.status_code) {
                    on_progress(hop.body.len() as u64, total);
                }
            }
            Ok(HttpHopResponse {
                status_code: hop.status_code,
                location: hop.location,
                content_length: total,
                body_len: hop.body.len() as u64,
            })
        }
    }

    fn build_release_json(
        tag: &str,
        asset_name: &str,
        asset_url: &str,
        checksum_url: &str,
        size: u64,
    ) -> String {
        let checksum_name = expected_checksum_asset_name(asset_name);
        format!(
            r#"{{
                "tag_name": "{tag}",
                "html_url": "https://github.com/{UPDATE_REPO}/releases/tag/{tag}",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {{
                        "name": "{asset_name}",
                        "browser_download_url": "{asset_url}",
                        "size": {size}
                    }},
                    {{
                        "name": "{checksum_name}",
                        "browser_download_url": "{checksum_url}",
                        "size": 128
                    }}
                ]
            }}"#
        )
    }

    #[test]
    fn sha256_matches_standard_nist_vectors_and_streams_large_file() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let dir = TestDir::new("sha256-file");
        let payload = vec![b'x'; 150_000];
        let file_path = dir.path.join("payload.bin");
        fs::write(&file_path, &payload).expect("write payload");
        assert_eq!(sha256_file_hex(&file_path).unwrap(), sha256_hex(&payload));
    }

    #[test]
    fn parses_github_release_json_with_escapes_and_rejects_draft_or_invalid() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "html_url": "https:\/\/github.com\/kevinjoy89\/LumaClip\/releases\/tag\/v0.2.0",
            "name": "LumaClip \u6d41\u5149\u526a \uD83D\uDE80",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "lumaclip-0.2.0-darwin-arm64-app.tar.gz",
                    "browser_download_url": "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/lumaclip-0.2.0-darwin-arm64-app.tar.gz",
                    "size": 12345
                }
            ]
        }"#;
        let parsed = parse_github_release_json(json).expect("valid release json");
        assert_eq!(parsed.tag_name, "v0.2.0");
        assert_eq!(
            parsed.html_url,
            "https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0"
        );
        assert_eq!(parsed.assets.len(), 1);
        assert_eq!(parsed.assets[0].size_bytes, Some(12345));

        let draft =
            r#"{"tag_name":"v0.2.0","html_url":"https://github.com/a/b","draft":true,"assets":[]}"#;
        assert_eq!(
            parse_github_release_json(draft),
            Err(UpdateErrorCode::InvalidResponse)
        );
        let prerelease = r#"{"tag_name":"v0.2.0","html_url":"https://github.com/a/b","prerelease":true,"assets":[]}"#;
        assert_eq!(
            parse_github_release_json(prerelease),
            Err(UpdateErrorCode::InvalidResponse)
        );
        for bad in [
            "",
            "{}",
            r#"{"tag_name":"v0.2.0","html_url":"https://github.com/a/b","assets":[]} trailing"#,
            "{\"tag_name\":\"v0.2.0\n\",\"html_url\":\"https://github.com/a/b\",\"assets\":[]}",
            r#"{"tag_name":"\uD800","html_url":"https://github.com/a/b","assets":[]}"#,
            &format!("{}{}", "[".repeat(80), "]".repeat(80)),
        ] {
            assert_eq!(
                parse_github_release_json(bad),
                Err(UpdateErrorCode::InvalidResponse),
                "expected invalid json: {bad}"
            );
        }
    }

    #[test]
    fn redirects_enforce_allowlist_https_hop_limit_and_size_bound() {
        let dir = TestDir::new("redirects");
        let output = dir.path.join("out.bin");

        // 合法多跳重定向链
        let mut transport = FakeTransport::new();
        transport.push_redirect(
            "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
            302,
            "https://objects.githubusercontent.com/step1",
        );
        transport.push_redirect(
            "https://objects.githubusercontent.com/step1",
            307,
            "https://release-assets.githubusercontent.com/final",
        );
        transport.push_ok(
            "https://release-assets.githubusercontent.com/final",
            b"hello-world".to_vec(),
        );
        let mut progress = Vec::new();
        let response = fetch_with_redirects(
            &mut transport,
            &RedirectRequest {
                initial_url:
                    "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: 1024,
                    max_time_secs: 10,
                    expected_total: None,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &output,
            &mut |done, total| progress.push((done, total)),
        )
        .expect("allowed redirect chain should succeed");
        assert_eq!(response.body_len, 11);
        assert_eq!(progress, vec![(11, Some(11))]);

        // 拒绝重定向到非官方域名
        let mut bad_host = FakeTransport::new();
        bad_host.push_redirect(
            "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
            302,
            "https://evil.example/payload.tar.gz",
        );
        let err = fetch_with_redirects(
            &mut bad_host,
            &RedirectRequest {
                initial_url:
                    "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: 1024,
                    max_time_secs: 10,
                    expected_total: None,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &output,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, UpdateErrorCode::HostDisallowed);
        assert_eq!(bad_host.requested_urls.len(), 1);
        assert!(!output.exists());

        // 拒绝重定向降级到 HTTP
        let mut insecure = FakeTransport::new();
        insecure.push_redirect(
            "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
            302,
            "http://objects.githubusercontent.com/payload.tar.gz",
        );
        let err = fetch_with_redirects(
            &mut insecure,
            &RedirectRequest {
                initial_url:
                    "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/app.tar.gz",
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: 1024,
                    max_time_secs: 10,
                    expected_total: None,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &output,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, UpdateErrorCode::InsecureUrl);
        assert_eq!(insecure.requested_urls.len(), 1);

        // 拒绝超过最大跳数的重定向循环
        let mut looping = FakeTransport::new();
        for _ in 0..=MAX_REDIRECT_HOPS {
            looping.push_redirect("https://github.com/loop", 302, "https://github.com/loop");
        }
        let err = fetch_with_redirects(
            &mut looping,
            &RedirectRequest {
                initial_url: "https://github.com/loop",
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: 1024,
                    max_time_secs: 10,
                    expected_total: None,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &output,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, UpdateErrorCode::DownloadFailed);

        // 拒绝超过大小上限的响应并删除临时文件
        let mut oversized = FakeTransport::new();
        oversized.push_ok("https://github.com/big", vec![0u8; 64]);
        let err = fetch_with_redirects(
            &mut oversized,
            &RedirectRequest {
                initial_url: "https://github.com/big",
                options: HttpRequestOptions {
                    accept: None,
                    api_version: None,
                    max_bytes: 32,
                    max_time_secs: 10,
                    expected_total: None,
                    failure_code: UpdateErrorCode::DownloadFailed,
                },
            },
            &output,
            &mut |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err.code, UpdateErrorCode::DownloadFailed);
        assert!(!output.exists());
    }

    #[cfg(unix)]
    #[test]
    fn curl_transport_parses_headers_and_passes_strict_flags_without_stderr_leak() {
        let dir = TestDir::new("curl-stub");
        let args_log = dir.path.join("args.txt");
        let fake_curl = dir.path.join("fake-curl");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{args_log}"
headers=""
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --dump-header) headers="$2"; shift 2 ;;
    --output) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf 'HTTP/2 302 \r\nLocation: https://objects.githubusercontent.com/next?token=secret\r\nContent-Length: 0\r\n\r\n' > "$headers"
printf 'ignored' > "$out"
echo 'should-not-leak-secret-url' >&2
exit 0
"#,
            args_log = args_log.display()
        );
        write_exec_file(&fake_curl, &script);

        let mut transport = CurlHttpTransport::with_program(&fake_curl, "0.1.0");
        let out_path = dir.path.join("body.tmp");
        let response = transport
            .fetch_hop(
                &HttpHopRequest {
                    url: "https://api.github.com/repos/kevinjoy89/LumaClip/releases/latest",
                    options: HttpRequestOptions {
                        accept: Some("application/vnd.github+json"),
                        api_version: Some("2022-11-28"),
                        max_bytes: 1024,
                        max_time_secs: 10,
                        expected_total: None,
                        failure_code: UpdateErrorCode::NetworkFailed,
                    },
                },
                &out_path,
                &mut |_, _| {},
            )
            .expect("stub curl should succeed");
        assert_eq!(response.status_code, 302);
        assert_eq!(
            response.location.as_deref(),
            Some("https://objects.githubusercontent.com/next?token=secret")
        );
        let recorded = fs::read_to_string(&args_log).expect("read args");
        assert!(recorded.contains("-q\n"));
        assert!(recorded.contains("--max-redirs\n0\n"));
        assert!(recorded.contains("--proto\n=https\n"));
        assert!(recorded.contains("--proto-redir\n=https\n"));
        assert!(!out_path.with_extension("headers.tmp").exists());
    }

    #[test]
    fn detects_install_targets_and_rejects_non_app_macos_path() {
        let dir = TestDir::new("detect-targets");
        assert_eq!(
            detect_install_target(
                "macos",
                Path::new("/Applications/LumaClip.app/Contents/MacOS/lumaclip-native")
            ),
            Some(InstallTarget::MacAppBundle {
                app_path: PathBuf::from("/Applications/LumaClip.app")
            })
        );
        assert_eq!(
            detect_install_target(
                "macos",
                Path::new("/Users/dev/project/target/debug/lumaclip-native")
            ),
            None
        );

        let managed_linux = dir.path.join("opt/lumaclip");
        fs::create_dir_all(managed_linux.join("bin")).unwrap();
        fs::write(managed_linux.join(".lumaclip-managed"), "v1\n").unwrap();
        assert_eq!(
            detect_install_target("linux", &managed_linux.join("bin/lumaclip-native")),
            Some(InstallTarget::LinuxInstallDir {
                install_dir: managed_linux
            })
        );

        // 缺少 .lumaclip-managed 标记时必须拒绝（含 ~/.local/bin/lumaclip-native）
        let unmanaged_linux = dir.path.join("home/.local");
        fs::create_dir_all(unmanaged_linux.join("bin")).unwrap();
        assert_eq!(
            detect_install_target("linux", &unmanaged_linux.join("bin/lumaclip-native")),
            None
        );
        if let Some(home) = std::env::var_os("HOME") {
            let local_bin = PathBuf::from(home).join(".local/bin/lumaclip-native");
            assert_eq!(detect_install_target("linux", &local_bin), None);
        }
        assert_eq!(
            detect_install_target("linux", Path::new("/usr/local/bin/lumaclip-native")),
            None
        );
        assert_eq!(
            detect_install_target("linux", Path::new("/opt/bin/lumaclip-native")),
            None
        );
        assert_eq!(
            detect_install_target("linux", Path::new("/tmp/lumaclip-native")),
            None
        );

        // Windows：无标记或共享根目录拒绝，带标记的安装目录通过
        let managed_win = dir.path.join("win-app");
        fs::create_dir_all(managed_win.join("bin")).unwrap();
        fs::write(managed_win.join(".lumaclip-managed"), "v1\n").unwrap();
        assert_eq!(
            detect_install_target("windows", &managed_win.join("bin/lumaclip-native.exe")),
            Some(InstallTarget::WindowsInstallDir {
                install_dir: managed_win
            })
        );
        let unmanaged_win = dir.path.join("win-unmanaged");
        fs::create_dir_all(unmanaged_win.join("bin")).unwrap();
        assert_eq!(
            detect_install_target("windows", &unmanaged_win.join("bin/lumaclip-native.exe")),
            None
        );
        assert_eq!(
            detect_install_target("windows", Path::new(r"C:\bin\lumaclip-native.exe")),
            None
        );
        assert_eq!(
            detect_install_target(
                "windows",
                Path::new(r"C:\Program Files\bin\lumaclip-native.exe")
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn tar_validator_rejects_traversal_absolute_and_escaping_symlinks() {
        let dir = TestDir::new("tar-safety");

        // 构造含合法内部相对符号链接的 tar.gz
        let ok_root = dir.path.join("ok");
        fs::create_dir_all(ok_root.join("LumaClip.app/Contents/MacOS")).unwrap();
        fs::write(ok_root.join("LumaClip.app/Contents/Info.plist"), "ok").unwrap();
        std::os::unix::fs::symlink(
            "../Info.plist",
            ok_root.join("LumaClip.app/Contents/MacOS/info-link"),
        )
        .unwrap();
        let ok_tar = dir.path.join("ok.tar.gz");
        create_tar_gz(&ok_root, "LumaClip.app", &ok_tar);
        assert!(validate_tar_gz_archive(&ok_tar).is_ok());

        // 构造含逃逸根目录符号链接的 tar.gz
        let bad_link_root = dir.path.join("bad-link");
        fs::create_dir_all(bad_link_root.join("LumaClip.app/Contents")).unwrap();
        std::os::unix::fs::symlink(
            "../../../etc/passwd",
            bad_link_root.join("LumaClip.app/Contents/escape"),
        )
        .unwrap();
        let bad_link_tar = dir.path.join("bad-link.tar.gz");
        create_tar_gz(&bad_link_root, "LumaClip.app", &bad_link_tar);
        assert_eq!(
            validate_tar_gz_archive(&bad_link_tar),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // 构造含 `../` 路径遍历与绝对路径的纯内存校验
        assert_eq!(
            validate_relative_archive_path("../evil", false),
            Err(UpdateErrorCode::ApplyFailed)
        );
        assert_eq!(
            validate_relative_archive_path("a/../../evil", false),
            Err(UpdateErrorCode::ApplyFailed)
        );
        assert_eq!(
            validate_relative_archive_path("/etc/passwd", false),
            Err(UpdateErrorCode::ApplyFailed)
        );
        assert_eq!(
            validate_relative_archive_path("C:\\evil.exe", true),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // 链式符号链接逃逸：a/b/c -> ../.. 后再经 a/b/c/escape -> ../etc/passwd
        let mut chained = Vec::new();
        chained.extend_from_slice(&build_tar_header("a/b/c", b'2', 0, "../.."));
        chained.extend_from_slice(&build_tar_header("a/b/c/escape", b'2', 0, "../etc/passwd"));
        chained.extend_from_slice(&[0u8; 1024]);
        let chained_tar = dir.path.join("chained-link.tar.gz");
        gzip_bytes(&chained, &chained_tar);
        assert_eq!(
            validate_tar_gz_archive(&chained_tar),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // 单个全零块后跟随隐藏条目（POSIX EOF 需要连续两个全零块）
        let mut smuggled = Vec::new();
        smuggled.extend_from_slice(&build_tar_header("ok.txt", b'0', 0, ""));
        smuggled.extend_from_slice(&[0u8; 512]);
        smuggled.extend_from_slice(&build_tar_header("../evil", b'0', 0, ""));
        smuggled.extend_from_slice(&[0u8; 1024]);
        let smuggled_tar = dir.path.join("single-zero.tar.gz");
        gzip_bytes(&smuggled, &smuggled_tar);
        assert_eq!(
            validate_tar_gz_archive(&smuggled_tar),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // 损坏归档
        let corrupt = dir.path.join("corrupt.tar.gz");
        fs::write(&corrupt, b"not a gzip stream").unwrap();
        assert_eq!(
            validate_tar_gz_archive(&corrupt),
            Err(UpdateErrorCode::ApplyFailed)
        );
    }

    #[test]
    fn zip_validator_accepts_valid_package_and_rejects_unsafe_entries() {
        let dir = TestDir::new("zip-safety");
        let valid_zip = dir.path.join("valid.zip");
        fs::write(
            &valid_zip,
            build_stored_zip(&[
                ("bin/lumaclip-native.exe", b"MZ", false),
                ("LICENSE", b"MIT", false),
            ]),
        )
        .unwrap();
        let entries = validate_zip_archive(&valid_zip).expect("valid zip");
        assert!(entries.contains(&"bin/lumaclip-native.exe".to_owned()));

        let traversal_zip = dir.path.join("traversal.zip");
        fs::write(
            &traversal_zip,
            build_stored_zip(&[("../escape.exe", b"MZ", false)]),
        )
        .unwrap();
        assert_eq!(
            validate_zip_archive(&traversal_zip),
            Err(UpdateErrorCode::ApplyFailed)
        );

        let symlink_zip = dir.path.join("symlink.zip");
        fs::write(
            &symlink_zip,
            build_stored_zip(&[("bin/lumaclip-native.exe", b"/etc/passwd", true)]),
        )
        .unwrap();
        assert_eq!(
            validate_zip_archive(&symlink_zip),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // macOS (creator OS = 19) symlink 模式位与 Unix FIFO 模式位
        let macos_symlink_zip = dir.path.join("macos-symlink.zip");
        fs::write(
            &macos_symlink_zip,
            build_stored_zip_custom(
                &[(
                    "bin/lumaclip-native.exe",
                    b"/etc/passwd",
                    (19u16 << 8) | 20,
                    0o120777u32 << 16,
                )],
                &[],
            ),
        )
        .unwrap();
        assert_eq!(
            validate_zip_archive(&macos_symlink_zip),
            Err(UpdateErrorCode::ApplyFailed)
        );

        let fifo_zip = dir.path.join("fifo.zip");
        fs::write(
            &fifo_zip,
            build_stored_zip_custom(
                &[("bin/pipe", b"", (3u16 << 8) | 20, 0o010644u32 << 16)],
                &[],
            ),
        )
        .unwrap();
        assert_eq!(
            validate_zip_archive(&fifo_zip),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // EOCD 尾部存在多余字节
        let trailing_zip = dir.path.join("trailing.zip");
        fs::write(
            &trailing_zip,
            build_stored_zip_custom(&[("bin/lumaclip-native.exe", b"MZ", 20, 0)], b"junk"),
        )
        .unwrap();
        assert_eq!(
            validate_zip_archive(&trailing_zip),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // 重复条目（含大小写变体）
        let dup_zip = dir.path.join("dup.zip");
        fs::write(
            &dup_zip,
            build_stored_zip(&[("LICENSE", b"MIT", false), ("license", b"EVIL", false)]),
        )
        .unwrap();
        assert_eq!(
            validate_zip_archive(&dup_zip),
            Err(UpdateErrorCode::ApplyFailed)
        );

        // Windows 保留设备名与 NTFS ADS
        for bad_name in [
            "CON",
            "bin/PRN.txt",
            "AUX.exe",
            "NUL",
            "bin/COM1.dll",
            "bin/LPT9",
            "bin/lumaclip-native.exe:ads",
        ] {
            let bad_zip = dir.path.join("bad-win-name.zip");
            fs::write(&bad_zip, build_stored_zip(&[(bad_name, b"MZ", false)])).unwrap();
            assert_eq!(
                validate_zip_archive(&bad_zip),
                Err(UpdateErrorCode::ApplyFailed),
                "zip should reject {bad_name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn macos_end_to_end_offline_update_swaps_atomically_and_preserves_data() {
        let root = TestDir::new("macos-e2e");
        let install_parent = root.path.join("Applications");
        let current_app = build_fake_macos_app(&install_parent, "v0.1.0");
        let user_data = root.path.join("data");
        fs::create_dir_all(&user_data).unwrap();
        fs::write(user_data.join("history.sqlite"), "sqlite-v0.1.0").unwrap();
        fs::write(user_data.join("settings.json"), r#"{"locale":"zh-CN"}"#).unwrap();

        let new_stage = root.path.join("new-stage");
        build_fake_macos_app(&new_stage, "v0.2.0");
        let asset_name = expected_update_asset_name("0.2.0", "macos", "aarch64").unwrap();
        let archive_path = root.path.join(&asset_name);
        create_tar_gz(&new_stage, "LumaClip.app", &archive_path);
        let archive_bytes = fs::read(&archive_path).unwrap();
        let archive_sha = sha256_hex(&archive_bytes);

        let asset_url =
            format!("https://github.com/{UPDATE_REPO}/releases/download/v0.2.0/{asset_name}");
        let checksum_url =
            format!("https://objects.githubusercontent.com/lumaclip/{asset_name}.sha256");
        let release_json = build_release_json(
            "v0.2.0",
            &asset_name,
            &asset_url,
            &checksum_url,
            archive_bytes.len() as u64,
        );

        let mut transport = FakeTransport::new();
        transport.push_ok(UPDATE_LATEST_RELEASE_ENDPOINT, release_json.into_bytes());
        transport.push_ok(
            &checksum_url,
            format!("{archive_sha}  {asset_name}\n").into_bytes(),
        );
        transport.push_ok(&asset_url, archive_bytes);

        let temp_work = root.path.join("tmp");
        fs::create_dir_all(&temp_work).unwrap();
        let port = GitHubReleasesUpdatePort::with_options(
            Some(InstallTarget::MacAppBundle {
                app_path: current_app.clone(),
            }),
            Box::new(transport),
            temp_work.clone(),
            RelaunchMode::None,
            HelperExecutionMode::WaitForExit,
            Some(exited_pid()),
        );
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);

        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Available(info) if info.version == "0.2.0"
        ));
        assert!(matches!(
            service.download_and_apply(),
            UpdateState::Applying { version } if version == "0.2.0"
        ));

        // 新版本已替换到位
        let plist = fs::read_to_string(current_app.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("v0.2.0"));
        let helper =
            fs::read_to_string(current_app.join("Contents/MacOS/lumaclip-macos-pasteboard-helper"))
                .unwrap();
        assert!(helper.contains("helper-v0.2.0"));

        // 用户数据原样保留
        assert_eq!(
            fs::read_to_string(user_data.join("history.sqlite")).unwrap(),
            "sqlite-v0.1.0"
        );
        assert_eq!(
            fs::read_to_string(user_data.join("settings.json")).unwrap(),
            r#"{"locale":"zh-CN"}"#
        );

        // 临时下载与暂存目录已全部清理
        assert_eq!(fs::read_dir(&temp_work).unwrap().count(), 0);
        let parent_entries: Vec<_> = fs::read_dir(&install_parent)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(parent_entries, vec!["LumaClip.app"]);
    }

    #[cfg(unix)]
    #[test]
    fn linux_end_to_end_offline_update_swaps_atomically_and_preserves_data() {
        let root = TestDir::new("linux-e2e");
        let install_parent = root.path.join("opt");
        let current_dir = build_fake_linux_install(&install_parent.join("lumaclip"), "v0.1.0");
        let user_data = root.path.join("xdg-data");
        fs::create_dir_all(&user_data).unwrap();
        fs::write(user_data.join("history.sqlite"), "linux-history").unwrap();

        let new_stage = root.path.join("new-linux");
        build_fake_linux_install(&new_stage, "v0.2.0");
        let asset_name = expected_update_asset_name("0.2.0", "linux", "x86_64").unwrap();
        let archive_path = root.path.join(&asset_name);
        create_tar_gz(&new_stage, ".", &archive_path);
        let archive_bytes = fs::read(&archive_path).unwrap();
        let archive_sha = sha256_hex(&archive_bytes);

        let asset_url =
            format!("https://github.com/{UPDATE_REPO}/releases/download/v0.2.0/{asset_name}");
        let checksum_url =
            format!("https://objects.githubusercontent.com/lumaclip/{asset_name}.sha256");
        let release_json = build_release_json(
            "v0.2.0",
            &asset_name,
            &asset_url,
            &checksum_url,
            archive_bytes.len() as u64,
        );

        let mut transport = FakeTransport::new();
        transport.push_ok(UPDATE_LATEST_RELEASE_ENDPOINT, release_json.into_bytes());
        transport.push_ok(
            &checksum_url,
            format!("{archive_sha}  {asset_name}\n").into_bytes(),
        );
        transport.push_ok(&asset_url, archive_bytes);

        let temp_work = root.path.join("tmp");
        fs::create_dir_all(&temp_work).unwrap();
        let port = GitHubReleasesUpdatePort::with_options(
            Some(InstallTarget::LinuxInstallDir {
                install_dir: current_dir.clone(),
            }),
            Box::new(transport),
            temp_work.clone(),
            RelaunchMode::None,
            HelperExecutionMode::WaitForExit,
            Some(exited_pid()),
        );
        let mut service = UpdateService::new("0.1.0", "linux", "x86_64", port);

        assert!(matches!(
            service.check_for_updates(),
            UpdateState::Available(_)
        ));
        assert!(matches!(
            service.download_and_apply(),
            UpdateState::Applying { .. }
        ));
        assert!(fs::read_to_string(current_dir.join("LICENSE"))
            .unwrap()
            .contains("v0.2.0"));
        assert_eq!(
            fs::read_to_string(current_dir.join(".lumaclip-managed")).unwrap(),
            "managed-marker-v0.1.0\n"
        );
        assert_eq!(
            fs::read_to_string(user_data.join("history.sqlite")).unwrap(),
            "linux-history"
        );
        assert_eq!(fs::read_dir(&temp_work).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn checksum_mismatch_corrupt_archive_missing_binary_and_readonly_dir_keep_old_install() {
        // 1. SHA-256 不匹配
        {
            let root = TestDir::new("bad-sha");
            let current_app = build_fake_macos_app(&root.path.join("Apps"), "v0.1.0");
            let asset_name = expected_update_asset_name("0.2.0", "macos", "aarch64").unwrap();
            let asset_url =
                format!("https://github.com/{UPDATE_REPO}/releases/download/v0.2.0/{asset_name}");
            let checksum_url =
                format!("https://objects.githubusercontent.com/lumaclip/{asset_name}.sha256");
            let mut transport = FakeTransport::new();
            transport.push_ok(
                UPDATE_LATEST_RELEASE_ENDPOINT,
                build_release_json("v0.2.0", &asset_name, &asset_url, &checksum_url, 10)
                    .into_bytes(),
            );
            transport.push_ok(&checksum_url, format!("{}\n", "a".repeat(64)).into_bytes());
            transport.push_ok(&asset_url, b"tampered".to_vec());

            let temp_work = root.path.join("tmp");
            fs::create_dir_all(&temp_work).unwrap();
            let port = GitHubReleasesUpdatePort::with_options(
                Some(InstallTarget::MacAppBundle {
                    app_path: current_app.clone(),
                }),
                Box::new(transport),
                temp_work.clone(),
                RelaunchMode::None,
                HelperExecutionMode::WaitForExit,
                Some(exited_pid()),
            );
            let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);
            service.check_for_updates();
            assert!(matches!(
                service.download_and_apply(),
                UpdateState::Failed {
                    code: UpdateErrorCode::ChecksumMismatch,
                    ..
                }
            ));
            assert!(fs::read_to_string(current_app.join("Contents/Info.plist"))
                .unwrap()
                .contains("v0.1.0"));
            assert_eq!(fs::read_dir(&temp_work).unwrap().count(), 0);
        }

        // 2. 损坏归档与缺少必需二进制
        for missing_helper in [false, true] {
            let root = TestDir::new("bad-archive");
            let current_app = build_fake_macos_app(&root.path.join("Apps"), "v0.1.0");
            let asset_name = expected_update_asset_name("0.2.0", "macos", "aarch64").unwrap();
            let archive_bytes = if missing_helper {
                let stage = root.path.join("incomplete");
                let app = build_fake_macos_app(&stage, "v0.2.0");
                fs::remove_file(app.join("Contents/MacOS/lumaclip-macos-pasteboard-helper"))
                    .unwrap();
                let archive = root.path.join(&asset_name);
                create_tar_gz(&stage, "LumaClip.app", &archive);
                fs::read(&archive).unwrap()
            } else {
                b"corrupt-tar-gz-bytes".to_vec()
            };
            let sha = sha256_hex(&archive_bytes);
            let asset_url =
                format!("https://github.com/{UPDATE_REPO}/releases/download/v0.2.0/{asset_name}");
            let checksum_url =
                format!("https://objects.githubusercontent.com/lumaclip/{asset_name}.sha256");
            let mut transport = FakeTransport::new();
            transport.push_ok(
                UPDATE_LATEST_RELEASE_ENDPOINT,
                build_release_json(
                    "v0.2.0",
                    &asset_name,
                    &asset_url,
                    &checksum_url,
                    archive_bytes.len() as u64,
                )
                .into_bytes(),
            );
            transport.push_ok(&checksum_url, format!("{sha}  {asset_name}\n").into_bytes());
            transport.push_ok(&asset_url, archive_bytes);

            let temp_work = root.path.join("tmp");
            fs::create_dir_all(&temp_work).unwrap();
            let port = GitHubReleasesUpdatePort::with_options(
                Some(InstallTarget::MacAppBundle {
                    app_path: current_app.clone(),
                }),
                Box::new(transport),
                temp_work.clone(),
                RelaunchMode::None,
                HelperExecutionMode::WaitForExit,
                Some(exited_pid()),
            );
            let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);
            service.check_for_updates();
            assert!(matches!(
                service.download_and_apply(),
                UpdateState::Failed {
                    code: UpdateErrorCode::ApplyFailed,
                    ..
                }
            ));
            assert!(fs::read_to_string(current_app.join("Contents/Info.plist"))
                .unwrap()
                .contains("v0.1.0"));
            assert_eq!(fs::read_dir(&temp_work).unwrap().count(), 0);
        }

        // 3. 只读目标父目录（0555）
        {
            let root = TestDir::new("readonly-parent");
            let install_parent = root.path.join("ReadOnlyApps");
            let current_app = build_fake_macos_app(&install_parent, "v0.1.0");
            let new_stage = root.path.join("new");
            build_fake_macos_app(&new_stage, "v0.2.0");
            let asset_name = expected_update_asset_name("0.2.0", "macos", "aarch64").unwrap();
            let archive = root.path.join(&asset_name);
            create_tar_gz(&new_stage, "LumaClip.app", &archive);
            let archive_bytes = fs::read(&archive).unwrap();
            let sha = sha256_hex(&archive_bytes);
            let asset_url =
                format!("https://github.com/{UPDATE_REPO}/releases/download/v0.2.0/{asset_name}");
            let checksum_url =
                format!("https://objects.githubusercontent.com/lumaclip/{asset_name}.sha256");
            let mut transport = FakeTransport::new();
            transport.push_ok(
                UPDATE_LATEST_RELEASE_ENDPOINT,
                build_release_json(
                    "v0.2.0",
                    &asset_name,
                    &asset_url,
                    &checksum_url,
                    archive_bytes.len() as u64,
                )
                .into_bytes(),
            );
            transport.push_ok(&checksum_url, format!("{sha}  {asset_name}\n").into_bytes());
            transport.push_ok(&asset_url, archive_bytes);

            fs::set_permissions(&install_parent, fs::Permissions::from_mode(0o555)).unwrap();
            let temp_work = root.path.join("tmp");
            fs::create_dir_all(&temp_work).unwrap();
            let port = GitHubReleasesUpdatePort::with_options(
                Some(InstallTarget::MacAppBundle {
                    app_path: current_app.clone(),
                }),
                Box::new(transport),
                temp_work.clone(),
                RelaunchMode::None,
                HelperExecutionMode::WaitForExit,
                Some(exited_pid()),
            );
            let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);
            service.check_for_updates();
            let state = service.download_and_apply().clone();
            fs::set_permissions(&install_parent, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(
                state,
                UpdateState::Failed {
                    code: UpdateErrorCode::PermissionDenied,
                    ..
                }
            ));
            assert!(fs::read_to_string(current_app.join("Contents/Info.plist"))
                .unwrap()
                .contains("v0.1.0"));
            assert_eq!(fs::read_dir(&temp_work).unwrap().count(), 0);
        }
    }

    #[test]
    fn non_app_macos_path_returns_unsupported_install_with_release_url() {
        let root = TestDir::new("non-app");
        let asset_name = expected_update_asset_name("0.2.0", "macos", "aarch64").unwrap();
        let asset_url =
            format!("https://github.com/{UPDATE_REPO}/releases/download/v0.2.0/{asset_name}");
        let checksum_url =
            format!("https://objects.githubusercontent.com/lumaclip/{asset_name}.sha256");
        let mut transport = FakeTransport::new();
        transport.push_ok(
            UPDATE_LATEST_RELEASE_ENDPOINT,
            build_release_json("v0.2.0", &asset_name, &asset_url, &checksum_url, 1024).into_bytes(),
        );

        let port = GitHubReleasesUpdatePort::with_options(
            detect_install_target("macos", Path::new("/tmp/target/debug/lumaclip-native")),
            Box::new(transport),
            root.path.clone(),
            RelaunchMode::None,
            HelperExecutionMode::WaitForExit,
            Some(999_999),
        );
        let mut service = UpdateService::new("0.1.0", "macos", "aarch64", port);
        assert!(!service.supports_in_place_update());
        service.check_for_updates();
        assert!(matches!(
            service.download_and_apply(),
            UpdateState::Failed {
                code: UpdateErrorCode::UnsupportedInstall,
                release_url: Some(url),
            } if *url == format!("https://github.com/{UPDATE_REPO}/releases/tag/v0.2.0")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unix_updater_script_rolls_back_when_post_swap_check_fails() {
        let root = TestDir::new("rollback");
        let target_app = build_fake_macos_app(&root.path.join("Apps"), "v0.1.0");
        let staging = root.path.join("staging");
        let candidate_app = build_fake_macos_app(&staging.join("extracted"), "v0.2.0");
        let backup = staging.join("backup");
        let archive = root.path.join("dummy.tar.gz");
        fs::write(&archive, b"dummy").unwrap();
        let script_path = staging.join("apply-update.sh");
        write_exec_file(&script_path, unix_updater_script());

        let status = Command::new("/bin/sh")
            .arg(&script_path)
            .arg(exited_pid().to_string())
            .arg(&target_app)
            .arg(&candidate_app)
            .arg(&backup)
            .arg(&staging)
            .arg(&archive)
            .arg("")
            .arg("none")
            .arg(target_app.join("Contents/MacOS/does-not-exist"))
            .status()
            .expect("run updater script");
        assert!(!status.success());
        assert!(fs::read_to_string(target_app.join("Contents/Info.plist"))
            .unwrap()
            .contains("v0.1.0"));
        assert!(!staging.exists());
        assert!(!archive.exists());
    }

    #[cfg(unix)]
    #[test]
    fn unix_updater_script_preserves_backup_when_rollback_fails() {
        let root = TestDir::new("rollback-failed");
        let target_app = build_fake_macos_app(&root.path.join("Apps"), "v0.1.0");
        let staging = root.path.join("staging");
        let candidate_app = build_fake_macos_app(&staging.join("extracted"), "v0.2.0");
        let backup = staging.join("backup");
        let archive = root.path.join("dummy.tar.gz");
        fs::write(&archive, b"dummy").unwrap();
        let script_path = staging.join("apply-update.sh");
        write_exec_file(&script_path, unix_updater_script());

        // 注入仅在第三次 mv（回滚阶段）失败的 PATH 包装脚本，验证真实脚本不会删除备份
        let fake_bin = root.path.join("fake-bin");
        let mv_count = root.path.join("mv-count");
        let real_mv = Command::new("/bin/sh")
            .args(["-c", "command -v mv"])
            .output()
            .expect("find mv")
            .stdout;
        let real_mv = String::from_utf8(real_mv).unwrap().trim().to_owned();
        let mv_wrapper = format!(
            "#!/bin/sh\nn=0\n[ -f \"{count}\" ] && n=$(cat \"{count}\")\nn=$((n + 1))\necho \"$n\" > \"{count}\"\nif [ \"$n\" -ge 3 ]; then\n  exit 1\nfi\nexec \"{real_mv}\" \"$@\"\n",
            count = mv_count.display(),
            real_mv = real_mv
        );
        write_exec_file(&fake_bin.join("mv"), &mv_wrapper);
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{orig_path}", fake_bin.display());

        let status = Command::new("/bin/sh")
            .env("PATH", test_path)
            .arg(&script_path)
            .arg(exited_pid().to_string())
            .arg(&target_app)
            .arg(&candidate_app)
            .arg(&backup)
            .arg(&staging)
            .arg(&archive)
            .arg("")
            .arg("none")
            .arg(target_app.join("Contents/MacOS/does-not-exist"))
            .status()
            .expect("run updater script");
        assert!(!status.success());
        assert!(
            staging.exists(),
            "staging dir must be preserved when rollback fails"
        );
        assert!(
            backup.exists(),
            "backup must be preserved when rollback fails"
        );
        assert!(!archive.exists());
    }

    #[test]
    fn map_fs_error_maps_readonly_filesystem_to_permission_denied() {
        assert_eq!(
            map_fs_error(io::Error::from(io::ErrorKind::PermissionDenied)),
            UpdateErrorCode::PermissionDenied
        );
        assert_eq!(
            map_fs_error(io::Error::from(io::ErrorKind::ReadOnlyFilesystem)),
            UpdateErrorCode::PermissionDenied
        );
    }

    #[test]
    fn windows_updater_script_generator_validates_paths_and_includes_rollback() {
        let script = generate_windows_updater_script(&WindowsUpdaterConfig {
            old_pid: 4242,
            target_dir: r"C:\Users\O'Brien\AppData\Local\LumaClip".to_owned(),
            archive_path: r"C:\Users\O'Brien\AppData\Local\Temp\lumaclip-update-1\pkg.zip"
                .to_owned(),
            staging_dir: r"C:\Users\O'Brien\AppData\Local\.lumaclip-update-staging-1".to_owned(),
            cleanup_dir: r"C:\Users\O'Brien\AppData\Local\Temp\lumaclip-update-1".to_owned(),
            relaunch: true,
        })
        .expect("valid windows script");
        assert!(script.contains("$OldPid = 4242"));
        assert!(script.contains(r"'C:\Users\O''Brien\AppData\Local\LumaClip'"));
        assert!(script.contains("Expand-Archive -LiteralPath $ArchivePath"));
        assert!(script.contains(".lumaclip-managed"));
        assert!(script.contains("$PreserveBackup"));
        assert!(script.contains("Move-WithRetry -Source $TargetDir -Destination $BackupDir"));
        assert!(script.contains("Start-Process -FilePath $RelaunchExe"));
        assert!(script.contains("Remove-TempArtifacts"));

        for bad_path in [
            "",
            r"relative\path\LumaClip",
            r"C:\LumaClip\..\evil",
            "C:\\LumaClip\nRemove-Item C:\\",
            r"C:\LumaClip;Remove-Item",
            r"C:\$(whoami)\LumaClip",
            "C:\\LumaClip\0evil",
            r#"C:\LumaClip"evil"#,
            "C:\\LumaClip\u{2018}evil",
            "C:\\LumaClip\u{2019}evil",
            "C:\\LumaClip\u{201A}evil",
            "C:\\LumaClip\u{201B}evil",
        ] {
            let err = generate_windows_updater_script(&WindowsUpdaterConfig {
                old_pid: 4242,
                target_dir: bad_path.to_owned(),
                archive_path: r"C:\Temp\pkg.zip".to_owned(),
                staging_dir: r"C:\Temp\stage".to_owned(),
                cleanup_dir: String::new(),
                relaunch: false,
            })
            .unwrap_err();
            assert_eq!(
                err,
                UpdateErrorCode::ApplyFailed,
                "should reject: {bad_path}"
            );
        }
    }
}

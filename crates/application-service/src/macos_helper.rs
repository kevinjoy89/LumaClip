use crate::macos::native::{MacClipboardNativeWriteOutcome, MacClipboardSnapshotRead};
use crate::macos::{
    MacClipboardApi, MacClipboardCapabilities, MacClipboardPoll, MacClipboardSnapshot,
};
use crate::native_command::{now_ms, plain_fallback_text};
use crate::{
    CapabilityStatus, CapabilityUnavailableReason, ClipboardRepresentation,
    ClipboardRepresentations, PortError, CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
    MAX_CLIPBOARD_OBJECT_BYTES,
};
use clipboard_domain::{PasteMode, SensitiveState, SourceApp};
use std::fmt;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// helper 线协议魔数
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_FRAME_MAGIC: [u8; 4] = *b"LPH1";

/// helper 线协议版本
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_PROTOCOL_VERSION: u16 = 1;

/// 固定帧头字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_FRAME_HEADER_BYTES: usize = 20;

/// helper 协议允许的元数据字节上限
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_MAX_METADATA_BYTES: usize = 256 * 1024;

/// helper 协议允许的类型条目上限
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_MAX_TYPE_ENTRIES: usize = 4096;

/// helper 协议允许的 item 分组上限
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_MAX_ITEM_ENTRIES: usize = 1024;

/// helper 线协议单帧总字节上限
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_MAX_WIRE_FRAME_BYTES: usize = 17 * 1024 * 1024;

/// helper 线协议单帧载荷字节上限
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_MAX_WIRE_PAYLOAD_BYTES: usize =
    HELPER_MAX_WIRE_FRAME_BYTES - HELPER_FRAME_HEADER_BYTES;

/// 单个容器在元数据预算中占用的估算字节数
const CONTAINER_METADATA_BYTES: usize = 8;

/// 单个长度前缀在元数据预算中占用的字节数
const LENGTH_PREFIX_BYTES: usize = 4;

/// 帧消息种类对应的线上编号
const KIND_HELLO: u8 = 0x01;
const KIND_READY: u8 = 0x02;
const KIND_GET_CAPABILITIES: u8 = 0x03;
const KIND_CAPABILITIES: u8 = 0x04;
const KIND_PROBE_CHANGE_COUNT: u8 = 0x05;
const KIND_CHANGE_COUNT: u8 = 0x06;
const KIND_UNAVAILABLE: u8 = 0x07;
const KIND_READ_SNAPSHOT: u8 = 0x08;
const KIND_STABLE: u8 = 0x09;
const KIND_UNSUPPORTED: u8 = 0x0a;
const KIND_STALE: u8 = 0x0b;
const KIND_FAILED: u8 = 0x0c;
const KIND_WRITE_TEXT: u8 = 0x0d;
const KIND_WRITE_REPRESENTATIONS: u8 = 0x0e;
const KIND_WRITE_CONFIRMED: u8 = 0x0f;
const KIND_WRITE_FAILED: u8 = 0x10;
const KIND_SHUTDOWN: u8 = 0x11;
const KIND_CLOSING: u8 = 0x12;

/// helper 协议允许传输的稳定错误码
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum HelperErrorCode {
    /// 当前环境无法访问系统剪切板
    ClipboardUnavailable = 1,
    /// 系统剪切板读取失败
    ClipboardReadFailed = 2,
    /// 系统剪切板写入失败
    ClipboardWriteFailed = 3,
    /// 写回是否完成无法确认
    ClipboardWriteOutcomeUnknown = 4,
    /// 内容超过允许的对象大小
    ClipboardSizeLimitExceeded = 5,
    /// 元数据超过允许的预算
    ClipboardMetadataLimitExceeded = 6,
    /// item 分组数量超过允许上限
    ClipboardItemLimitExceeded = 7,
    /// 类型条目数量超过允许上限
    ClipboardTypeLimitExceeded = 8,
    /// 协议帧或载荷不符合约定
    HelperProtocolError = 9,
    /// helper 请求超时
    HelperTimedOut = 10,
    /// helper 进程启动、退出或通信失败
    HelperProcessFailed = 11,
    /// 同一失败变化版本处于隔离状态
    HelperQuarantined = 12,
}

impl HelperErrorCode {
    /// 返回稳定的字符串错误码
    ///
    /// @return 可安全写入诊断信息的错误码
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClipboardUnavailable => "clipboard_unavailable",
            Self::ClipboardReadFailed => "clipboard_read_failed",
            Self::ClipboardWriteFailed => "clipboard_write_failed",
            Self::ClipboardWriteOutcomeUnknown => "clipboard_write_outcome_unknown",
            Self::ClipboardSizeLimitExceeded => "clipboard_size_limit_exceeded",
            Self::ClipboardMetadataLimitExceeded => "clipboard_metadata_limit_exceeded",
            Self::ClipboardItemLimitExceeded => "clipboard_item_limit_exceeded",
            Self::ClipboardTypeLimitExceeded => "clipboard_type_limit_exceeded",
            Self::HelperProtocolError => "helper_protocol_error",
            Self::HelperTimedOut => "helper_timed_out",
            Self::HelperProcessFailed => "helper_process_failed",
            Self::HelperQuarantined => "helper_quarantined",
        }
    }

    /// 把线上字节转换为允许的错误码
    ///
    /// @param value 线上传输的错误码编号
    /// @return 已知错误码存在时返回对应枚举值
    fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::ClipboardUnavailable),
            2 => Some(Self::ClipboardReadFailed),
            3 => Some(Self::ClipboardWriteFailed),
            4 => Some(Self::ClipboardWriteOutcomeUnknown),
            5 => Some(Self::ClipboardSizeLimitExceeded),
            6 => Some(Self::ClipboardMetadataLimitExceeded),
            7 => Some(Self::ClipboardItemLimitExceeded),
            8 => Some(Self::ClipboardTypeLimitExceeded),
            9 => Some(Self::HelperProtocolError),
            10 => Some(Self::HelperTimedOut),
            11 => Some(Self::HelperProcessFailed),
            12 => Some(Self::HelperQuarantined),
            _ => None,
        }
    }

    /// 返回写入线上的稳定编号
    ///
    /// @return 错误码对应的线上字节
    const fn to_wire(self) -> u8 {
        self as u8
    }
}

/// helper 协议错误
///
/// 错误只包含稳定错误码和固定原因描述，不携带原始系统错误或剪切板正文
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperProtocolError {
    /// 稳定错误码
    code: HelperErrorCode,
    /// 固定原因标识
    reason: &'static str,
}

impl HelperProtocolError {
    /// 创建协议错误
    ///
    /// @param code 稳定错误码
    /// @param reason 固定原因标识
    /// @return 协议错误
    fn new(code: HelperErrorCode, reason: &'static str) -> Self {
        Self { code, reason }
    }

    /// 返回稳定错误码
    ///
    /// @return 错误码
    pub const fn code(self) -> HelperErrorCode {
        self.code
    }

    /// 返回固定原因标识
    ///
    /// @return 原因标识
    pub const fn reason(self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for HelperProtocolError {
    /// 格式化稳定错误码与原因标识
    ///
    /// @param formatter 目标格式化器
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.reason)
    }
}

impl std::error::Error for HelperProtocolError {}

/// helper 帧读取结果错误
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperReadError {
    /// 对端在帧边界正常关闭连接
    Closed,
    /// 帧头、长度或载荷违反协议
    Protocol(HelperProtocolError),
}

/// helper 协议消息
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperMessage {
    /// 父进程发起的协议握手
    Hello {
        /// 协议版本
        protocol_version: u16,
        /// helper 二进制版本描述
        binary_version: String,
    },
    /// helper 完成协议握手
    Ready {
        /// helper 接受的协议版本
        protocol_version: u16,
    },
    /// 请求平台能力快照
    GetCapabilities,
    /// 返回平台能力快照
    Capabilities {
        /// 剪切板读写是否可用
        clipboard_available: bool,
        /// 来源应用读取是否可用
        source_app_available: bool,
        /// AppKit 后端是否可用
        appkit_available: bool,
        /// 能力降级的稳定错误码
        error_code: Option<HelperErrorCode>,
    },
    /// 请求读取当前变化计数
    ProbeChangeCount,
    /// 返回当前变化计数
    ChangeCount {
        /// 当前剪切板变化计数
        value: u64,
    },
    /// 返回当前请求无法提供结果
    Unavailable {
        /// 稳定错误码
        code: HelperErrorCode,
    },
    /// 请求在指定变化版本下读取完整快照
    ReadSnapshot {
        /// 调用方预期读取的变化计数
        expected_count: u64,
    },
    /// 返回稳定且完整的剪切板快照
    Stable {
        /// 读取前后的稳定变化计数
        change_count: u64,
        /// 来源应用元数据
        source_app: Option<SourceApp>,
        /// 平台敏感状态
        sensitive: SensitiveState,
        /// 保留原始 item 边界的表示分组
        groups: Vec<Vec<ClipboardRepresentation>>,
    },
    /// 当前变化只包含不受支持的内容类型
    Unsupported {
        /// 已消费的变化计数
        change_count: u64,
    },
    /// 读取期间变化计数发生变化
    Stale {
        /// 最新观察到的变化计数
        current_count: u64,
    },
    /// helper 读取失败
    Failed {
        /// 稳定错误码
        code: HelperErrorCode,
        /// 失败前观察到的变化计数
        observed_count: Option<u64>,
    },
    /// 请求写回纯文本
    WriteText {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 要写回的纯文本
        text: String,
    },
    /// 请求写回多表示内容
    WriteRepresentations {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 写回模式
        mode: PasteMode,
        /// 保留原始 item 边界的表示分组
        groups: Vec<Vec<ClipboardRepresentation>>,
    },
    /// 确认写回成功并返回精确版本
    WriteConfirmed {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 写回前的变化计数
        before_count: u64,
        /// 写回后的变化计数
        after_count: u64,
        /// 实际使用的平台后端描述
        backend: String,
    },
    /// 写回明确失败
    WriteFailed {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 稳定错误码
        code: HelperErrorCode,
        /// 失败时观察到的变化计数
        observed_count: Option<u64>,
    },
    /// 请求 helper 关闭
    Shutdown,
    /// helper 确认即将关闭
    Closing,
}

impl HelperMessage {
    /// 返回消息对应的线上种类编号
    ///
    /// @return 稳定的消息种类编号
    const fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => KIND_HELLO,
            Self::Ready { .. } => KIND_READY,
            Self::GetCapabilities => KIND_GET_CAPABILITIES,
            Self::Capabilities { .. } => KIND_CAPABILITIES,
            Self::ProbeChangeCount => KIND_PROBE_CHANGE_COUNT,
            Self::ChangeCount { .. } => KIND_CHANGE_COUNT,
            Self::Unavailable { .. } => KIND_UNAVAILABLE,
            Self::ReadSnapshot { .. } => KIND_READ_SNAPSHOT,
            Self::Stable { .. } => KIND_STABLE,
            Self::Unsupported { .. } => KIND_UNSUPPORTED,
            Self::Stale { .. } => KIND_STALE,
            Self::Failed { .. } => KIND_FAILED,
            Self::WriteText { .. } => KIND_WRITE_TEXT,
            Self::WriteRepresentations { .. } => KIND_WRITE_REPRESENTATIONS,
            Self::WriteConfirmed { .. } => KIND_WRITE_CONFIRMED,
            Self::WriteFailed { .. } => KIND_WRITE_FAILED,
            Self::Shutdown => KIND_SHUTDOWN,
            Self::Closing => KIND_CLOSING,
        }
    }

    /// 判断消息是否属于父进程发往 helper 的请求
    ///
    /// @return 请求消息返回 `true`
    fn is_request(&self) -> bool {
        matches!(
            self,
            Self::Hello { .. }
                | Self::GetCapabilities
                | Self::ProbeChangeCount
                | Self::ReadSnapshot { .. }
                | Self::WriteText { .. }
                | Self::WriteRepresentations { .. }
                | Self::Shutdown
        )
    }
}

/// 带请求标识的 helper 帧
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperFrame {
    /// 严格串行匹配的请求标识
    pub request_id: u64,
    /// 帧承载的消息
    pub message: HelperMessage,
}

/// 编码或解码期间累计的预算状态
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Default)]
struct BudgetState {
    /// 已累计的内容字节数
    content_bytes: usize,
    /// 已累计的元数据字节数
    metadata_bytes: usize,
    /// 已累计的类型条目数
    type_entries: usize,
    /// 已累计的 item 分组数
    item_entries: usize,
}

impl BudgetState {
    /// 记录内容字节并检查对象大小上限
    ///
    /// @param bytes 新增内容字节数
    /// @return 未超限时返回 `Ok`
    /// @throws HelperProtocolError 超过内容上限时返回
    fn charge_content(&mut self, bytes: usize) -> Result<(), HelperProtocolError> {
        let next = self.content_bytes.checked_add(bytes).ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardSizeLimitExceeded,
                "content_length_overflow",
            )
        })?;
        if next > MAX_CLIPBOARD_OBJECT_BYTES {
            return Err(HelperProtocolError::new(
                HelperErrorCode::ClipboardSizeLimitExceeded,
                "content_size_limit_exceeded",
            ));
        }
        self.content_bytes = next;
        Ok(())
    }

    /// 记录元数据字节并检查元数据预算
    ///
    /// @param bytes 新增元数据字节数
    /// @return 未超限时返回 `Ok`
    /// @throws HelperProtocolError 超过元数据预算时返回
    fn charge_metadata(&mut self, bytes: usize) -> Result<(), HelperProtocolError> {
        let next = self.metadata_bytes.checked_add(bytes).ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardMetadataLimitExceeded,
                "metadata_length_overflow",
            )
        })?;
        if next > HELPER_MAX_METADATA_BYTES {
            return Err(HelperProtocolError::new(
                HelperErrorCode::ClipboardMetadataLimitExceeded,
                "metadata_size_limit_exceeded",
            ));
        }
        self.metadata_bytes = next;
        Ok(())
    }

    /// 记录一个类型条目并检查类型数量上限
    ///
    /// @return 未超限时返回 `Ok`
    /// @throws HelperProtocolError 超过类型数量上限时返回
    fn charge_type(&mut self) -> Result<(), HelperProtocolError> {
        let next = self.type_entries.checked_add(1).ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardTypeLimitExceeded,
                "type_count_overflow",
            )
        })?;
        if next > HELPER_MAX_TYPE_ENTRIES {
            return Err(HelperProtocolError::new(
                HelperErrorCode::ClipboardTypeLimitExceeded,
                "type_entry_limit_exceeded",
            ));
        }
        self.type_entries = next;
        Ok(())
    }

    /// 记录一个 item 分组并检查 item 数量上限
    ///
    /// @return 未超限时返回 `Ok`
    /// @throws HelperProtocolError 超过 item 数量上限时返回
    fn charge_item(&mut self) -> Result<(), HelperProtocolError> {
        let next = self.item_entries.checked_add(1).ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardItemLimitExceeded,
                "item_count_overflow",
            )
        })?;
        if next > HELPER_MAX_ITEM_ENTRIES {
            return Err(HelperProtocolError::new(
                HelperErrorCode::ClipboardItemLimitExceeded,
                "item_entry_limit_exceeded",
            ));
        }
        self.item_entries = next;
        Ok(())
    }
}

/// 把消息编码为受预算约束的载荷
///
/// @author LumaClip Contributors
/// @since 2026-12-27
struct PayloadEncoder {
    /// 已编码的载荷字节
    bytes: Vec<u8>,
    /// 编码期间累计的预算状态
    budget: BudgetState,
}

impl PayloadEncoder {
    /// 创建空载荷编码器
    ///
    /// @return 编码器
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            budget: BudgetState::default(),
        }
    }

    /// 预留写入空间并写入字节切片
    ///
    /// @param bytes 待写入字节
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), HelperProtocolError> {
        self.bytes.try_reserve(bytes.len()).map_err(|_| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "allocation_failed")
        })?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// 写入一个无符号字节
    ///
    /// @param value 待写入字节
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_u8(&mut self, value: u8) -> Result<(), HelperProtocolError> {
        self.push_bytes(&[value])
    }

    /// 写入一个小端无符号 16 位整数
    ///
    /// @param value 待写入整数
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_u16(&mut self, value: u16) -> Result<(), HelperProtocolError> {
        self.push_bytes(&value.to_le_bytes())
    }

    /// 写入一个小端无符号 32 位整数
    ///
    /// @param value 待写入整数
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_u32(&mut self, value: u32) -> Result<(), HelperProtocolError> {
        self.push_bytes(&value.to_le_bytes())
    }

    /// 写入一个小端无符号 64 位整数
    ///
    /// @param value 待写入整数
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_u64(&mut self, value: u64) -> Result<(), HelperProtocolError> {
        self.push_bytes(&value.to_le_bytes())
    }

    /// 写入布尔值
    ///
    /// @param value 布尔值
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_bool(&mut self, value: bool) -> Result<(), HelperProtocolError> {
        self.write_u8(u8::from(value))
    }

    /// 写入带元数据预算检查的字符串
    ///
    /// @param value 字符串
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 元数据超限或分配失败时返回
    fn write_metadata_string(&mut self, value: &str) -> Result<(), HelperProtocolError> {
        let length = u32::try_from(value.len()).map_err(|_| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardMetadataLimitExceeded,
                "metadata_string_too_long",
            )
        })?;
        self.budget.charge_metadata(LENGTH_PREFIX_BYTES)?;
        self.budget.charge_metadata(value.len())?;
        self.write_u32(length)?;
        self.push_bytes(value.as_bytes())
    }

    /// 写入带内容预算检查的字符串
    ///
    /// @param value 字符串
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 内容超限或分配失败时返回
    fn write_content_string(&mut self, value: &str) -> Result<(), HelperProtocolError> {
        let length = u32::try_from(value.len()).map_err(|_| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardSizeLimitExceeded,
                "content_string_too_long",
            )
        })?;
        self.budget.charge_metadata(LENGTH_PREFIX_BYTES)?;
        self.budget.charge_content(value.len())?;
        self.write_u32(length)?;
        self.push_bytes(value.as_bytes())
    }

    /// 写入带内容预算检查的字节数组
    ///
    /// @param value 字节切片
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 内容超限或分配失败时返回
    fn write_content_bytes(&mut self, value: &[u8]) -> Result<(), HelperProtocolError> {
        let length = u32::try_from(value.len()).map_err(|_| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardSizeLimitExceeded,
                "content_bytes_too_long",
            )
        })?;
        self.budget.charge_metadata(LENGTH_PREFIX_BYTES)?;
        self.budget.charge_content(value.len())?;
        self.write_u32(length)?;
        self.push_bytes(value)
    }

    /// 写入可选元数据字符串
    ///
    /// @param value 可选字符串
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 元数据超限或分配失败时返回
    fn write_optional_metadata_string(
        &mut self,
        value: Option<&str>,
    ) -> Result<(), HelperProtocolError> {
        match value {
            Some(value) => {
                self.write_u8(1)?;
                self.write_metadata_string(value)
            }
            None => self.write_u8(0),
        }
    }

    /// 写入可选错误码
    ///
    /// @param value 可选错误码
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_optional_error_code(
        &mut self,
        value: Option<HelperErrorCode>,
    ) -> Result<(), HelperProtocolError> {
        match value {
            Some(code) => {
                self.write_u8(1)?;
                self.write_u8(code.to_wire())
            }
            None => self.write_u8(0),
        }
    }

    /// 写入可选变化计数
    ///
    /// @param value 可选计数
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 分配失败时返回
    fn write_optional_count(&mut self, value: Option<u64>) -> Result<(), HelperProtocolError> {
        match value {
            Some(value) => {
                self.write_u8(1)?;
                self.write_u64(value)
            }
            None => self.write_u8(0),
        }
    }

    /// 写入可选来源应用元数据
    ///
    /// @param value 可选来源应用
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 元数据超限或分配失败时返回
    fn write_optional_source_app(
        &mut self,
        value: Option<&SourceApp>,
    ) -> Result<(), HelperProtocolError> {
        match value {
            Some(source_app) => {
                self.write_u8(1)?;
                self.write_metadata_string(&source_app.process_name)?;
                self.write_optional_metadata_string(source_app.display_name.as_deref())
            }
            None => self.write_u8(0),
        }
    }

    /// 写入单个内容表示
    ///
    /// @param representation 内容表示
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 预算超限、字段非法或分配失败时返回
    fn write_representation(
        &mut self,
        representation: &ClipboardRepresentation,
    ) -> Result<(), HelperProtocolError> {
        self.budget.charge_type()?;
        self.budget.charge_metadata(CONTAINER_METADATA_BYTES)?;
        match representation {
            ClipboardRepresentation::PlainText(text) => {
                self.write_u8(1)?;
                self.write_content_string(text)
            }
            ClipboardRepresentation::Html(html) => {
                self.write_u8(2)?;
                self.write_content_string(html)
            }
            ClipboardRepresentation::RichText { mime_type, data } => {
                if mime_type.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_mime_type",
                    ));
                }
                self.write_u8(3)?;
                self.write_metadata_string(mime_type)?;
                self.write_content_bytes(data)
            }
            ClipboardRepresentation::Image { mime_type, data } => {
                if mime_type.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_mime_type",
                    ));
                }
                self.write_u8(4)?;
                self.write_metadata_string(mime_type)?;
                self.write_content_bytes(data)
            }
            ClipboardRepresentation::File {
                name,
                mime_type,
                uri,
            } => {
                if name.is_empty() || uri.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_file_field",
                    ));
                }
                if matches!(mime_type.as_deref(), Some(value) if value.is_empty()) {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_mime_type",
                    ));
                }
                self.write_u8(5)?;
                self.write_content_string(name)?;
                self.write_optional_metadata_string(mime_type.as_deref())?;
                self.write_content_string(uri)
            }
            ClipboardRepresentation::Uri { uri } => {
                if uri.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_uri",
                    ));
                }
                self.write_u8(6)?;
                self.write_content_string(uri)
            }
        }
    }

    /// 写入保留 item 边界的表示分组
    ///
    /// @param groups 表示分组
    /// @param allow_empty 是否允许没有内容的分组列表
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperProtocolError 数量超限、空正文或分配失败时返回
    fn write_groups(
        &mut self,
        groups: &[Vec<ClipboardRepresentation>],
        allow_empty: bool,
    ) -> Result<(), HelperProtocolError> {
        if !allow_empty && groups.is_empty() {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "empty_body",
            ));
        }
        let group_count = u32::try_from(groups.len()).map_err(|_| {
            HelperProtocolError::new(
                HelperErrorCode::ClipboardItemLimitExceeded,
                "item_count_too_large",
            )
        })?;
        self.write_u32(group_count)?;
        let content_before = self.budget.content_bytes;
        for group in groups {
            self.budget.charge_item()?;
            self.budget.charge_metadata(CONTAINER_METADATA_BYTES)?;
            if group.is_empty() {
                return Err(HelperProtocolError::new(
                    HelperErrorCode::HelperProtocolError,
                    "empty_item_group",
                ));
            }
            let representation_count = u32::try_from(group.len()).map_err(|_| {
                HelperProtocolError::new(
                    HelperErrorCode::ClipboardTypeLimitExceeded,
                    "type_count_too_large",
                )
            })?;
            self.write_u32(representation_count)?;
            for representation in group {
                self.write_representation(representation)?;
            }
        }
        if !allow_empty && self.budget.content_bytes == content_before {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "empty_body",
            ));
        }
        Ok(())
    }

    /// 编码任意协议消息
    ///
    /// @param message 待编码消息
    /// @return 编码后的载荷字节
    /// @throws HelperProtocolError 消息字段非法、预算超限或分配失败时返回
    fn encode_message(mut self, message: &HelperMessage) -> Result<Vec<u8>, HelperProtocolError> {
        match message {
            HelperMessage::Hello {
                protocol_version,
                binary_version,
            } => {
                if binary_version.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_binary_version",
                    ));
                }
                self.write_u16(*protocol_version)?;
                self.write_metadata_string(binary_version)?;
            }
            HelperMessage::Ready { protocol_version } => {
                self.write_u16(*protocol_version)?;
            }
            HelperMessage::GetCapabilities => {}
            HelperMessage::Capabilities {
                clipboard_available,
                source_app_available,
                appkit_available,
                error_code,
            } => {
                self.write_bool(*clipboard_available)?;
                self.write_bool(*source_app_available)?;
                self.write_bool(*appkit_available)?;
                self.write_optional_error_code(*error_code)?;
            }
            HelperMessage::ProbeChangeCount => {}
            HelperMessage::ChangeCount { value } => {
                self.write_u64(*value)?;
            }
            HelperMessage::Unavailable { code } => {
                self.write_u8(code.to_wire())?;
            }
            HelperMessage::ReadSnapshot { expected_count } => {
                self.write_u64(*expected_count)?;
            }
            HelperMessage::Stable {
                change_count,
                source_app,
                sensitive,
                groups,
            } => {
                self.write_u64(*change_count)?;
                self.write_optional_source_app(source_app.as_ref())?;
                self.write_u8(encode_sensitive_state(*sensitive))?;
                self.write_groups(groups, false)?;
            }
            HelperMessage::Unsupported { change_count } => {
                self.write_u64(*change_count)?;
            }
            HelperMessage::Stale { current_count } => {
                self.write_u64(*current_count)?;
            }
            HelperMessage::Failed {
                code,
                observed_count,
            } => {
                self.write_u8(code.to_wire())?;
                self.write_optional_count(*observed_count)?;
            }
            HelperMessage::WriteText { write_id, text } => {
                if text.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_body",
                    ));
                }
                self.write_u64(*write_id)?;
                self.write_content_string(text)?;
            }
            HelperMessage::WriteRepresentations {
                write_id,
                mode,
                groups,
            } => {
                self.write_u64(*write_id)?;
                self.write_u8(encode_paste_mode(*mode))?;
                self.write_groups(groups, false)?;
            }
            HelperMessage::WriteConfirmed {
                write_id,
                before_count,
                after_count,
                backend,
            } => {
                if backend.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_backend",
                    ));
                }
                self.write_u64(*write_id)?;
                self.write_u64(*before_count)?;
                self.write_u64(*after_count)?;
                self.write_metadata_string(backend)?;
            }
            HelperMessage::WriteFailed {
                write_id,
                code,
                observed_count,
            } => {
                self.write_u64(*write_id)?;
                self.write_u8(code.to_wire())?;
                self.write_optional_count(*observed_count)?;
            }
            HelperMessage::Shutdown | HelperMessage::Closing => {}
        }
        if self.bytes.len() > HELPER_MAX_WIRE_PAYLOAD_BYTES {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "wire_frame_too_large",
            ));
        }
        Ok(self.bytes)
    }
}

/// 在预算约束下解码消息载荷
///
/// @author LumaClip Contributors
/// @since 2026-12-27
struct PayloadDecoder<'a> {
    /// 待解码载荷
    bytes: &'a [u8],
    /// 当前读取位置
    cursor: usize,
    /// 解码期间累计的预算状态
    budget: BudgetState,
}

impl<'a> PayloadDecoder<'a> {
    /// 创建载荷解码器
    ///
    /// @param bytes 完整载荷字节
    /// @return 载荷解码器
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            cursor: 0,
            budget: BudgetState::default(),
        }
    }

    /// 返回尚未读取的字节数
    ///
    /// @return 剩余字节数
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.cursor)
    }

    /// 读取固定长度字节切片
    ///
    /// @param length 需要的字节数
    /// @return 读取到的切片
    /// @throws HelperProtocolError 载荷不足时返回
    fn read_exact(&mut self, length: usize) -> Result<&'a [u8], HelperProtocolError> {
        let end = self.cursor.checked_add(length).ok_or_else(|| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "cursor_overflow")
        })?;
        if end > self.bytes.len() {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "truncated_payload",
            ));
        }
        let slice = &self.bytes[self.cursor..end];
        self.cursor = end;
        Ok(slice)
    }

    /// 读取一个无符号字节
    ///
    /// @return 读取到的字节
    /// @throws HelperProtocolError 载荷不足时返回
    fn read_u8(&mut self) -> Result<u8, HelperProtocolError> {
        Ok(self.read_exact(1)?[0])
    }

    /// 读取一个小端无符号 16 位整数
    ///
    /// @return 读取到的整数
    /// @throws HelperProtocolError 载荷不足时返回
    fn read_u16(&mut self) -> Result<u16, HelperProtocolError> {
        let bytes = self.read_exact(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    /// 读取一个小端无符号 32 位整数
    ///
    /// @return 读取到的整数
    /// @throws HelperProtocolError 载荷不足时返回
    fn read_u32(&mut self) -> Result<u32, HelperProtocolError> {
        let bytes = self.read_exact(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// 读取一个小端无符号 64 位整数
    ///
    /// @return 读取到的整数
    /// @throws HelperProtocolError 载荷不足时返回
    fn read_u64(&mut self) -> Result<u64, HelperProtocolError> {
        let bytes = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    /// 读取严格编码的布尔值
    ///
    /// @return 读取到的布尔值
    /// @throws HelperProtocolError 取值不是 0 或 1 时返回
    fn read_bool(&mut self) -> Result<bool, HelperProtocolError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "invalid_boolean",
            )),
        }
    }

    /// 读取带长度上限与元数据预算检查的字符串
    ///
    /// @return 读取到的字符串
    /// @throws HelperProtocolError 长度非法、UTF-8 非法、预算超限或分配失败时返回
    fn read_metadata_string(&mut self) -> Result<String, HelperProtocolError> {
        self.read_string_with_budget(true)
    }

    /// 读取带内容预算检查的字符串
    ///
    /// @return 读取到的字符串
    /// @throws HelperProtocolError 长度非法、UTF-8 非法、预算超限或分配失败时返回
    fn read_content_string(&mut self) -> Result<String, HelperProtocolError> {
        self.read_string_with_budget(false)
    }

    /// 读取字符串并按指定预算类别计费
    ///
    /// @param metadata 是否按元数据计费
    /// @return 读取到的字符串
    /// @throws HelperProtocolError 长度非法、UTF-8 非法、预算超限或分配失败时返回
    fn read_string_with_budget(&mut self, metadata: bool) -> Result<String, HelperProtocolError> {
        let length = self.read_u32()? as usize;
        if length > self.remaining() {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "truncated_string",
            ));
        }
        self.budget.charge_metadata(LENGTH_PREFIX_BYTES)?;
        if metadata {
            self.budget.charge_metadata(length)?;
        } else {
            self.budget.charge_content(length)?;
        }
        let raw = self.read_exact(length)?;
        let value = std::str::from_utf8(raw).map_err(|_| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "invalid_utf8")
        })?;
        let mut output = String::new();
        output.try_reserve_exact(length).map_err(|_| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "allocation_failed")
        })?;
        output.push_str(value);
        Ok(output)
    }

    /// 读取带长度与内容预算检查的字节数组
    ///
    /// @return 读取到的字节数组
    /// @throws HelperProtocolError 长度非法、预算超限或分配失败时返回
    fn read_content_bytes(&mut self) -> Result<Vec<u8>, HelperProtocolError> {
        let length = self.read_u32()? as usize;
        if length > self.remaining() {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "truncated_bytes",
            ));
        }
        self.budget.charge_metadata(LENGTH_PREFIX_BYTES)?;
        self.budget.charge_content(length)?;
        let raw = self.read_exact(length)?;
        let mut output = Vec::new();
        output.try_reserve_exact(length).map_err(|_| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "allocation_failed")
        })?;
        output.extend_from_slice(raw);
        Ok(output)
    }

    /// 读取可选元数据字符串
    ///
    /// @return 可选字符串
    /// @throws HelperProtocolError 标签非法或字符串非法时返回
    fn read_optional_metadata_string(&mut self) -> Result<Option<String>, HelperProtocolError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_metadata_string()?)),
            _ => Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "invalid_optional_tag",
            )),
        }
    }

    /// 读取可选错误码
    ///
    /// @return 可选错误码
    /// @throws HelperProtocolError 标签非法或错误码未知时返回
    fn read_optional_error_code(&mut self) -> Result<Option<HelperErrorCode>, HelperProtocolError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => {
                let value = self.read_u8()?;
                HelperErrorCode::from_wire(value).map(Some).ok_or_else(|| {
                    HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "unknown_error_code",
                    )
                })
            }
            _ => Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "invalid_optional_tag",
            )),
        }
    }

    /// 读取必填错误码
    ///
    /// @return 错误码
    /// @throws HelperProtocolError 错误码未知时返回
    fn read_error_code(&mut self) -> Result<HelperErrorCode, HelperProtocolError> {
        let value = self.read_u8()?;
        HelperErrorCode::from_wire(value).ok_or_else(|| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "unknown_error_code")
        })
    }

    /// 读取可选变化计数
    ///
    /// @return 可选变化计数
    /// @throws HelperProtocolError 标签非法时返回
    fn read_optional_count(&mut self) -> Result<Option<u64>, HelperProtocolError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_u64()?)),
            _ => Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "invalid_optional_tag",
            )),
        }
    }

    /// 读取可选来源应用元数据
    ///
    /// @return 可选来源应用
    /// @throws HelperProtocolError 标签非法或字段非法时返回
    fn read_optional_source_app(&mut self) -> Result<Option<SourceApp>, HelperProtocolError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => {
                let process_name = self.read_metadata_string()?;
                if process_name.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_source_process_name",
                    ));
                }
                let display_name = self.read_optional_metadata_string()?;
                Ok(Some(SourceApp {
                    process_name,
                    display_name,
                }))
            }
            _ => Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "invalid_optional_tag",
            )),
        }
    }

    /// 读取单个内容表示
    ///
    /// @return 内容表示
    /// @throws HelperProtocolError 类型标签非法、字段非法或预算超限时返回
    fn read_representation(&mut self) -> Result<ClipboardRepresentation, HelperProtocolError> {
        self.budget.charge_type()?;
        self.budget.charge_metadata(CONTAINER_METADATA_BYTES)?;
        match self.read_u8()? {
            1 => Ok(ClipboardRepresentation::PlainText(
                self.read_content_string()?,
            )),
            2 => Ok(ClipboardRepresentation::Html(self.read_content_string()?)),
            3 => {
                let mime_type = self.read_metadata_string()?;
                if mime_type.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_mime_type",
                    ));
                }
                let data = self.read_content_bytes()?;
                Ok(ClipboardRepresentation::RichText { mime_type, data })
            }
            4 => {
                let mime_type = self.read_metadata_string()?;
                if mime_type.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_mime_type",
                    ));
                }
                let data = self.read_content_bytes()?;
                Ok(ClipboardRepresentation::Image { mime_type, data })
            }
            5 => {
                let name = self.read_content_string()?;
                let mime_type = self.read_optional_metadata_string()?;
                let uri = self.read_content_string()?;
                if name.is_empty() || uri.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_file_field",
                    ));
                }
                if matches!(mime_type.as_deref(), Some(value) if value.is_empty()) {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_mime_type",
                    ));
                }
                Ok(ClipboardRepresentation::File {
                    name,
                    mime_type,
                    uri,
                })
            }
            6 => {
                let uri = self.read_content_string()?;
                if uri.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_uri",
                    ));
                }
                Ok(ClipboardRepresentation::Uri { uri })
            }
            _ => Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "unknown_representation_kind",
            )),
        }
    }

    /// 读取保留 item 边界的表示分组
    ///
    /// @param allow_empty 是否允许没有内容的分组列表
    /// @return 表示分组
    /// @throws HelperProtocolError 数量超限、空正文或字段非法时返回
    fn read_groups(
        &mut self,
        allow_empty: bool,
    ) -> Result<Vec<Vec<ClipboardRepresentation>>, HelperProtocolError> {
        let group_count = self.read_u32()? as usize;
        if group_count > HELPER_MAX_ITEM_ENTRIES {
            return Err(HelperProtocolError::new(
                HelperErrorCode::ClipboardItemLimitExceeded,
                "item_entry_limit_exceeded",
            ));
        }
        if !allow_empty && group_count == 0 {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "empty_body",
            ));
        }
        if group_count > self.remaining() / 4 {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "truncated_item_groups",
            ));
        }
        let mut groups = Vec::new();
        groups.try_reserve_exact(group_count).map_err(|_| {
            HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "allocation_failed")
        })?;
        let content_before = self.budget.content_bytes;
        for _ in 0..group_count {
            self.budget.charge_item()?;
            self.budget.charge_metadata(CONTAINER_METADATA_BYTES)?;
            let representation_count = self.read_u32()? as usize;
            if representation_count > HELPER_MAX_TYPE_ENTRIES {
                return Err(HelperProtocolError::new(
                    HelperErrorCode::ClipboardTypeLimitExceeded,
                    "type_entry_limit_exceeded",
                ));
            }
            if representation_count == 0 {
                return Err(HelperProtocolError::new(
                    HelperErrorCode::HelperProtocolError,
                    "empty_item_group",
                ));
            }
            if representation_count > self.remaining() {
                return Err(HelperProtocolError::new(
                    HelperErrorCode::HelperProtocolError,
                    "truncated_representations",
                ));
            }
            let mut group = Vec::new();
            group.try_reserve_exact(representation_count).map_err(|_| {
                HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "allocation_failed")
            })?;
            for _ in 0..representation_count {
                group.push(self.read_representation()?);
            }
            groups.push(group);
        }
        if !allow_empty && self.budget.content_bytes == content_before {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "empty_body",
            ));
        }
        Ok(groups)
    }

    /// 按消息种类解码完整载荷
    ///
    /// @param kind 帧头声明的消息种类
    /// @return 解码后的协议消息
    /// @throws HelperProtocolError 种类不匹配、字段非法或存在尾随字节时返回
    fn decode_message(mut self, kind: u8) -> Result<HelperMessage, HelperProtocolError> {
        let message = match kind {
            KIND_HELLO => {
                let protocol_version = self.read_u16()?;
                let binary_version = self.read_metadata_string()?;
                if binary_version.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_binary_version",
                    ));
                }
                HelperMessage::Hello {
                    protocol_version,
                    binary_version,
                }
            }
            KIND_READY => HelperMessage::Ready {
                protocol_version: self.read_u16()?,
            },
            KIND_GET_CAPABILITIES => HelperMessage::GetCapabilities,
            KIND_CAPABILITIES => HelperMessage::Capabilities {
                clipboard_available: self.read_bool()?,
                source_app_available: self.read_bool()?,
                appkit_available: self.read_bool()?,
                error_code: self.read_optional_error_code()?,
            },
            KIND_PROBE_CHANGE_COUNT => HelperMessage::ProbeChangeCount,
            KIND_CHANGE_COUNT => HelperMessage::ChangeCount {
                value: self.read_u64()?,
            },
            KIND_UNAVAILABLE => HelperMessage::Unavailable {
                code: self.read_error_code()?,
            },
            KIND_READ_SNAPSHOT => HelperMessage::ReadSnapshot {
                expected_count: self.read_u64()?,
            },
            KIND_STABLE => {
                let change_count = self.read_u64()?;
                let source_app = self.read_optional_source_app()?;
                let sensitive = decode_sensitive_state(self.read_u8()?)?;
                let groups = self.read_groups(false)?;
                HelperMessage::Stable {
                    change_count,
                    source_app,
                    sensitive,
                    groups,
                }
            }
            KIND_UNSUPPORTED => HelperMessage::Unsupported {
                change_count: self.read_u64()?,
            },
            KIND_STALE => HelperMessage::Stale {
                current_count: self.read_u64()?,
            },
            KIND_FAILED => HelperMessage::Failed {
                code: self.read_error_code()?,
                observed_count: self.read_optional_count()?,
            },
            KIND_WRITE_TEXT => {
                let write_id = self.read_u64()?;
                let text = self.read_content_string()?;
                if text.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_body",
                    ));
                }
                HelperMessage::WriteText { write_id, text }
            }
            KIND_WRITE_REPRESENTATIONS => {
                let write_id = self.read_u64()?;
                let mode = decode_paste_mode(self.read_u8()?)?;
                let groups = self.read_groups(false)?;
                HelperMessage::WriteRepresentations {
                    write_id,
                    mode,
                    groups,
                }
            }
            KIND_WRITE_CONFIRMED => {
                let write_id = self.read_u64()?;
                let before_count = self.read_u64()?;
                let after_count = self.read_u64()?;
                let backend = self.read_metadata_string()?;
                if backend.is_empty() {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "empty_backend",
                    ));
                }
                HelperMessage::WriteConfirmed {
                    write_id,
                    before_count,
                    after_count,
                    backend,
                }
            }
            KIND_WRITE_FAILED => HelperMessage::WriteFailed {
                write_id: self.read_u64()?,
                code: self.read_error_code()?,
                observed_count: self.read_optional_count()?,
            },
            KIND_SHUTDOWN => HelperMessage::Shutdown,
            KIND_CLOSING => HelperMessage::Closing,
            _ => {
                return Err(HelperProtocolError::new(
                    HelperErrorCode::HelperProtocolError,
                    "unknown_kind",
                ));
            }
        };
        if self.remaining() != 0 {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "trailing_payload_bytes",
            ));
        }
        Ok(message)
    }
}

/// 把敏感状态编码为线上字节
///
/// @param state 敏感状态
/// @return 稳定的线上字节
fn encode_sensitive_state(state: SensitiveState) -> u8 {
    match state {
        SensitiveState::Normal => 0,
        SensitiveState::Excluded => 1,
        SensitiveState::PendingReview => 2,
    }
}

/// 解码敏感状态
///
/// @param value 线上字节
/// @return 敏感状态
/// @throws HelperProtocolError 取值未知时返回
fn decode_sensitive_state(value: u8) -> Result<SensitiveState, HelperProtocolError> {
    match value {
        0 => Ok(SensitiveState::Normal),
        1 => Ok(SensitiveState::Excluded),
        2 => Ok(SensitiveState::PendingReview),
        _ => Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "unknown_sensitive_state",
        )),
    }
}

/// 把写回模式编码为线上字节
///
/// @param mode 写回模式
/// @return 稳定的线上字节
fn encode_paste_mode(mode: PasteMode) -> u8 {
    match mode {
        PasteMode::Default => 0,
        PasteMode::PlainText => 1,
    }
}

/// 解码写回模式
///
/// @param value 线上字节
/// @return 写回模式
/// @throws HelperProtocolError 取值未知时返回
fn decode_paste_mode(value: u8) -> Result<PasteMode, HelperProtocolError> {
    match value {
        0 => Ok(PasteMode::Default),
        1 => Ok(PasteMode::PlainText),
        _ => Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "unknown_paste_mode",
        )),
    }
}

/// 编码完整 helper 帧
///
/// @param frame 待编码帧
/// @return 完整帧字节
/// @throws HelperProtocolError 消息非法、预算超限或分配失败时返回
pub fn encode_frame(frame: &HelperFrame) -> Result<Vec<u8>, HelperProtocolError> {
    let payload = PayloadEncoder::new().encode_message(&frame.message)?;
    let payload_length = u32::try_from(payload.len()).map_err(|_| {
        HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "wire_payload_too_large",
        )
    })?;
    let total_length = HELPER_FRAME_HEADER_BYTES
        .checked_add(payload.len())
        .ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "wire_frame_length_overflow",
            )
        })?;
    if total_length > HELPER_MAX_WIRE_FRAME_BYTES {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "wire_frame_too_large",
        ));
    }
    let mut frame_bytes = Vec::new();
    frame_bytes.try_reserve_exact(total_length).map_err(|_| {
        HelperProtocolError::new(HelperErrorCode::HelperProtocolError, "allocation_failed")
    })?;
    frame_bytes.extend_from_slice(&HELPER_FRAME_MAGIC);
    frame_bytes.extend_from_slice(&HELPER_PROTOCOL_VERSION.to_le_bytes());
    frame_bytes.push(frame.message.kind());
    frame_bytes.push(0);
    frame_bytes.extend_from_slice(&frame.request_id.to_le_bytes());
    frame_bytes.extend_from_slice(&payload_length.to_le_bytes());
    frame_bytes.extend_from_slice(&payload);
    Ok(frame_bytes)
}

/// 校验并解析帧头
///
/// @param header 固定长度帧头
/// @return 消息种类、请求标识与载荷长度
/// @throws HelperProtocolError 魔数、版本、标志、种类或长度非法时返回
fn decode_header(header: &[u8]) -> Result<(u8, u64, usize), HelperProtocolError> {
    if header.len() != HELPER_FRAME_HEADER_BYTES {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "truncated_header",
        ));
    }
    if header[0..4] != HELPER_FRAME_MAGIC {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "invalid_magic",
        ));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != HELPER_PROTOCOL_VERSION {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "unsupported_protocol_version",
        ));
    }
    let kind = header[6];
    if !is_known_kind(kind) {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "unknown_kind",
        ));
    }
    if header[7] != 0 {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "unsupported_flags",
        ));
    }
    let request_id = u64::from_le_bytes([
        header[8], header[9], header[10], header[11], header[12], header[13], header[14],
        header[15],
    ]);
    let payload_length =
        u32::from_le_bytes([header[16], header[17], header[18], header[19]]) as usize;
    if payload_length > HELPER_MAX_WIRE_PAYLOAD_BYTES {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "wire_frame_too_large",
        ));
    }
    let total_length = HELPER_FRAME_HEADER_BYTES
        .checked_add(payload_length)
        .ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "wire_frame_length_overflow",
            )
        })?;
    if total_length > HELPER_MAX_WIRE_FRAME_BYTES {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "wire_frame_too_large",
        ));
    }
    Ok((kind, request_id, payload_length))
}

/// 判断帧头中的消息种类是否已知
///
/// @param kind 消息种类编号
/// @return 已知种类返回 `true`
const fn is_known_kind(kind: u8) -> bool {
    matches!(
        kind,
        KIND_HELLO
            | KIND_READY
            | KIND_GET_CAPABILITIES
            | KIND_CAPABILITIES
            | KIND_PROBE_CHANGE_COUNT
            | KIND_CHANGE_COUNT
            | KIND_UNAVAILABLE
            | KIND_READ_SNAPSHOT
            | KIND_STABLE
            | KIND_UNSUPPORTED
            | KIND_STALE
            | KIND_FAILED
            | KIND_WRITE_TEXT
            | KIND_WRITE_REPRESENTATIONS
            | KIND_WRITE_CONFIRMED
            | KIND_WRITE_FAILED
            | KIND_SHUTDOWN
            | KIND_CLOSING
    )
}

/// 解码完整 helper 帧
///
/// @param bytes 完整帧字节
/// @return 解码后的帧
/// @throws HelperProtocolError 帧头、长度、载荷或尾随字节非法时返回
pub fn decode_frame(bytes: &[u8]) -> Result<HelperFrame, HelperProtocolError> {
    if bytes.len() < HELPER_FRAME_HEADER_BYTES {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "truncated_header",
        ));
    }
    let (kind, request_id, payload_length) = decode_header(&bytes[..HELPER_FRAME_HEADER_BYTES])?;
    let total_length = HELPER_FRAME_HEADER_BYTES
        .checked_add(payload_length)
        .ok_or_else(|| {
            HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "wire_frame_length_overflow",
            )
        })?;
    if total_length > HELPER_MAX_WIRE_FRAME_BYTES {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "wire_frame_too_large",
        ));
    }
    if bytes.len() < total_length {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "truncated_payload",
        ));
    }
    if bytes.len() > total_length {
        return Err(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "trailing_frame_bytes",
        ));
    }
    let message = PayloadDecoder::new(&bytes[HELPER_FRAME_HEADER_BYTES..total_length])
        .decode_message(kind)?;
    Ok(HelperFrame {
        request_id,
        message,
    })
}

/// 从字节流读取一帧
///
/// 读取固定帧头后才按声明长度分配载荷，任何截断或超长输入都按协议错误返回
///
/// @param reader 输入流
/// @return 解码后的帧
/// @throws HelperReadError 在帧边界关闭或协议非法时返回
pub fn read_frame<R: Read>(reader: &mut R) -> Result<HelperFrame, HelperReadError> {
    let mut first = [0u8; 1];
    match reader.read(&mut first) {
        Ok(0) => return Err(HelperReadError::Closed),
        Ok(_) => {}
        Err(_) => {
            return Err(HelperReadError::Protocol(HelperProtocolError::new(
                HelperErrorCode::HelperProcessFailed,
                "input_read_failed",
            )));
        }
    }
    let mut header = [0u8; HELPER_FRAME_HEADER_BYTES];
    header[0] = first[0];
    reader.read_exact(&mut header[1..]).map_err(|_| {
        HelperReadError::Protocol(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "truncated_header",
        ))
    })?;
    let (kind, request_id, payload_length) =
        decode_header(&header).map_err(HelperReadError::Protocol)?;
    let mut payload = Vec::new();
    payload.try_reserve_exact(payload_length).map_err(|_| {
        HelperReadError::Protocol(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "allocation_failed",
        ))
    })?;
    payload.resize(payload_length, 0);
    reader.read_exact(&mut payload).map_err(|_| {
        HelperReadError::Protocol(HelperProtocolError::new(
            HelperErrorCode::HelperProtocolError,
            "truncated_payload",
        ))
    })?;
    let message = PayloadDecoder::new(&payload)
        .decode_message(kind)
        .map_err(HelperReadError::Protocol)?;
    Ok(HelperFrame {
        request_id,
        message,
    })
}

/// 向字节流写入一帧并刷新
///
/// @param writer 输出流
/// @param frame 待写入帧
/// @return 写入成功时返回 `Ok`
/// @throws HelperProtocolError 编码失败或输出写入失败时返回
pub fn write_frame<W: Write>(
    writer: &mut W,
    frame: &HelperFrame,
) -> Result<(), HelperProtocolError> {
    let bytes = encode_frame(frame)?;
    writer.write_all(&bytes).map_err(|_| {
        HelperProtocolError::new(HelperErrorCode::HelperProcessFailed, "output_write_failed")
    })?;
    writer.flush().map_err(|_| {
        HelperProtocolError::new(HelperErrorCode::HelperProcessFailed, "output_flush_failed")
    })
}

/// helper 输入线程投递给主线程的事件
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Debug)]
enum HelperInputEvent {
    /// 完整协议帧
    Frame(HelperFrame),
    /// 输入在帧边界关闭
    Closed,
    /// 输入违反线协议
    Protocol(HelperProtocolError),
}

/// helper 主线程使用的剪切板后端抽象
///
/// @author LumaClip Contributors
/// @since 2026-12-28
trait HelperBackend {
    /// 返回当前平台能力快照
    ///
    /// @return helper 能力快照
    fn capabilities(&mut self) -> HelperCapabilities;

    /// 探测当前剪切板变化计数
    ///
    /// @return 变化计数或稳定不可用错误码
    fn probe_change_count(&mut self) -> HelperProbeOutcome;

    /// 在调用方预期变化计数下读取完整快照
    ///
    /// @param expected_count 调用方预期读取的变化计数
    /// @return 稳定、未支持、过期或失败结果
    fn read_snapshot(&mut self, expected_count: u64) -> HelperReadOutcome;

    /// 写回纯文本并确认精确版本
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param text 待写回纯文本
    /// @return 写回确认或失败结果
    fn write_text(&mut self, write_id: u64, text: String) -> HelperWriteOutcome;

    /// 写回保留 item 边界的多表示内容并确认精确版本
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param mode 写回模式
    /// @param groups 保留原始 item 边界的表示分组
    /// @return 写回确认或失败结果
    fn write_representations(
        &mut self,
        write_id: u64,
        mode: PasteMode,
        groups: Vec<Vec<ClipboardRepresentation>>,
    ) -> HelperWriteOutcome;
}

/// 无可用 AppKit 后端时使用的占位实现
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Clone, Copy, Debug, Default)]
struct UnavailableHelperBackend;

impl HelperBackend for UnavailableHelperBackend {
    /// 返回不可用的能力快照
    ///
    /// @return 所有剪切板能力均不可用
    fn capabilities(&mut self) -> HelperCapabilities {
        HelperCapabilities {
            clipboard_available: false,
            source_app_available: false,
            appkit_available: false,
            error_code: Some(HelperErrorCode::ClipboardUnavailable),
        }
    }

    /// 返回变化计数不可用
    ///
    /// @return 剪切板不可用错误
    fn probe_change_count(&mut self) -> HelperProbeOutcome {
        HelperProbeOutcome::Unavailable(HelperErrorCode::ClipboardUnavailable)
    }

    /// 返回快照读取不可用
    ///
    /// @param _expected_count 未使用的预期变化计数
    /// @return 剪切板不可用失败结果
    fn read_snapshot(&mut self, _expected_count: u64) -> HelperReadOutcome {
        HelperReadOutcome::Failed {
            code: HelperErrorCode::ClipboardUnavailable,
            observed_count: None,
        }
    }

    /// 返回纯文本写回不可用
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param _text 未使用的待写回文本
    /// @return 剪切板不可用失败结果
    fn write_text(&mut self, write_id: u64, _text: String) -> HelperWriteOutcome {
        HelperWriteOutcome::Failed {
            write_id,
            code: HelperErrorCode::ClipboardUnavailable,
            observed_count: None,
        }
    }

    /// 返回多表示写回不可用
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param _mode 未使用的写回模式
    /// @param _groups 未使用的表示分组
    /// @return 剪切板不可用失败结果
    fn write_representations(
        &mut self,
        write_id: u64,
        _mode: PasteMode,
        _groups: Vec<Vec<ClipboardRepresentation>>,
    ) -> HelperWriteOutcome {
        HelperWriteOutcome::Failed {
            write_id,
            code: HelperErrorCode::ClipboardUnavailable,
            observed_count: None,
        }
    }
}

/// 把 macOS 能力快照转换为 helper 协议能力
///
/// @param capabilities macOS 能力快照
/// @return 不携带原始系统原因的 helper 能力快照
fn helper_capabilities_from_mac(capabilities: &MacClipboardCapabilities) -> HelperCapabilities {
    let clipboard_available = matches!(capabilities.clipboard, CapabilityStatus::Available);
    let source_app_available = matches!(capabilities.source_app, CapabilityStatus::Available);
    HelperCapabilities {
        clipboard_available,
        source_app_available,
        appkit_available: clipboard_available,
        error_code: (!clipboard_available).then_some(HelperErrorCode::ClipboardUnavailable),
    }
}

/// 把平台错误映射为允许跨越 helper 边界的稳定错误码
///
/// @param error 平台错误
/// @param fallback 未识别错误使用的当前操作兜底码
/// @return 稳定错误码
fn helper_error_code_from_port_error(
    error: &PortError,
    fallback: HelperErrorCode,
) -> HelperErrorCode {
    match error.code.as_str() {
        CLIPBOARD_SIZE_LIMIT_ERROR_CODE => HelperErrorCode::ClipboardSizeLimitExceeded,
        "clipboard_metadata_limit_exceeded" => HelperErrorCode::ClipboardMetadataLimitExceeded,
        "clipboard_item_limit_exceeded" => HelperErrorCode::ClipboardItemLimitExceeded,
        "clipboard_type_limit_exceeded" => HelperErrorCode::ClipboardTypeLimitExceeded,
        "clipboard_read_failed" => HelperErrorCode::ClipboardReadFailed,
        "clipboard_write_failed" => HelperErrorCode::ClipboardWriteFailed,
        "clipboard_write_outcome_unknown" => HelperErrorCode::ClipboardWriteOutcomeUnknown,
        "clipboard_unavailable"
        | "native_clipboard_unavailable"
        | "main_thread_required"
        | "main_thread_clipboard_closed"
        | "main_thread_clipboard_busy"
        | "main_thread_clipboard_failed"
        | "main_thread_clipboard_reentrant" => HelperErrorCode::ClipboardUnavailable,
        _ => fallback,
    }
}

/// 把变化计数探测结果转换为 helper 协议结果
///
/// @param result 平台变化计数结果
/// @return 变化计数或稳定不可用错误码
fn helper_probe_outcome_from_result(result: Result<u64, PortError>) -> HelperProbeOutcome {
    match result {
        Ok(value) => HelperProbeOutcome::ChangeCount(value),
        Err(error) => HelperProbeOutcome::Unavailable(helper_error_code_from_port_error(
            &error,
            HelperErrorCode::ClipboardReadFailed,
        )),
    }
}

/// 把精确 AppKit 快照读取结果转换为 helper 结果
///
/// @param read AppKit 快照读取结果
/// @return helper 快照结果
fn helper_read_outcome_from_native(read: MacClipboardSnapshotRead) -> HelperReadOutcome {
    match read {
        MacClipboardSnapshotRead::Stable(snapshot) => {
            let groups = snapshot
                .representations
                .groups()
                .into_iter()
                .map(|group| group.into_iter().cloned().collect())
                .collect();
            HelperReadOutcome::Stable(HelperSnapshot {
                change_count: snapshot.change_count,
                source_app: snapshot.source_app,
                sensitive: snapshot.sensitive,
                groups,
            })
        }
        MacClipboardSnapshotRead::Unsupported { change_count } => {
            HelperReadOutcome::Unsupported { change_count }
        }
        MacClipboardSnapshotRead::Stale { current_count } => {
            HelperReadOutcome::Stale { current_count }
        }
        MacClipboardSnapshotRead::Failed {
            error,
            observed_count,
        } => HelperReadOutcome::Failed {
            code: helper_error_code_from_port_error(&error, HelperErrorCode::ClipboardReadFailed),
            observed_count,
        },
    }
}

/// 把 AppKit 写回结果转换为 helper 写回结果
///
/// @param write_id 调用方分配的写回标识
/// @param outcome AppKit 写回结果
/// @return 带精确版本的写回确认或失败结果
fn helper_write_outcome_from_native(
    write_id: u64,
    outcome: MacClipboardNativeWriteOutcome,
) -> HelperWriteOutcome {
    match outcome {
        MacClipboardNativeWriteOutcome::Confirmed {
            before_count,
            after_count,
        } => HelperWriteOutcome::Confirmed(HelperWriteReceipt {
            write_id,
            before_count,
            after_count,
            backend: "appkit".into(),
        }),
        MacClipboardNativeWriteOutcome::Failed {
            error,
            observed_count,
        } => HelperWriteOutcome::Failed {
            write_id,
            code: helper_error_code_from_port_error(&error, HelperErrorCode::ClipboardWriteFailed),
            observed_count,
        },
        MacClipboardNativeWriteOutcome::OutcomeUnknown { observed_count } => {
            HelperWriteOutcome::Failed {
                write_id,
                code: HelperErrorCode::ClipboardWriteOutcomeUnknown,
                observed_count,
            }
        }
    }
}

/// 把协议写回分组转换为实际写入 AppKit 的表示集合
///
/// 纯文本模式使用安全文本回退并只写入单个纯文本 item，其余模式保留原始 item 分组
///
/// @param mode 写回模式
/// @param groups 保留原始 item 边界的表示分组
/// @return 可交给 AppKit 写回的表示集合
/// @throws HelperErrorCode 纯文本模式没有安全文本可写回时返回
fn prepare_native_write_representations(
    mode: PasteMode,
    groups: Vec<Vec<ClipboardRepresentation>>,
) -> Result<ClipboardRepresentations, HelperErrorCode> {
    let representations = ClipboardRepresentations::from_groups(groups);
    if matches!(mode, PasteMode::PlainText) {
        let text =
            plain_fallback_text(&representations).ok_or(HelperErrorCode::ClipboardWriteFailed)?;
        Ok(ClipboardRepresentations::from_plain_text(text))
    } else {
        Ok(representations)
    }
}

/// 把 helper 能力快照转换为线协议消息
///
/// @param capabilities helper 能力快照
/// @return 能力响应消息
fn helper_capabilities_message(capabilities: HelperCapabilities) -> HelperMessage {
    HelperMessage::Capabilities {
        clipboard_available: capabilities.clipboard_available,
        source_app_available: capabilities.source_app_available,
        appkit_available: capabilities.appkit_available,
        error_code: capabilities.error_code,
    }
}

/// 把变化计数探测结果转换为线协议消息
///
/// @param outcome 变化计数探测结果
/// @return 变化计数或不可用响应消息
fn helper_probe_message(outcome: HelperProbeOutcome) -> HelperMessage {
    match outcome {
        HelperProbeOutcome::ChangeCount(value) => HelperMessage::ChangeCount { value },
        HelperProbeOutcome::Unavailable(code) => HelperMessage::Unavailable { code },
    }
}

/// 把快照读取结果转换为线协议消息
///
/// @param outcome 快照读取结果
/// @return 稳定、未支持、过期或失败响应消息
fn helper_read_message(outcome: HelperReadOutcome) -> HelperMessage {
    match outcome {
        HelperReadOutcome::Stable(snapshot) => HelperMessage::Stable {
            change_count: snapshot.change_count,
            source_app: snapshot.source_app,
            sensitive: snapshot.sensitive,
            groups: snapshot.groups,
        },
        HelperReadOutcome::Unsupported { change_count } => {
            HelperMessage::Unsupported { change_count }
        }
        HelperReadOutcome::Stale { current_count } => HelperMessage::Stale { current_count },
        HelperReadOutcome::Failed {
            code,
            observed_count,
        } => HelperMessage::Failed {
            code,
            observed_count,
        },
    }
}

/// 把写回结果转换为线协议消息
///
/// @param outcome 写回结果
/// @return 写回确认或失败响应消息
fn helper_write_message(outcome: HelperWriteOutcome) -> HelperMessage {
    match outcome {
        HelperWriteOutcome::Confirmed(receipt) => HelperMessage::WriteConfirmed {
            write_id: receipt.write_id,
            before_count: receipt.before_count,
            after_count: receipt.after_count,
            backend: receipt.backend,
        },
        HelperWriteOutcome::Failed {
            write_id,
            code,
            observed_count,
        } => HelperMessage::WriteFailed {
            write_id,
            code,
            observed_count,
        },
    }
}

/// 有状态的 helper 线协议会话
///
/// @author LumaClip Contributors
/// @since 2026-12-28
struct HelperSession<B> {
    /// 请求处理使用的后端
    backend: B,
    /// 已接受的最大请求标识
    last_request_id: Option<u64>,
    /// 是否已经完成握手
    handshaken: bool,
}

impl<B> HelperSession<B>
where
    B: HelperBackend,
{
    /// 创建尚未握手的 helper 会话
    ///
    /// @param backend 主线程后端
    /// @return 会话状态机
    fn new(backend: B) -> Self {
        Self {
            backend,
            last_request_id: None,
            handshaken: false,
        }
    }

    /// 处理一帧请求并生成对应响应
    ///
    /// @param frame 已解码请求帧
    /// @return 响应帧以及是否应在写出后关闭会话
    /// @throws HelperProtocolError 握手、请求标识或消息种类非法时返回
    fn handle_frame(
        &mut self,
        frame: HelperFrame,
    ) -> Result<(HelperFrame, bool), HelperProtocolError> {
        if !self.handshaken {
            match &frame.message {
                HelperMessage::Hello {
                    protocol_version, ..
                } if *protocol_version == HELPER_PROTOCOL_VERSION => {}
                _ => {
                    return Err(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "invalid_handshake",
                    ));
                }
            }
            self.last_request_id = Some(frame.request_id);
            self.handshaken = true;
            return Ok((
                HelperFrame {
                    request_id: frame.request_id,
                    message: HelperMessage::Ready {
                        protocol_version: HELPER_PROTOCOL_VERSION,
                    },
                },
                false,
            ));
        }
        // 请求标识按严格串行协议单调递增，记录高水位即可在有界内存内拒绝重复与乱序重放
        if self
            .last_request_id
            .is_some_and(|last| frame.request_id <= last)
        {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "duplicate_request_id",
            ));
        }
        if !frame.message.is_request() || matches!(frame.message, HelperMessage::Hello { .. }) {
            return Err(HelperProtocolError::new(
                HelperErrorCode::HelperProtocolError,
                "unexpected_request_message",
            ));
        }
        let request_id = frame.request_id;
        let (message, close) = match frame.message {
            HelperMessage::GetCapabilities => (
                helper_capabilities_message(self.backend.capabilities()),
                false,
            ),
            HelperMessage::ProbeChangeCount => (
                helper_probe_message(self.backend.probe_change_count()),
                false,
            ),
            HelperMessage::ReadSnapshot { expected_count } => (
                helper_read_message(self.backend.read_snapshot(expected_count)),
                false,
            ),
            HelperMessage::WriteText { write_id, text } => (
                helper_write_message(self.backend.write_text(write_id, text)),
                false,
            ),
            HelperMessage::WriteRepresentations {
                write_id,
                mode,
                groups,
            } => (
                helper_write_message(self.backend.write_representations(write_id, mode, groups)),
                false,
            ),
            HelperMessage::Shutdown => (HelperMessage::Closing, true),
            _ => {
                return Err(HelperProtocolError::new(
                    HelperErrorCode::HelperProtocolError,
                    "unexpected_request_message",
                ));
            }
        };
        self.last_request_id = Some(request_id);
        Ok((
            HelperFrame {
                request_id,
                message,
            },
            close,
        ))
    }
}

/// 使用指定后端运行同步 helper 协议会话
///
/// @param reader 输入流
/// @param writer 输出流
/// @param backend 请求处理后端
/// @return 正常握手并关闭时返回 `Ok`
/// @throws HelperProtocolError 协议非法或流写入失败时返回
fn serve_helper_io_with_backend<R: Read, W: Write, B: HelperBackend>(
    reader: &mut R,
    writer: &mut W,
    backend: B,
) -> Result<(), HelperProtocolError> {
    let mut session = HelperSession::new(backend);
    loop {
        let frame = match read_frame(reader) {
            Ok(frame) => frame,
            Err(HelperReadError::Closed) => return Ok(()),
            Err(HelperReadError::Protocol(error)) => return Err(error),
        };
        let (response, close) = session.handle_frame(frame)?;
        write_frame(writer, &response)?;
        if close {
            return Ok(());
        }
    }
}

/// 运行占位的 helper 协议会话
///
/// 当前入口只处理握手、能力占位、计数不可用与关闭，不访问真实 AppKit
///
/// @param reader 输入流
/// @param writer 输出流
/// @return 正常握手并关闭时返回 `Ok`
/// @throws HelperProtocolError 协议非法或流写入失败时返回
pub fn serve_helper_io<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
) -> Result<(), HelperProtocolError> {
    serve_helper_io_with_backend(reader, writer, UnavailableHelperBackend)
}

/// 主线程等待输入事件的最长间隔
const HELPER_INPUT_WAIT_INTERVAL: Duration = Duration::from_millis(10);

/// 单次驱动 Core Foundation 默认 RunLoop 的最长时间
const HELPER_RUN_LOOP_INTERVAL: Duration = Duration::from_millis(1);

/// 标准输入结束后的主线程退出宽限期
const HELPER_STDIN_EOF_EXIT_GRACE: Duration = Duration::from_millis(250);

/// 持续读取 helper 标准输入并投递给主线程
///
/// @param reader 标准输入流
/// @param sender 主线程事件通道
/// @param session_finished 主线程是否已经结束会话
fn read_helper_stdin<R: Read>(
    mut reader: R,
    sender: Sender<HelperInputEvent>,
    session_finished: Arc<AtomicBool>,
) {
    loop {
        let event = match read_frame(&mut reader) {
            Ok(frame) => HelperInputEvent::Frame(frame),
            Err(HelperReadError::Closed) => HelperInputEvent::Closed,
            Err(HelperReadError::Protocol(error)) => HelperInputEvent::Protocol(error),
        };
        let (terminal, exit_code) = match &event {
            HelperInputEvent::Frame(_) => (false, 0),
            HelperInputEvent::Closed => (true, 0),
            HelperInputEvent::Protocol(_) => (true, 1),
        };
        if sender.send(event).is_err() {
            return;
        }
        if terminal {
            // 输入终止后由读取线程兜底结束进程，避免主线程卡在 AppKit 回调时留下孤儿
            wait_for_session_finish_or_exit(&session_finished, exit_code);
            return;
        }
    }
}

/// 等待主线程结束会话，超时后强制结束进程避免孤儿
///
/// @param session_finished 主线程是否已经结束会话
/// @param exit_code 强制退出时使用的进程退出码
fn wait_for_session_finish_or_exit(session_finished: &AtomicBool, exit_code: i32) {
    let deadline = Instant::now() + HELPER_STDIN_EOF_EXIT_GRACE;
    while !session_finished.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            // 主线程可能阻塞在粘贴板 provider 中，宽限期后必须由后台线程强制退出
            std::process::exit(exit_code);
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// 在主线程消费输入事件并在请求间驱动 RunLoop
///
/// @param receiver 输入事件通道
/// @param writer 输出流
/// @param backend 主线程后端
/// @param pump_run_loop 单次 RunLoop 驱动函数
/// @return 正常关闭时返回 `Ok`
/// @throws HelperProtocolError 协议非法或输出写入失败时返回
fn serve_helper_events_with_backend<W, B, P>(
    receiver: &Receiver<HelperInputEvent>,
    writer: &mut W,
    backend: B,
    mut pump_run_loop: P,
) -> Result<(), HelperProtocolError>
where
    W: Write,
    B: HelperBackend,
    P: FnMut(),
{
    let mut session = HelperSession::new(backend);
    loop {
        match receiver.recv_timeout(HELPER_INPUT_WAIT_INTERVAL) {
            Ok(HelperInputEvent::Frame(frame)) => {
                let (response, close) = session.handle_frame(frame)?;
                write_frame(writer, &response)?;
                if close {
                    return Ok(());
                }
                pump_run_loop();
            }
            Ok(HelperInputEvent::Closed) => return Ok(()),
            Ok(HelperInputEvent::Protocol(error)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => pump_run_loop(),
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// 真实 AppKit helper 后端
///
/// 仅允许在进程主线程构造和调用
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Default)]
struct AppKitHelperBackend {
    /// 复用既有 AppKit 剪切板读取与写回语义
    clipboard: crate::macos::native::MacCommandClipboard,
}

#[cfg(target_os = "macos")]
impl HelperBackend for AppKitHelperBackend {
    /// 返回当前 AppKit 剪切板能力
    ///
    /// @return helper 能力快照
    fn capabilities(&mut self) -> HelperCapabilities {
        let capabilities = self.clipboard.capabilities();
        helper_capabilities_from_mac(&capabilities)
    }

    /// 探测当前 AppKit 剪切板变化计数
    ///
    /// @return 变化计数或稳定不可用错误码
    fn probe_change_count(&mut self) -> HelperProbeOutcome {
        helper_probe_outcome_from_result(self.clipboard.probe_change_count())
    }

    /// 在调用方预期变化计数下读取 AppKit 快照
    ///
    /// @param expected_count 调用方预期读取的变化计数
    /// @return 稳定、未支持、过期或失败结果
    fn read_snapshot(&mut self, expected_count: u64) -> HelperReadOutcome {
        helper_read_outcome_from_native(self.clipboard.read_snapshot_at(expected_count))
    }

    /// 写回纯文本并确认精确变化计数
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param text 待写回纯文本
    /// @return 写回确认或失败结果
    fn write_text(&mut self, write_id: u64, text: String) -> HelperWriteOutcome {
        let representations = ClipboardRepresentations::from_plain_text(text);
        helper_write_outcome_from_native(
            write_id,
            self.clipboard
                .write_native_representations_with_revision(&representations),
        )
    }

    /// 写回多表示内容并确认精确变化计数
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param mode 写回模式
    /// @param groups 保留原始 item 边界的表示分组
    /// @return 写回确认或失败结果
    fn write_representations(
        &mut self,
        write_id: u64,
        mode: PasteMode,
        groups: Vec<Vec<ClipboardRepresentation>>,
    ) -> HelperWriteOutcome {
        match prepare_native_write_representations(mode, groups) {
            Ok(representations) => helper_write_outcome_from_native(
                write_id,
                self.clipboard
                    .write_native_representations_with_revision(&representations),
            ),
            Err(code) => HelperWriteOutcome::Failed {
                write_id,
                code,
                observed_count: None,
            },
        }
    }
}

/// 在当前标准输入输出上运行 helper 会话
///
/// macOS 上所有 AppKit 操作都在进程主线程执行，输入读取由后台线程完成并在请求间
/// 驱动主 RunLoop 以处理粘贴板 promise 回调
///
/// @return 会话正常结束时返回 `Ok`
/// @throws HelperProtocolError 协议非法或标准流读写失败时返回
pub fn run_helper_stdio() -> Result<(), HelperProtocolError> {
    #[cfg(target_os = "macos")]
    {
        let (sender, receiver) = mpsc::channel();
        let session_finished = Arc::new(AtomicBool::new(false));
        let reader_finished = Arc::clone(&session_finished);
        let stdin = std::io::stdin();
        // 后台线程只读取标准输入字节，所有 AppKit 调用都留在进程主线程
        thread::spawn(move || read_helper_stdin(stdin, sender, reader_finished));
        let stdout = std::io::stdout();
        let mut output = stdout.lock();
        let result = serve_helper_events_with_backend(
            &receiver,
            &mut output,
            AppKitHelperBackend::default(),
            || {
                let _ = lumaclip_macos_accessibility::drive_main_run_loop_once(
                    HELPER_RUN_LOOP_INTERVAL,
                );
            },
        );
        session_finished.store(true, Ordering::Release);
        result
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut input = stdin.lock();
        let mut output = stdout.lock();
        serve_helper_io(&mut input, &mut output)
    }
}

/// helper 进程失败后的重启退避毫秒序列
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_RESTART_BACKOFF_MS: [u64; 6] = [100, 250, 500, 1_000, 2_000, 5_000];

/// 连续成功多少次响应后重置重启退避
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub const HELPER_STABLE_SUCCESS_RESPONSES: usize = 3;

/// helper 各类请求的超时配置
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperTimeouts {
    /// 握手超时
    pub handshake: Duration,
    /// 能力查询超时
    pub capabilities: Duration,
    /// 变化计数探测超时
    pub probe_change_count: Duration,
    /// 快照读取超时
    pub read_snapshot: Duration,
    /// 写回确认超时
    pub write: Duration,
    /// 关闭确认超时
    pub shutdown: Duration,
}

impl Default for HelperTimeouts {
    /// 创建默认超时配置
    ///
    /// @return 默认超时配置
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(1),
            capabilities: Duration::from_millis(250),
            probe_change_count: Duration::from_millis(250),
            read_snapshot: Duration::from_millis(1_000),
            write: Duration::from_millis(500),
            shutdown: Duration::from_millis(200),
        }
    }
}

/// helper 操作类别
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperOperation {
    /// 进程握手
    Handshake,
    /// 能力查询
    GetCapabilities,
    /// 变化计数探测
    ProbeChangeCount,
    /// 快照读取
    ReadSnapshot,
    /// 纯文本写回
    WriteText,
    /// 多表示写回
    WriteRepresentations,
    /// 关闭请求
    Shutdown,
}

impl HelperOperation {
    /// 判断操作是否属于剪切板写回
    ///
    /// @return 写回操作返回 `true`
    pub const fn is_write(self) -> bool {
        matches!(self, Self::WriteText | Self::WriteRepresentations)
    }
}

/// helper 监督层错误
///
/// 错误只包含操作类别与稳定错误码，不携带剪切板正文
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperSupervisorError {
    /// 同一失败变化版本被隔离，未再次请求读取
    Quarantined {
        /// 被隔离的变化计数
        change_count: u64,
    },
    /// 请求在超时前没有完成
    TimedOut {
        /// 超时的操作类别
        operation: HelperOperation,
        /// 稳定错误码，写回超时为结果未知
        code: HelperErrorCode,
    },
    /// 进程或管道通信失败
    Transport {
        /// 失败时正在执行的操作
        operation: HelperOperation,
        /// 稳定错误码
        code: HelperErrorCode,
    },
    /// 帧或响应不符合协议
    Protocol {
        /// 失败时正在执行的操作
        operation: HelperOperation,
        /// 稳定错误码
        code: HelperErrorCode,
    },
}

impl HelperSupervisorError {
    /// 返回错误对应的稳定错误码
    ///
    /// @return 稳定错误码
    pub fn code(&self) -> HelperErrorCode {
        match self {
            Self::Quarantined { .. } => HelperErrorCode::HelperQuarantined,
            Self::TimedOut { code, .. }
            | Self::Transport { code, .. }
            | Self::Protocol { code, .. } => *code,
        }
    }

    /// 返回错误关联的操作类别
    ///
    /// @return 操作类别，隔离错误没有对应操作时返回 `None`
    pub fn operation(&self) -> Option<HelperOperation> {
        match self {
            Self::Quarantined { .. } => None,
            Self::TimedOut { operation, .. }
            | Self::Transport { operation, .. }
            | Self::Protocol { operation, .. } => Some(*operation),
        }
    }

    /// 判断错误是否表示写回结果未知
    ///
    /// @return 写回超时导致结果未知时返回 `true`
    pub fn is_write_outcome_unknown(&self) -> bool {
        matches!(
            self,
            Self::TimedOut {
                code: HelperErrorCode::ClipboardWriteOutcomeUnknown,
                ..
            }
        )
    }
}

impl fmt::Display for HelperSupervisorError {
    /// 格式化稳定错误码与操作类别
    ///
    /// @param formatter 目标格式化器
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quarantined { change_count } => {
                write!(formatter, "{}: {change_count}", self.code().as_str())
            }
            Self::TimedOut { operation, .. }
            | Self::Transport { operation, .. }
            | Self::Protocol { operation, .. } => {
                write!(formatter, "{}: {operation:?}", self.code().as_str())
            }
        }
    }
}

impl std::error::Error for HelperSupervisorError {}

/// helper 进程发送请求失败
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperTransportError {
    /// 管道已经关闭
    Closed,
    /// 帧编码或写入违反协议
    Protocol(HelperProtocolError),
}

/// helper 进程接收响应失败
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperReceiveError {
    /// 在超时前没有收到响应
    Timeout,
    /// 对端在帧边界关闭连接
    Closed,
    /// 收到非法帧或协议错误
    Protocol(HelperProtocolError),
}

/// 可注入的 helper 子进程抽象
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub trait HelperProcess: Send {
    /// 向 helper 发送一帧请求
    ///
    /// @param frame 待发送帧
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperTransportError 管道关闭或编码失败时返回
    fn send(&mut self, frame: &HelperFrame) -> Result<(), HelperTransportError>;

    /// 在给定时间内等待一帧响应
    ///
    /// @param timeout 等待上限
    /// @return 解码后的响应帧
    /// @throws HelperReceiveError 超时、关闭或协议非法时返回
    fn recv_timeout(&mut self, timeout: Duration) -> Result<HelperFrame, HelperReceiveError>;

    /// 终止并回收 helper 进程或传输资源
    fn terminate_and_reap(&mut self);
}

/// 创建 helper 子进程的工厂
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub trait HelperProcessFactory: Send {
    /// 启动一个新的 helper 进程
    ///
    /// @return 可发送请求的 helper 进程
    /// @throws HelperErrorCode 进程无法启动时返回稳定错误码
    fn spawn(&mut self) -> Result<Box<dyn HelperProcess>, HelperErrorCode>;
}

/// 监督层使用的单调时钟抽象
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub trait HelperClock: Send {
    /// 返回当前单调时间
    ///
    /// @return 自时钟起点以来的时间
    fn now(&mut self) -> Duration;

    /// 等待指定时间并推进单调时钟
    ///
    /// @param duration 等待时长
    fn sleep(&mut self, duration: Duration);

    /// 等待指定时间并在关闭信号到达时提前结束
    ///
    /// @param duration 等待时长
    /// @param shutdown_signal 跨线程共享的关闭信号
    fn sleep_until_shutdown(&mut self, duration: Duration, shutdown_signal: &AtomicBool) {
        if !shutdown_signal.load(Ordering::Acquire) {
            self.sleep(duration);
        }
    }
}

/// 使用系统单调时钟的 helper 时钟
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub struct MonotonicHelperClock {
    /// 时钟起点
    origin: Instant,
}

impl Default for MonotonicHelperClock {
    /// 创建从当前时刻起算的单调时钟
    ///
    /// @return 单调时钟
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl HelperClock for MonotonicHelperClock {
    /// 返回当前单调时间
    ///
    /// @return 自起点以来的时间
    fn now(&mut self) -> Duration {
        self.origin.elapsed()
    }

    /// 休眠指定时间
    ///
    /// @param duration 等待时长
    fn sleep(&mut self, duration: Duration) {
        thread::sleep(duration);
    }

    /// 分段等待指定时间并在关闭信号到达时提前结束
    ///
    /// @param duration 等待时长
    /// @param shutdown_signal 跨线程共享的关闭信号
    fn sleep_until_shutdown(&mut self, duration: Duration, shutdown_signal: &AtomicBool) {
        let deadline = Instant::now().checked_add(duration);
        while !shutdown_signal.load(Ordering::Acquire) {
            let Some(deadline) = deadline else {
                return;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
}

/// 监督层发送的结构化 helper 请求
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperRequest {
    /// 查询平台能力
    GetCapabilities,
    /// 探测当前变化计数
    ProbeChangeCount,
    /// 在指定变化版本下读取完整快照
    ReadSnapshot {
        /// 调用方预期读取的变化计数
        expected_count: u64,
    },
    /// 写回纯文本
    WriteText {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 待写回文本
        text: String,
    },
    /// 写回保留 item 边界的多表示内容
    WriteRepresentations {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 写回模式
        mode: PasteMode,
        /// 表示分组
        groups: Vec<Vec<ClipboardRepresentation>>,
    },
    /// 请求关闭 helper
    Shutdown,
}

impl HelperRequest {
    /// 返回请求对应的操作类别
    ///
    /// @return 操作类别
    pub const fn operation(&self) -> HelperOperation {
        match self {
            Self::GetCapabilities => HelperOperation::GetCapabilities,
            Self::ProbeChangeCount => HelperOperation::ProbeChangeCount,
            Self::ReadSnapshot { .. } => HelperOperation::ReadSnapshot,
            Self::WriteText { .. } => HelperOperation::WriteText,
            Self::WriteRepresentations { .. } => HelperOperation::WriteRepresentations,
            Self::Shutdown => HelperOperation::Shutdown,
        }
    }

    /// 把结构化请求转换为线协议消息
    ///
    /// @return 对应的协议消息
    fn to_message(&self) -> HelperMessage {
        match self {
            Self::GetCapabilities => HelperMessage::GetCapabilities,
            Self::ProbeChangeCount => HelperMessage::ProbeChangeCount,
            Self::ReadSnapshot { expected_count } => HelperMessage::ReadSnapshot {
                expected_count: *expected_count,
            },
            Self::WriteText { write_id, text } => HelperMessage::WriteText {
                write_id: *write_id,
                text: text.clone(),
            },
            Self::WriteRepresentations {
                write_id,
                mode,
                groups,
            } => HelperMessage::WriteRepresentations {
                write_id: *write_id,
                mode: *mode,
                groups: groups.clone(),
            },
            Self::Shutdown => HelperMessage::Shutdown,
        }
    }
}

/// helper 能力快照
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperCapabilities {
    /// 剪切板读写是否可用
    pub clipboard_available: bool,
    /// 来源应用读取是否可用
    pub source_app_available: bool,
    /// AppKit 后端是否可用
    pub appkit_available: bool,
    /// 降级时的稳定错误码
    pub error_code: Option<HelperErrorCode>,
}

/// helper 返回的稳定剪切板快照
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperSnapshot {
    /// 读取前后的稳定变化计数
    pub change_count: u64,
    /// 来源应用元数据
    pub source_app: Option<SourceApp>,
    /// 平台敏感状态
    pub sensitive: SensitiveState,
    /// 保留原始 item 边界的表示分组
    pub groups: Vec<Vec<ClipboardRepresentation>>,
}

/// 一次快照读取的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperReadOutcome {
    /// 得到稳定且完整的快照
    Stable(HelperSnapshot),
    /// 当前变化只包含不受支持的类型
    Unsupported {
        /// 已消费的变化计数
        change_count: u64,
    },
    /// 读取期间变化计数发生变化
    Stale {
        /// 最新观察到的变化计数
        current_count: u64,
    },
    /// helper 报告读取失败
    Failed {
        /// 稳定错误码
        code: HelperErrorCode,
        /// 失败时观察到的变化计数
        observed_count: Option<u64>,
    },
}

/// 一次变化计数探测的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperProbeOutcome {
    /// 得到当前变化计数
    ChangeCount(u64),
    /// helper 暂时无法提供变化计数
    Unavailable(HelperErrorCode),
}

/// helper 写回成功回执
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperWriteReceipt {
    /// 调用方分配的写回标识
    pub write_id: u64,
    /// 写回前的变化计数
    pub before_count: u64,
    /// 写回后的精确变化计数
    pub after_count: u64,
    /// 实际使用的平台后端描述
    pub backend: String,
}

/// 一次写回请求的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperWriteOutcome {
    /// 写回成功并返回精确版本
    Confirmed(HelperWriteReceipt),
    /// 写回明确失败
    Failed {
        /// 调用方分配的写回标识
        write_id: u64,
        /// 稳定错误码
        code: HelperErrorCode,
        /// 失败时观察到的变化计数
        observed_count: Option<u64>,
    },
}

/// 监督层对外暴露的脱敏诊断快照
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperSupervisorDiagnostics {
    /// 当前进程代次
    pub generation: u64,
    /// 累计安排的进程重启次数
    pub restart_count: u64,
    /// 当前下一次重启使用的退避毫秒数
    pub backoff_ms: u64,
    /// 当前隔离的变化计数
    pub quarantined_change_count: Option<u64>,
    /// 最近一次成功写回的精确变化计数
    pub last_write_revision: Option<u64>,
    /// 最近一次超时的操作类别
    pub last_timeout: Option<HelperOperation>,
}

/// macOS pasteboard helper 监督状态机
///
/// 同一时刻只允许一个在途请求，负责握手、超时终止、退避重启、写回版本记录和
/// 同一失败变化版本隔离
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub struct MacPasteboardHelperSupervisor<F, C> {
    /// helper 进程工厂
    factory: F,
    /// 用于退避计算的单调时钟
    clock: C,
    /// 跨线程共享且无需获取监督锁即可设置的关闭信号
    shutdown_signal: Arc<AtomicBool>,
    /// 各操作超时配置
    timeouts: HelperTimeouts,
    /// 当前存活 helper 进程
    process: Option<Box<dyn HelperProcess>>,
    /// 下一个请求标识
    next_request_id: u64,
    /// 当前进程代次
    generation: u64,
    /// 累计安排的重启次数
    restart_count: u64,
    /// 下一次失败使用的退避序号
    backoff_index: usize,
    /// 下一次允许启动进程的单调时刻
    next_restart_at: Option<Duration>,
    /// 连续成功响应数量
    consecutive_successes: usize,
    /// 当前隔离的失败变化计数
    quarantined_change_count: Option<u64>,
    /// 最近一次成功写回的精确变化计数
    last_write_revision: Option<u64>,
    /// 最近一次超时的操作类别
    last_timeout: Option<HelperOperation>,
    /// 是否已经请求关闭，关闭后不再重启 helper 进程
    shutdown_requested: bool,
}

impl<F, C> MacPasteboardHelperSupervisor<F, C>
where
    F: HelperProcessFactory,
    C: HelperClock,
{
    /// 创建 helper 监督状态机
    ///
    /// @param factory helper 进程工厂
    /// @param clock 单调时钟
    /// @param timeouts 各操作超时配置
    /// @return 尚未启动进程的监督状态机
    pub fn new(factory: F, clock: C, timeouts: HelperTimeouts) -> Self {
        Self::with_shutdown_signal(factory, clock, timeouts, Arc::new(AtomicBool::new(false)))
    }

    /// 使用既有共享关闭信号创建 helper 监督状态机
    ///
    /// @param factory helper 进程工厂
    /// @param clock 单调时钟
    /// @param timeouts 各操作超时配置
    /// @param shutdown_signal 跨线程共享的关闭信号
    /// @return 尚未启动进程的监督状态机
    fn with_shutdown_signal(
        factory: F,
        clock: C,
        timeouts: HelperTimeouts,
        shutdown_signal: Arc<AtomicBool>,
    ) -> Self {
        Self {
            factory,
            clock,
            shutdown_signal,
            timeouts,
            process: None,
            next_request_id: 0,
            generation: 0,
            restart_count: 0,
            backoff_index: 0,
            next_restart_at: None,
            consecutive_successes: 0,
            quarantined_change_count: None,
            last_write_revision: None,
            last_timeout: None,
            shutdown_requested: false,
        }
    }

    /// 判断是否已经收到本地或共享关闭信号
    ///
    /// @return 任一关闭标记已设置时返回 `true`
    fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested || self.shutdown_signal.load(Ordering::Acquire)
    }

    /// 返回当前脱敏诊断快照
    ///
    /// @return 诊断快照
    pub fn diagnostics(&self) -> HelperSupervisorDiagnostics {
        HelperSupervisorDiagnostics {
            generation: self.generation,
            restart_count: self.restart_count,
            backoff_ms: self.current_backoff().as_millis() as u64,
            quarantined_change_count: self.quarantined_change_count,
            last_write_revision: self.last_write_revision,
            last_timeout: self.last_timeout,
        }
    }

    /// 返回最近一次成功写回的精确变化计数
    ///
    /// @return 成功写回后的变化计数
    pub fn last_write_revision(&self) -> Option<u64> {
        self.last_write_revision
    }

    /// 返回当前 helper 进程代次
    ///
    /// @return 进程代次
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 判断指定变化计数是否处于隔离状态
    ///
    /// @param change_count 待检查的变化计数
    /// @return 该计数处于隔离状态时返回 `true`
    pub fn is_quarantined(&self, change_count: u64) -> bool {
        self.quarantined_change_count == Some(change_count)
    }

    /// 执行一次严格串行的 helper 请求
    ///
    /// @param request 结构化请求
    /// @return 与请求匹配的协议响应
    /// @throws HelperSupervisorError 隔离、超时、传输或协议失败时返回
    pub fn request(
        &mut self,
        request: HelperRequest,
    ) -> Result<HelperMessage, HelperSupervisorError> {
        if matches!(request, HelperRequest::Shutdown) {
            self.shutdown()?;
            return Ok(HelperMessage::Closing);
        }
        let operation = request.operation();
        if self.is_shutdown_requested() {
            return Err(HelperSupervisorError::Transport {
                operation,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        if let HelperRequest::ReadSnapshot { expected_count } = &request {
            if self.quarantined_change_count == Some(*expected_count) {
                return Err(HelperSupervisorError::Quarantined {
                    change_count: *expected_count,
                });
            }
            if self.quarantined_change_count.is_some()
                && self.quarantined_change_count != Some(*expected_count)
            {
                self.quarantined_change_count = None;
            }
        }
        let message = request.to_message();
        let validation_frame = HelperFrame {
            request_id: 0,
            message: message.clone(),
        };
        if let Err(error) = encode_frame(&validation_frame) {
            return Err(HelperSupervisorError::Protocol {
                operation,
                code: error.code(),
            });
        }
        self.ensure_process_ready()?;
        if self.is_shutdown_requested() {
            self.terminate_process();
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        let request_id = self.allocate_request_id();
        let frame = HelperFrame {
            request_id,
            message,
        };
        let timeout = self.timeout_for(operation);
        let response = self.exchange(&frame, operation, timeout, &request)?;
        if self.is_shutdown_requested() {
            self.terminate_process();
            self.next_restart_at = None;
        }
        if response.request_id != request_id
            || !response_matches_request(&request, &response.message)
        {
            return Err(self.fail_process(
                operation,
                quarantine_count(&request),
                HelperSupervisorError::Protocol {
                    operation,
                    code: HelperErrorCode::HelperProtocolError,
                },
            ));
        }
        if let Some(error) = self.validate_write_identifier(&request, &response.message) {
            return Err(self.fail_process(operation, quarantine_count(&request), error));
        }
        self.apply_response_semantics(&request, &response.message);
        self.record_success();
        Ok(response.message)
    }

    /// 向 helper 发送关闭请求并回收进程
    ///
    /// @return 收到关闭确认并完成回收时返回 `Ok`
    /// @throws HelperSupervisorError 关闭请求超时或协议失败时返回
    pub fn shutdown(&mut self) -> Result<(), HelperSupervisorError> {
        let timeout = self.timeouts.shutdown;
        self.shutdown_with_timeout(timeout)
    }

    /// 在指定接收时限内向 helper 发送关闭请求并回收进程
    ///
    /// @param receive_timeout 等待关闭确认的时限
    /// @return 收到关闭确认并完成回收时返回 `Ok`
    /// @throws HelperSupervisorError 关闭请求超时或协议失败时返回
    fn shutdown_with_timeout(
        &mut self,
        receive_timeout: Duration,
    ) -> Result<(), HelperSupervisorError> {
        self.shutdown_requested = true;
        self.shutdown_signal.store(true, Ordering::Release);
        if self.process.is_none() {
            self.next_restart_at = None;
            return Ok(());
        }
        let request_id = self.allocate_request_id();
        let frame = HelperFrame {
            request_id,
            message: HelperMessage::Shutdown,
        };
        let send_result = match self.process.as_mut() {
            Some(process) => process.send(&frame),
            None => Err(HelperTransportError::Closed),
        };
        if let Err(error) = send_result {
            self.terminate_process();
            self.next_restart_at = None;
            return Err(transport_error(HelperOperation::Shutdown, error));
        }
        let receive_timeout = receive_timeout.min(self.timeouts.shutdown);
        let receive_result = match self.process.as_mut() {
            Some(process) => process.recv_timeout(receive_timeout),
            None => Err(HelperReceiveError::Closed),
        };
        let response = match receive_result {
            Ok(response) => response,
            Err(HelperReceiveError::Timeout) => {
                self.terminate_process();
                self.next_restart_at = None;
                self.last_timeout = Some(HelperOperation::Shutdown);
                return Err(HelperSupervisorError::TimedOut {
                    operation: HelperOperation::Shutdown,
                    code: HelperErrorCode::HelperTimedOut,
                });
            }
            Err(HelperReceiveError::Closed) => {
                self.terminate_process();
                self.next_restart_at = None;
                return Err(HelperSupervisorError::Transport {
                    operation: HelperOperation::Shutdown,
                    code: HelperErrorCode::HelperProcessFailed,
                });
            }
            Err(HelperReceiveError::Protocol(error)) => {
                self.terminate_process();
                self.next_restart_at = None;
                return Err(HelperSupervisorError::Protocol {
                    operation: HelperOperation::Shutdown,
                    code: error.code(),
                });
            }
        };
        self.terminate_process();
        self.next_restart_at = None;
        if response.request_id != request_id || response.message != HelperMessage::Closing {
            return Err(HelperSupervisorError::Protocol {
                operation: HelperOperation::Shutdown,
                code: HelperErrorCode::HelperProtocolError,
            });
        }
        Ok(())
    }

    /// 确保存在已完成握手的 helper 进程
    ///
    /// @return 进程可用时返回 `Ok`
    /// @throws HelperSupervisorError 等待退避、启动或握手失败时返回
    fn ensure_process_ready(&mut self) -> Result<(), HelperSupervisorError> {
        if self.is_shutdown_requested() {
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        if self.process.is_some() {
            return Ok(());
        }
        if let Some(restart_at) = self.next_restart_at {
            let now = self.clock.now();
            if now < restart_at {
                self.clock
                    .sleep_until_shutdown(restart_at.saturating_sub(now), &self.shutdown_signal);
            }
            self.next_restart_at = None;
        }
        if self.is_shutdown_requested() {
            return Err(HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        self.spawn_and_handshake()
    }

    /// 启动新进程并完成协议握手
    ///
    /// @return 握手成功时返回 `Ok`
    /// @throws HelperSupervisorError 启动、发送、等待或版本不匹配时返回
    fn spawn_and_handshake(&mut self) -> Result<(), HelperSupervisorError> {
        if self.is_shutdown_requested() {
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        self.generation = self.generation.saturating_add(1);
        let mut process = match self.factory.spawn() {
            Ok(process) => process,
            Err(code) => {
                self.schedule_restart();
                self.consecutive_successes = 0;
                return Err(HelperSupervisorError::Transport {
                    operation: HelperOperation::Handshake,
                    code,
                });
            }
        };
        if self.is_shutdown_requested() {
            process.terminate_and_reap();
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        let request_id = self.allocate_request_id();
        let frame = HelperFrame {
            request_id,
            message: HelperMessage::Hello {
                protocol_version: HELPER_PROTOCOL_VERSION,
                binary_version: env!("CARGO_PKG_VERSION").to_owned(),
            },
        };
        if let Err(error) = process.send(&frame) {
            process.terminate_and_reap();
            self.schedule_restart();
            self.consecutive_successes = 0;
            return Err(transport_error(HelperOperation::Handshake, error));
        }
        if self.is_shutdown_requested() {
            process.terminate_and_reap();
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        let response = match process.recv_timeout(self.timeouts.handshake) {
            Ok(response) => response,
            Err(HelperReceiveError::Timeout) => {
                process.terminate_and_reap();
                self.schedule_restart();
                self.consecutive_successes = 0;
                self.last_timeout = Some(HelperOperation::Handshake);
                return Err(HelperSupervisorError::TimedOut {
                    operation: HelperOperation::Handshake,
                    code: HelperErrorCode::HelperTimedOut,
                });
            }
            Err(HelperReceiveError::Closed) => {
                process.terminate_and_reap();
                self.schedule_restart();
                self.consecutive_successes = 0;
                return Err(HelperSupervisorError::Transport {
                    operation: HelperOperation::Handshake,
                    code: HelperErrorCode::HelperProcessFailed,
                });
            }
            Err(HelperReceiveError::Protocol(error)) => {
                process.terminate_and_reap();
                self.schedule_restart();
                self.consecutive_successes = 0;
                return Err(HelperSupervisorError::Protocol {
                    operation: HelperOperation::Handshake,
                    code: error.code(),
                });
            }
        };
        let handshake_ok = response.request_id == request_id
            && matches!(
                response.message,
                HelperMessage::Ready { protocol_version }
                    if protocol_version == HELPER_PROTOCOL_VERSION
            );
        if self.is_shutdown_requested() {
            process.terminate_and_reap();
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        if !handshake_ok {
            process.terminate_and_reap();
            self.schedule_restart();
            self.consecutive_successes = 0;
            return Err(HelperSupervisorError::Protocol {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProtocolError,
            });
        }
        self.process = Some(process);
        Ok(())
    }

    /// 发送一帧并等待匹配超时的响应
    ///
    /// @param frame 待发送请求帧
    /// @param operation 当前操作类别
    /// @param timeout 等待超时
    /// @param request 用于隔离判定的结构化请求
    /// @return 收到的响应帧
    /// @throws HelperSupervisorError 发送、接收或超时失败时返回
    fn exchange(
        &mut self,
        frame: &HelperFrame,
        operation: HelperOperation,
        timeout: Duration,
        request: &HelperRequest,
    ) -> Result<HelperFrame, HelperSupervisorError> {
        if self.is_shutdown_requested() {
            self.terminate_process();
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        let send_result = match self.process.as_mut() {
            Some(process) => process.send(frame),
            None => Err(HelperTransportError::Closed),
        };
        if let Err(error) = send_result {
            let supervisor_error = transport_error(operation, error);
            return Err(self.fail_process(operation, quarantine_count(request), supervisor_error));
        }
        if self.is_shutdown_requested() {
            self.terminate_process();
            self.next_restart_at = None;
            return Err(HelperSupervisorError::Transport {
                operation,
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        let receive_result = match self.process.as_mut() {
            Some(process) => process.recv_timeout(timeout),
            None => Err(HelperReceiveError::Closed),
        };
        match receive_result {
            Ok(response) => Ok(response),
            Err(HelperReceiveError::Timeout) => {
                let code = if operation.is_write() {
                    HelperErrorCode::ClipboardWriteOutcomeUnknown
                } else {
                    HelperErrorCode::HelperTimedOut
                };
                let supervisor_error = HelperSupervisorError::TimedOut { operation, code };
                Err(self.fail_process(operation, quarantine_count(request), supervisor_error))
            }
            Err(HelperReceiveError::Closed) => {
                let supervisor_error = HelperSupervisorError::Transport {
                    operation,
                    code: HelperErrorCode::HelperProcessFailed,
                };
                Err(self.fail_process(operation, quarantine_count(request), supervisor_error))
            }
            Err(HelperReceiveError::Protocol(error)) => {
                let supervisor_error = HelperSupervisorError::Protocol {
                    operation,
                    code: error.code(),
                };
                Err(self.fail_process(operation, quarantine_count(request), supervisor_error))
            }
        }
    }

    /// 处理响应中的隔离、写回版本与连续成功状态
    ///
    /// @param request 已发送的结构化请求
    /// @param response 已校验匹配的响应消息
    fn apply_response_semantics(&mut self, request: &HelperRequest, response: &HelperMessage) {
        match request {
            HelperRequest::ProbeChangeCount => {
                if let HelperMessage::ChangeCount { value } = response {
                    self.clear_quarantine_if_changed(*value);
                }
            }
            HelperRequest::ReadSnapshot { expected_count } => match response {
                HelperMessage::Stable { change_count, .. }
                | HelperMessage::Unsupported { change_count } => {
                    self.clear_quarantine_if_changed(*change_count);
                }
                HelperMessage::Stale { current_count } => {
                    self.clear_quarantine_if_changed(*current_count);
                }
                HelperMessage::Failed { observed_count, .. } => {
                    self.quarantined_change_count = Some(observed_count.unwrap_or(*expected_count));
                }
                _ => {}
            },
            HelperRequest::WriteText { .. } | HelperRequest::WriteRepresentations { .. } => {
                if let HelperMessage::WriteConfirmed { after_count, .. } = response {
                    self.last_write_revision = Some(*after_count);
                    self.clear_quarantine_if_changed(*after_count);
                }
            }
            HelperRequest::GetCapabilities | HelperRequest::Shutdown => {}
        }
    }

    /// 记录一次成功响应并在足够稳定后重置退避
    fn record_success(&mut self) {
        self.last_timeout = None;
        self.consecutive_successes = self.consecutive_successes.saturating_add(1);
        if self.consecutive_successes >= HELPER_STABLE_SUCCESS_RESPONSES {
            self.backoff_index = 0;
        }
    }

    /// 在变化计数改变后解除隔离
    ///
    /// @param observed_count 最新观察到的变化计数
    fn clear_quarantine_if_changed(&mut self, observed_count: u64) {
        if self.quarantined_change_count.is_some()
            && self.quarantined_change_count != Some(observed_count)
        {
            self.quarantined_change_count = None;
        }
    }

    /// 校验写回响应中的写回标识与请求一致
    ///
    /// @param request 已发送的结构化请求
    /// @param response 收到的响应消息
    /// @return 一致时返回 `None`，否则返回协议错误
    fn validate_write_identifier(
        &self,
        request: &HelperRequest,
        response: &HelperMessage,
    ) -> Option<HelperSupervisorError> {
        let expected_write_id = match request {
            HelperRequest::WriteText { write_id, .. }
            | HelperRequest::WriteRepresentations { write_id, .. } => *write_id,
            _ => return None,
        };
        let actual_write_id = match response {
            HelperMessage::WriteConfirmed { write_id, .. }
            | HelperMessage::WriteFailed { write_id, .. } => *write_id,
            _ => return None,
        };
        if actual_write_id == expected_write_id {
            None
        } else {
            Some(HelperSupervisorError::Protocol {
                operation: request.operation(),
                code: HelperErrorCode::HelperProtocolError,
            })
        }
    }

    /// 终止失败进程、安排退避并记录隔离与超时状态
    ///
    /// @param operation 失败的操作类别
    /// @param quarantine 失败时应隔离的变化计数
    /// @param error 对外返回的监督错误
    /// @return 原样返回的监督错误
    fn fail_process(
        &mut self,
        operation: HelperOperation,
        quarantine: Option<u64>,
        error: HelperSupervisorError,
    ) -> HelperSupervisorError {
        self.terminate_process();
        self.schedule_restart();
        self.consecutive_successes = 0;
        if operation == HelperOperation::ReadSnapshot {
            if let Some(change_count) = quarantine {
                self.quarantined_change_count = Some(change_count);
            }
        }
        if matches!(error, HelperSupervisorError::TimedOut { .. }) {
            self.last_timeout = Some(operation);
        } else {
            self.last_timeout = None;
        }
        error
    }

    /// 终止并回收当前进程
    fn terminate_process(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.terminate_and_reap();
        }
    }

    /// 安排下一次进程启动的退避时间
    fn schedule_restart(&mut self) {
        if self.is_shutdown_requested() {
            self.next_restart_at = None;
            return;
        }
        let delay = self.current_backoff();
        let now = self.clock.now();
        self.next_restart_at = Some(now.saturating_add(delay));
        self.restart_count = self.restart_count.saturating_add(1);
        let last_index = HELPER_RESTART_BACKOFF_MS.len() - 1;
        self.backoff_index = self.backoff_index.saturating_add(1).min(last_index);
    }

    /// 返回当前退避时长
    ///
    /// @return 当前退避时长
    fn current_backoff(&self) -> Duration {
        let index = self.backoff_index.min(HELPER_RESTART_BACKOFF_MS.len() - 1);
        Duration::from_millis(HELPER_RESTART_BACKOFF_MS[index])
    }

    /// 分配下一个单调请求标识
    ///
    /// @return 新请求标识
    fn allocate_request_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.next_request_id
    }

    /// 返回操作对应的超时配置
    ///
    /// @param operation 操作类别
    /// @return 超时时长
    fn timeout_for(&self, operation: HelperOperation) -> Duration {
        match operation {
            HelperOperation::Handshake => self.timeouts.handshake,
            HelperOperation::GetCapabilities => self.timeouts.capabilities,
            HelperOperation::ProbeChangeCount => self.timeouts.probe_change_count,
            HelperOperation::ReadSnapshot => self.timeouts.read_snapshot,
            HelperOperation::WriteText | HelperOperation::WriteRepresentations => {
                self.timeouts.write
            }
            HelperOperation::Shutdown => self.timeouts.shutdown,
        }
    }
}

impl<F, C> Drop for MacPasteboardHelperSupervisor<F, C> {
    /// 在监督状态机析构时终止并回收 helper 进程
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.terminate_and_reap();
        }
    }
}

/// 把传输错误映射为监督层错误
///
/// @param operation 当前操作类别
/// @param error 传输错误
/// @return 监督层错误
fn transport_error(
    operation: HelperOperation,
    error: HelperTransportError,
) -> HelperSupervisorError {
    match error {
        HelperTransportError::Closed => HelperSupervisorError::Transport {
            operation,
            code: HelperErrorCode::HelperProcessFailed,
        },
        HelperTransportError::Protocol(error) => HelperSupervisorError::Protocol {
            operation,
            code: error.code(),
        },
    }
}

/// 返回请求失败时需要隔离的变化计数
///
/// @param request 结构化请求
/// @return 快照读取请求返回预期变化计数，其余请求返回 `None`
fn quarantine_count(request: &HelperRequest) -> Option<u64> {
    match request {
        HelperRequest::ReadSnapshot { expected_count } => Some(*expected_count),
        _ => None,
    }
}

/// 判断响应消息是否匹配请求类别
///
/// @param request 结构化请求
/// @param message 响应消息
/// @return 匹配时返回 `true`
fn response_matches_request(request: &HelperRequest, message: &HelperMessage) -> bool {
    match request {
        HelperRequest::GetCapabilities => matches!(message, HelperMessage::Capabilities { .. }),
        HelperRequest::ProbeChangeCount => {
            matches!(
                message,
                HelperMessage::ChangeCount { .. } | HelperMessage::Unavailable { .. }
            )
        }
        HelperRequest::ReadSnapshot { .. } => matches!(
            message,
            HelperMessage::Stable { .. }
                | HelperMessage::Unsupported { .. }
                | HelperMessage::Stale { .. }
                | HelperMessage::Failed { .. }
        ),
        HelperRequest::WriteText { .. } | HelperRequest::WriteRepresentations { .. } => matches!(
            message,
            HelperMessage::WriteConfirmed { .. } | HelperMessage::WriteFailed { .. }
        ),
        HelperRequest::Shutdown => matches!(message, HelperMessage::Closing),
    }
}

/// 线程安全的 helper 客户端
///
/// 所有请求在内部互斥并按严格串行顺序执行，调用线程不会直接访问 AppKit
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub struct MacPasteboardHelperClient<F, C> {
    /// 受互斥保护的监督状态机
    supervisor: Mutex<MacPasteboardHelperSupervisor<F, C>>,
    /// 跨线程共享且无需获取监督锁即可设置的关闭信号
    shutdown_signal: Arc<AtomicBool>,
}

impl<F, C> MacPasteboardHelperClient<F, C>
where
    F: HelperProcessFactory,
    C: HelperClock,
{
    /// 创建 helper 客户端
    ///
    /// @param factory helper 进程工厂
    /// @param clock 单调时钟
    /// @param timeouts 各操作超时配置
    /// @return 线程安全的 helper 客户端
    pub fn new(factory: F, clock: C, timeouts: HelperTimeouts) -> Self {
        let supervisor = MacPasteboardHelperSupervisor::new(factory, clock, timeouts);
        let shutdown_signal = Arc::clone(&supervisor.shutdown_signal);
        Self {
            supervisor: Mutex::new(supervisor),
            shutdown_signal,
        }
    }

    /// 查询平台能力快照
    ///
    /// @return helper 能力快照
    /// @throws HelperSupervisorError 隔离、超时、传输或协议失败时返回
    pub fn capabilities(&self) -> Result<HelperCapabilities, HelperSupervisorError> {
        let message = self.request(HelperRequest::GetCapabilities)?;
        match message {
            HelperMessage::Capabilities {
                clipboard_available,
                source_app_available,
                appkit_available,
                error_code,
            } => Ok(HelperCapabilities {
                clipboard_available,
                source_app_available,
                appkit_available,
                error_code,
            }),
            _ => Err(unexpected_response(HelperOperation::GetCapabilities)),
        }
    }

    /// 返回能力快照，并在 helper 不健康时显式降级
    ///
    /// @return 可用能力快照或带稳定错误码的不可用快照
    pub fn capability_snapshot(&self) -> HelperCapabilities {
        match self.capabilities() {
            Ok(capabilities) => capabilities,
            Err(error) => HelperCapabilities {
                clipboard_available: false,
                source_app_available: false,
                appkit_available: false,
                error_code: Some(error.code()),
            },
        }
    }

    /// 探测当前剪切板变化计数
    ///
    /// @return 变化计数或不可用错误码
    /// @throws HelperSupervisorError 超时、传输或协议失败时返回
    pub fn probe_change_count(&self) -> Result<HelperProbeOutcome, HelperSupervisorError> {
        let message = self.request(HelperRequest::ProbeChangeCount)?;
        match message {
            HelperMessage::ChangeCount { value } => Ok(HelperProbeOutcome::ChangeCount(value)),
            HelperMessage::Unavailable { code } => Ok(HelperProbeOutcome::Unavailable(code)),
            _ => Err(unexpected_response(HelperOperation::ProbeChangeCount)),
        }
    }

    /// 在指定变化版本下读取完整快照
    ///
    /// @param expected_count 调用方预期读取的变化计数
    /// @return 稳定、未支持、过期或失败结果
    /// @throws HelperSupervisorError 隔离、超时、传输或协议失败时返回
    pub fn read_snapshot(
        &self,
        expected_count: u64,
    ) -> Result<HelperReadOutcome, HelperSupervisorError> {
        let message = self.request(HelperRequest::ReadSnapshot { expected_count })?;
        match message {
            HelperMessage::Stable {
                change_count,
                source_app,
                sensitive,
                groups,
            } => Ok(HelperReadOutcome::Stable(HelperSnapshot {
                change_count,
                source_app,
                sensitive,
                groups,
            })),
            HelperMessage::Unsupported { change_count } => {
                Ok(HelperReadOutcome::Unsupported { change_count })
            }
            HelperMessage::Stale { current_count } => {
                Ok(HelperReadOutcome::Stale { current_count })
            }
            HelperMessage::Failed {
                code,
                observed_count,
            } => Ok(HelperReadOutcome::Failed {
                code,
                observed_count,
            }),
            _ => Err(unexpected_response(HelperOperation::ReadSnapshot)),
        }
    }

    /// 写回纯文本并等待精确版本确认
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param text 待写回文本
    /// @return 写回确认或明确失败
    /// @throws HelperSupervisorError 超时、结果未知、传输或协议失败时返回
    pub fn write_text(
        &self,
        write_id: u64,
        text: impl Into<String>,
    ) -> Result<HelperWriteOutcome, HelperSupervisorError> {
        let message = self.request(HelperRequest::WriteText {
            write_id,
            text: text.into(),
        })?;
        map_write_outcome(message, HelperOperation::WriteText)
    }

    /// 写回多表示内容并等待精确版本确认
    ///
    /// @param write_id 调用方分配的写回标识
    /// @param mode 写回模式
    /// @param groups 保留原始 item 边界的表示分组
    /// @return 写回确认或明确失败
    /// @throws HelperSupervisorError 超时、结果未知、传输或协议失败时返回
    pub fn write_representations(
        &self,
        write_id: u64,
        mode: PasteMode,
        groups: Vec<Vec<ClipboardRepresentation>>,
    ) -> Result<HelperWriteOutcome, HelperSupervisorError> {
        let message = self.request(HelperRequest::WriteRepresentations {
            write_id,
            mode,
            groups,
        })?;
        map_write_outcome(message, HelperOperation::WriteRepresentations)
    }

    /// 请求 helper 关闭并回收进程
    ///
    /// @return 关闭成功时返回 `Ok`
    /// @throws HelperSupervisorError 关闭超时或协议失败时返回
    pub fn shutdown(&self) -> Result<(), HelperSupervisorError> {
        self.request_shutdown();
        self.lock_supervisor().shutdown()
    }

    /// 无锁发出关闭信号并阻止后续请求与 helper 重启
    pub fn request_shutdown(&self) {
        self.shutdown_signal.store(true, Ordering::Release);
    }

    /// 在限定时间内尝试取得监督锁并关闭 helper
    ///
    /// 监督锁在时限内仍被占用时立即返回超时错误，已发出的关闭信号由持锁线程或
    /// 父进程关闭标准输入管道后的 helper 退出流程完成回收
    ///
    /// @param timeout 等待监督锁及关闭确认的总时限
    /// @return 关闭请求成功完成或进程已回收时返回 `Ok`
    /// @throws HelperSupervisorError 未取得监督锁或关闭协议失败时返回
    pub fn shutdown_bounded(&self, timeout: Duration) -> Result<(), HelperSupervisorError> {
        self.request_shutdown();
        let started = Instant::now();
        loop {
            let mut supervisor = match self.supervisor.try_lock() {
                Ok(supervisor) => supervisor,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(HelperSupervisorError::TimedOut {
                            operation: HelperOperation::Shutdown,
                            code: HelperErrorCode::HelperTimedOut,
                        });
                    }
                    thread::sleep(remaining.min(Duration::from_millis(1)));
                    continue;
                }
            };
            let remaining = timeout.saturating_sub(started.elapsed());
            return supervisor.shutdown_with_timeout(remaining);
        }
    }

    /// 返回最近一次成功写回的精确变化计数
    ///
    /// @return 成功写回后的变化计数
    pub fn last_write_revision(&self) -> Option<u64> {
        self.lock_supervisor().last_write_revision()
    }

    /// 返回当前进程代次
    ///
    /// @return 进程代次
    pub fn generation(&self) -> u64 {
        self.lock_supervisor().generation()
    }

    /// 返回当前脱敏诊断快照
    ///
    /// @return 诊断快照
    pub fn diagnostics(&self) -> HelperSupervisorDiagnostics {
        self.lock_supervisor().diagnostics()
    }

    /// 执行一次结构化请求
    ///
    /// @param request 结构化请求
    /// @return 协议响应
    /// @throws HelperSupervisorError 隔离、超时、传输或协议失败时返回
    fn request(&self, request: HelperRequest) -> Result<HelperMessage, HelperSupervisorError> {
        if self.shutdown_signal.load(Ordering::Acquire) {
            return Err(HelperSupervisorError::Transport {
                operation: request.operation(),
                code: HelperErrorCode::HelperProcessFailed,
            });
        }
        self.lock_supervisor().request(request)
    }

    /// 获取监督状态机互斥锁
    ///
    /// @return 互斥锁守卫
    fn lock_supervisor(&self) -> MutexGuard<'_, MacPasteboardHelperSupervisor<F, C>> {
        self.supervisor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 把写回响应映射为写回结果
///
/// @param message 写回响应消息
/// @param operation 失败时使用的操作类别
/// @return 写回确认或失败结果
/// @throws HelperSupervisorError 收到非写回响应时返回协议错误
fn map_write_outcome(
    message: HelperMessage,
    operation: HelperOperation,
) -> Result<HelperWriteOutcome, HelperSupervisorError> {
    match message {
        HelperMessage::WriteConfirmed {
            write_id,
            before_count,
            after_count,
            backend,
        } => Ok(HelperWriteOutcome::Confirmed(HelperWriteReceipt {
            write_id,
            before_count,
            after_count,
            backend,
        })),
        HelperMessage::WriteFailed {
            write_id,
            code,
            observed_count,
        } => Ok(HelperWriteOutcome::Failed {
            write_id,
            code,
            observed_count,
        }),
        _ => Err(unexpected_response(operation)),
    }
}

/// 创建意外响应协议错误
///
/// @param operation 当前操作类别
/// @return 监督层协议错误
fn unexpected_response(operation: HelperOperation) -> HelperSupervisorError {
    HelperSupervisorError::Protocol {
        operation,
        code: HelperErrorCode::HelperProtocolError,
    }
}

/// 基于标准输入输出的 helper 子进程
///
/// @author LumaClip Contributors
/// @since 2026-12-27
struct StdioHelperProcess {
    /// 子进程句柄
    child: Option<Child>,
    /// 子进程标准输入
    stdin: Option<ChildStdin>,
    /// 读取线程发送的响应帧通道
    receiver: Receiver<Result<HelperFrame, HelperReadError>>,
    /// 读取标准输出的后台线程
    reader: Option<JoinHandle<()>>,
}

impl StdioHelperProcess {
    /// 启动指定路径的 helper 子进程
    ///
    /// @param executable helper 可执行文件路径
    /// @return 已建立管道的子进程包装
    /// @throws HelperErrorCode 进程或管道无法创建时返回
    fn spawn(executable: &Path) -> Result<Self, HelperErrorCode> {
        let mut child = Command::new(executable)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .spawn()
            .map_err(|_| HelperErrorCode::HelperProcessFailed)?;
        let stdin = child
            .stdin
            .take()
            .ok_or(HelperErrorCode::HelperProcessFailed)?;
        let stdout = child
            .stdout
            .take()
            .ok_or(HelperErrorCode::HelperProcessFailed)?;
        let (sender, receiver) = mpsc::channel();
        let reader = thread::spawn(move || read_helper_stdout(stdout, sender));
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            receiver,
            reader: Some(reader),
        })
    }
}

/// 持续读取 helper 标准输出并转发帧
///
/// @param stdout helper 标准输出
/// @param sender 响应帧通道发送端
fn read_helper_stdout(
    stdout: std::process::ChildStdout,
    sender: Sender<Result<HelperFrame, HelperReadError>>,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        let frame = read_frame(&mut reader);
        let terminal = frame.is_err();
        if sender.send(frame).is_err() || terminal {
            break;
        }
    }
}

impl HelperProcess for StdioHelperProcess {
    /// 向 helper 标准输入写入一帧
    ///
    /// @param frame 待发送帧
    /// @return 写入成功时返回 `Ok`
    /// @throws HelperTransportError 管道关闭或编码失败时返回
    fn send(&mut self, frame: &HelperFrame) -> Result<(), HelperTransportError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(HelperTransportError::Closed);
        };
        write_frame(stdin, frame).map_err(|error| {
            if error.code() == HelperErrorCode::HelperProcessFailed {
                HelperTransportError::Closed
            } else {
                HelperTransportError::Protocol(error)
            }
        })
    }

    /// 在指定超时内读取 helper 标准输出响应
    ///
    /// @param timeout 等待上限
    /// @return 解码后的响应帧
    /// @throws HelperReceiveError 超时、关闭或协议非法时返回
    fn recv_timeout(&mut self, timeout: Duration) -> Result<HelperFrame, HelperReceiveError> {
        match self.receiver.recv_timeout(timeout) {
            Ok(Ok(frame)) => Ok(frame),
            Ok(Err(HelperReadError::Closed)) => Err(HelperReceiveError::Closed),
            Ok(Err(HelperReadError::Protocol(error))) => Err(HelperReceiveError::Protocol(error)),
            Err(RecvTimeoutError::Timeout) => Err(HelperReceiveError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(HelperReceiveError::Closed),
        }
    }

    /// 关闭管道、终止并回收 helper 子进程和读取线程
    fn terminate_and_reap(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for StdioHelperProcess {
    /// 在子进程包装析构时确保回收资源
    fn drop(&mut self) {
        self.terminate_and_reap();
    }
}

/// 通过标准输入输出启动 helper 子进程的工厂
///
/// @author LumaClip Contributors
/// @since 2026-12-27
pub struct StdioHelperProcessFactory {
    /// helper 可执行文件路径
    executable: PathBuf,
}

impl StdioHelperProcessFactory {
    /// 创建基于指定可执行路径的工厂
    ///
    /// @param executable helper 可执行文件路径
    /// @return 进程工厂
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
        }
    }
}

impl HelperProcessFactory for StdioHelperProcessFactory {
    /// 启动新的 helper 子进程
    ///
    /// @return 标准输入输出传输的 helper 进程
    /// @throws HelperErrorCode 子进程无法启动时返回
    fn spawn(&mut self) -> Result<Box<dyn HelperProcess>, HelperErrorCode> {
        StdioHelperProcess::spawn(&self.executable)
            .map(|process| Box::new(process) as Box<dyn HelperProcess>)
    }
}

/// macOS pasteboard helper 可执行文件名称
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub const PASTEBOARD_HELPER_BINARY_NAME: &str = "lumaclip-macos-pasteboard-helper";

/// 把 helper 稳定错误码转换为端口错误
///
/// @param code helper 稳定错误码
/// @return 只携带稳定错误码与固定说明的端口错误
fn helper_port_error(code: HelperErrorCode) -> PortError {
    PortError::new(code.as_str(), helper_error_message(code))
}

/// 返回 helper 错误码对应的固定中文说明
///
/// @param code helper 稳定错误码
/// @return 不包含原始系统错误或剪切板正文的说明
fn helper_error_message(code: HelperErrorCode) -> &'static str {
    match code {
        HelperErrorCode::ClipboardUnavailable => "macOS 剪切板当前不可用",
        HelperErrorCode::ClipboardReadFailed => "无法读取 macOS 剪切板",
        HelperErrorCode::ClipboardWriteFailed => "无法写入 macOS 剪切板",
        HelperErrorCode::ClipboardWriteOutcomeUnknown => "无法确认 macOS 剪切板写回结果",
        HelperErrorCode::ClipboardSizeLimitExceeded => "剪切板对象超过单项大小限制",
        HelperErrorCode::ClipboardMetadataLimitExceeded => "剪切板元数据超过大小限制",
        HelperErrorCode::ClipboardItemLimitExceeded => "剪切板条目数量超过限制",
        HelperErrorCode::ClipboardTypeLimitExceeded => "剪切板类型数量超过限制",
        HelperErrorCode::HelperProtocolError => "macOS 剪切板 helper 响应无效",
        HelperErrorCode::HelperTimedOut => "macOS 剪切板 helper 请求超时",
        HelperErrorCode::HelperProcessFailed => "macOS 剪切板 helper 进程不可用",
        HelperErrorCode::HelperQuarantined => "当前变化版本读取失败，等待下一次剪切板变化",
    }
}

/// 把 helper 监督层错误转换为稳定端口错误
///
/// @param error helper 监督层错误
/// @return 写回结果未知或对应稳定错误码的端口错误
fn helper_supervisor_port_error(error: &HelperSupervisorError) -> PortError {
    if error.is_write_outcome_unknown() {
        return helper_port_error(HelperErrorCode::ClipboardWriteOutcomeUnknown);
    }
    helper_port_error(error.code())
}

/// 将 helper 错误码映射为强类型能力不可用原因
///
/// @param code helper 稳定错误码
/// @return 不包含原始系统错误或剪切板正文的强类型原因
fn helper_unavailable_reason(code: HelperErrorCode) -> CapabilityUnavailableReason {
    match code {
        HelperErrorCode::ClipboardUnavailable => {
            CapabilityUnavailableReason::MacosClipboardUnavailable
        }
        HelperErrorCode::ClipboardReadFailed => {
            CapabilityUnavailableReason::MacosClipboardReadFailed
        }
        HelperErrorCode::ClipboardWriteFailed => {
            CapabilityUnavailableReason::MacosClipboardWriteFailed
        }
        HelperErrorCode::ClipboardWriteOutcomeUnknown => {
            CapabilityUnavailableReason::MacosClipboardWriteOutcomeUnknown
        }
        HelperErrorCode::ClipboardSizeLimitExceeded => {
            CapabilityUnavailableReason::MacosClipboardSizeLimitExceeded
        }
        HelperErrorCode::ClipboardMetadataLimitExceeded => {
            CapabilityUnavailableReason::MacosClipboardMetadataLimitExceeded
        }
        HelperErrorCode::ClipboardItemLimitExceeded => {
            CapabilityUnavailableReason::MacosClipboardItemLimitExceeded
        }
        HelperErrorCode::ClipboardTypeLimitExceeded => {
            CapabilityUnavailableReason::MacosClipboardTypeLimitExceeded
        }
        HelperErrorCode::HelperProtocolError => {
            CapabilityUnavailableReason::MacosClipboardHelperProtocolError
        }
        HelperErrorCode::HelperTimedOut => {
            CapabilityUnavailableReason::MacosClipboardHelperTimedOut
        }
        HelperErrorCode::HelperProcessFailed => {
            CapabilityUnavailableReason::MacosClipboardHelperProcessFailed
        }
        HelperErrorCode::HelperQuarantined => {
            CapabilityUnavailableReason::MacosClipboardHelperQuarantined
        }
    }
}

/// 把 helper 能力布尔值转换为平台能力状态
///
/// @param available helper 是否声明能力可用
/// @param fallback_reason helper 未提供具体错误码时的强类型原因
/// @param error_code helper 返回的降级错误码
/// @return 平台能力状态
fn helper_capability_status(
    available: bool,
    fallback_reason: CapabilityUnavailableReason,
    error_code: Option<HelperErrorCode>,
) -> CapabilityStatus {
    if available {
        CapabilityStatus::Available
    } else {
        CapabilityStatus::Unavailable {
            reason: error_code
                .map(helper_unavailable_reason)
                .unwrap_or(fallback_reason),
        }
    }
}

/// 根据当前主程序路径推导同目录 helper 路径
///
/// @param current_exe 当前可执行文件路径
/// @return 同目录的 helper 可执行文件路径
/// @throws PortError 当前路径没有可用父目录时返回
pub fn sibling_pasteboard_helper_path(current_exe: &Path) -> Result<PathBuf, PortError> {
    let parent = current_exe
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| {
            PortError::new(
                HelperErrorCode::HelperProcessFailed.as_str(),
                "无法确定 macOS pasteboard helper 路径",
            )
        })?;
    Ok(parent.join(PASTEBOARD_HELPER_BINARY_NAME))
}

/// 解析与当前主程序同目录的 helper 可执行文件路径
///
/// @return 当前主程序同目录的 helper 路径
/// @throws PortError 无法读取当前可执行文件路径或推导父目录时返回
pub fn current_pasteboard_helper_path() -> Result<PathBuf, PortError> {
    let current_exe = std::env::current_exe().map_err(|_| {
        PortError::new(
            HelperErrorCode::HelperProcessFailed.as_str(),
            "无法确定当前 macOS 可执行文件路径",
        )
    })?;
    sibling_pasteboard_helper_path(&current_exe)
}

/// helper 适配器共享的轮询与写回状态
///
/// @author LumaClip Contributors
/// @since 2026-12-28
#[derive(Default)]
struct HelperClipboardState {
    /// 最近一次成功探测并消费的粘贴板变化计数
    last_change_count: Option<u64>,
    /// 下一次写回请求使用的标识
    next_write_id: u64,
}

/// 通过独立 helper 进程访问 macOS 剪切板的平台 API
///
/// 克隆会共享同一个 helper 客户端和轮询状态，便于采集端口与写回端口使用同一份
/// `NSPasteboard` 变化序列，同时保持所有 AppKit 访问都在 helper 主线程执行
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub struct MacPasteboardHelperClipboard<F, C> {
    /// 串行化 helper 请求的客户端
    client: Arc<MacPasteboardHelperClient<F, C>>,
    /// 轮询基线与写回标识状态
    state: Arc<Mutex<HelperClipboardState>>,
}

impl<F, C> Clone for MacPasteboardHelperClipboard<F, C> {
    /// 克隆共享 helper 客户端与状态句柄
    ///
    /// @return 指向同一 helper 客户端和状态的新适配器
    fn clone(&self) -> Self {
        Self {
            client: Arc::clone(&self.client),
            state: Arc::clone(&self.state),
        }
    }
}

impl<F, C> MacPasteboardHelperClipboard<F, C>
where
    F: HelperProcessFactory,
    C: HelperClock,
{
    /// 使用进程工厂、时钟和超时配置创建 helper 适配器
    ///
    /// @param factory helper 进程工厂
    /// @param clock 监督层单调时钟
    /// @param timeouts helper 请求超时配置
    /// @return 尚未启动 helper 的适配器
    pub fn new(factory: F, clock: C, timeouts: HelperTimeouts) -> Self {
        Self::from_client(MacPasteboardHelperClient::new(factory, clock, timeouts))
    }

    /// 使用已有 helper 客户端创建适配器
    ///
    /// @param client 已创建的 helper 客户端
    /// @return 共享该客户端的适配器
    fn from_client(client: MacPasteboardHelperClient<F, C>) -> Self {
        Self {
            client: Arc::new(client),
            state: Arc::new(Mutex::new(HelperClipboardState::default())),
        }
    }

    /// 返回 helper 监督层的脱敏诊断快照
    ///
    /// @return 当前代次、重启、隔离和最近写回诊断
    pub fn diagnostics(&self) -> HelperSupervisorDiagnostics {
        self.client.diagnostics()
    }

    /// 请求 helper 关闭并回收子进程
    ///
    /// @return 关闭成功时返回 `Ok`
    /// @throws HelperSupervisorError 关闭超时或协议失败时返回
    pub fn shutdown(&self) -> Result<(), HelperSupervisorError> {
        self.client.shutdown()
    }

    /// 无锁发出关闭信号并阻止后续请求与 helper 重启
    pub fn request_shutdown(&self) {
        self.client.request_shutdown();
    }

    /// 在限定时间内尝试取得监督锁并关闭 helper
    ///
    /// @param timeout 等待监督锁及关闭确认的总时限
    /// @return 关闭请求成功完成或进程已回收时返回 `Ok`
    /// @throws HelperSupervisorError 未取得监督锁或关闭协议失败时返回
    pub fn shutdown_bounded(&self, timeout: Duration) -> Result<(), HelperSupervisorError> {
        self.client.shutdown_bounded(timeout)
    }

    /// 分配下一个单调递增的写回标识
    ///
    /// @return 写回标识
    fn next_write_id(&self) -> u64 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.next_write_id = state.next_write_id.saturating_add(1);
        state.next_write_id
    }

    /// 返回轮询状态锁守卫
    ///
    /// @return 轮询与写回状态锁守卫
    fn state_guard(&self) -> MutexGuard<'_, HelperClipboardState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 把监督层轮询错误转换为结构化轮询失败
    ///
    /// @param error helper 监督层错误
    /// @param observed_change_count 调用前已经确认的变化计数
    /// @return 带稳定错误码与变化观察状态的轮询结果
    fn poll_failure_from_supervisor(
        &self,
        error: HelperSupervisorError,
        observed_change_count: Option<u64>,
    ) -> MacClipboardPoll {
        let (change_observed, change_count) = match &error {
            HelperSupervisorError::Quarantined { change_count } => (true, Some(*change_count)),
            _ => (observed_change_count.is_some(), observed_change_count),
        };
        MacClipboardPoll::Failed {
            error: helper_supervisor_port_error(&error),
            change_observed,
            change_count,
        }
    }

    /// 把 helper 写回结果转换为精确写回版本
    ///
    /// @param result helper 写回请求结果
    /// @return 写回确认时返回写回后的变化计数
    /// @throws PortError helper 明确失败或监督层失败时返回
    fn write_outcome_revision(
        result: Result<HelperWriteOutcome, HelperSupervisorError>,
    ) -> Result<Option<u64>, PortError> {
        match result {
            Ok(HelperWriteOutcome::Confirmed(receipt)) => Ok(Some(receipt.after_count)),
            Ok(HelperWriteOutcome::Failed { code, .. }) => Err(helper_port_error(code)),
            Err(error) => Err(helper_supervisor_port_error(&error)),
        }
    }
}

/// 使用标准输入输出传输的 macOS pasteboard helper 适配器
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub type StdioMacPasteboardHelperClipboard =
    MacPasteboardHelperClipboard<StdioHelperProcessFactory, MonotonicHelperClock>;

impl MacPasteboardHelperClipboard<StdioHelperProcessFactory, MonotonicHelperClock> {
    /// 使用指定 helper 可执行文件创建标准输入输出适配器
    ///
    /// @param executable helper 可执行文件路径
    /// @return 使用默认超时配置的适配器
    pub fn from_executable(executable: impl Into<PathBuf>) -> Self {
        Self::new(
            StdioHelperProcessFactory::new(executable),
            MonotonicHelperClock::default(),
            HelperTimeouts::default(),
        )
    }

    /// 使用与当前主程序同目录的 helper 创建适配器
    ///
    /// @return 使用默认超时配置的适配器
    /// @throws PortError 无法确定当前可执行文件同目录的 helper 路径时返回
    pub fn from_current_executable() -> Result<Self, PortError> {
        let executable = current_pasteboard_helper_path()?;
        Ok(Self::from_executable(executable))
    }
}

impl<F, C> MacClipboardApi for MacPasteboardHelperClipboard<F, C>
where
    F: HelperProcessFactory,
    C: HelperClock,
{
    /// 非阻塞轮询 helper 变化并将空闲结果转换为稳定错误
    ///
    /// 仅当 helper 已观察到新变化时返回快照，适配只提供阻塞读取契约的调用方
    ///
    /// @return helper 观察到的新剪切板快照
    /// @throws PortError 没有待消费变化或 helper 读取失败时返回
    fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError> {
        self.poll_change()?.ok_or_else(|| {
            PortError::new(
                "clipboard_no_change",
                "当前 helper 没有待消费的 macOS 剪切板变化",
            )
        })
    }

    /// 将结构化 helper 轮询结果映射为可选快照
    ///
    /// 空闲或不支持的类型返回 `None`，失败结果转为端口错误
    ///
    /// @return 有新变化时返回快照，空闲或不支持时返回 `None`
    /// @throws PortError 平台或 helper 轮询失败时返回
    fn poll_change(&mut self) -> Result<Option<MacClipboardSnapshot>, PortError> {
        match self.poll_change_outcome()? {
            MacClipboardPoll::Observed(snapshot) => Ok(Some(snapshot)),
            MacClipboardPoll::Idle | MacClipboardPoll::Unsupported { .. } => Ok(None),
            MacClipboardPoll::Failed { error, .. } => Err(error),
        }
    }

    /// 探测 helper 变化计数并在变化时读取完整快照
    ///
    /// 首次探测只建立变化基线；读取失败时保留变化已观察状态，超限结果推进基线避免重复读取同一对象
    ///
    /// @return 空闲、快照、不支持类型或带变化观察状态的失败结果
    /// @throws PortError 当前适配器不会返回错误
    fn poll_change_outcome(&mut self) -> Result<MacClipboardPoll, PortError> {
        let current_count = match self.client.probe_change_count() {
            Ok(HelperProbeOutcome::ChangeCount(value)) => value,
            Ok(HelperProbeOutcome::Unavailable(code)) => {
                return Ok(MacClipboardPoll::Failed {
                    error: helper_port_error(code),
                    change_observed: false,
                    change_count: None,
                });
            }
            Err(error) => {
                return Ok(self.poll_failure_from_supervisor(error, None));
            }
        };
        let last_change_count = self.state_guard().last_change_count;
        match last_change_count {
            None => {
                self.state_guard().last_change_count = Some(current_count);
                return Ok(MacClipboardPoll::Idle);
            }
            Some(last_change_count) if last_change_count == current_count => {
                return Ok(MacClipboardPoll::Idle);
            }
            Some(_) => {}
        }
        match self.client.read_snapshot(current_count) {
            Ok(HelperReadOutcome::Stable(snapshot)) => {
                let change_count = snapshot.change_count;
                self.state_guard().last_change_count = Some(change_count);
                let representations = ClipboardRepresentations::from_groups(snapshot.groups);
                Ok(MacClipboardPoll::Observed(
                    MacClipboardSnapshot::with_representations(
                        change_count,
                        representations,
                        snapshot.source_app,
                        now_ms(),
                        snapshot.sensitive,
                    ),
                ))
            }
            Ok(HelperReadOutcome::Unsupported { change_count }) => {
                self.state_guard().last_change_count = Some(change_count);
                Ok(MacClipboardPoll::Unsupported { change_count })
            }
            Ok(HelperReadOutcome::Stale { .. }) => Ok(MacClipboardPoll::Idle),
            Ok(HelperReadOutcome::Failed {
                code,
                observed_count,
            }) => {
                if code == HelperErrorCode::ClipboardSizeLimitExceeded {
                    self.state_guard().last_change_count =
                        Some(observed_count.unwrap_or(current_count));
                }
                Ok(MacClipboardPoll::Failed {
                    error: helper_port_error(code),
                    change_observed: true,
                    change_count: observed_count.or(Some(current_count)),
                })
            }
            Err(error) => Ok(self.poll_failure_from_supervisor(error, Some(current_count))),
        }
    }

    /// 通过 helper 写回纯文本并丢弃精确版本结果
    ///
    /// @param text 待写回的纯文本
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError helper 写回失败或结果未知时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError> {
        self.write_text_with_revision(text).map(|_| ())
    }

    /// 通过 helper 写回纯文本并返回写回后的精确变化计数
    ///
    /// @param text 待写回的纯文本
    /// @return helper 确认写回后返回写回后的变化计数
    /// @throws PortError helper 写回失败或结果未知时返回
    fn write_text_with_revision(&mut self, text: &str) -> Result<Option<u64>, PortError> {
        let write_id = self.next_write_id();
        let result = self.client.write_text(write_id, text.to_owned());
        Self::write_outcome_revision(result)
    }

    /// 通过 helper 写回全部表示并丢弃精确版本结果
    ///
    /// @param representations 待写回的内容表示集合
    /// @param mode 写回模式
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError helper 写回失败或结果未知时返回
    fn write_representations(
        &mut self,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        self.write_representations_with_revision(representations, mode)
            .map(|_| ())
    }

    /// 通过 helper 写回全部表示并返回写回后的精确变化计数
    ///
    /// 按原始 item 分组构造写回载荷，保留平台上的独立 item 边界
    ///
    /// @param representations 待写回的内容表示集合
    /// @param mode 写回模式
    /// @return helper 确认写回后返回写回后的变化计数
    /// @throws PortError helper 写回失败或结果未知时返回
    fn write_representations_with_revision(
        &mut self,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<Option<u64>, PortError> {
        let groups = representations
            .groups()
            .into_iter()
            .map(|group| group.into_iter().cloned().collect())
            .collect();
        let write_id = self.next_write_id();
        let result = self.client.write_representations(write_id, mode, groups);
        Self::write_outcome_revision(result)
    }

    /// 将 helper 能力探测结果转换为宿主端口能力快照
    ///
    /// helper 仅负责剪切板和来源应用能力，辅助功能、自动粘贴与前台窗口能力由宿主单独探测
    ///
    /// @return macOS 剪切板能力状态
    fn capabilities(&self) -> MacClipboardCapabilities {
        let capabilities = self.client.capability_snapshot();
        MacClipboardCapabilities {
            clipboard: helper_capability_status(
                capabilities.clipboard_available,
                CapabilityUnavailableReason::MacosClipboardUnavailable,
                capabilities.error_code,
            ),
            source_app: helper_capability_status(
                capabilities.source_app_available,
                CapabilityUnavailableReason::MacosSourceAppUnavailable,
                None,
            ),
            accessibility: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HostProbedSeparately,
            },
            auto_paste: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HostProbedSeparately,
            },
            foreground_window: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HostProbedSeparately,
            },
        }
    }

    /// 探测 helper 当前变化计数
    ///
    /// helper 不可用或探测失败时返回 `None`，避免中断调用方写回流程
    ///
    /// @return 可取得时的当前粘贴板变化计数
    fn current_change_count(&mut self) -> Option<u64> {
        match self.client.probe_change_count() {
            Ok(HelperProbeOutcome::ChangeCount(value)) => Some(value),
            Ok(HelperProbeOutcome::Unavailable(_)) | Err(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::{MacTextCapture, MacTextClipboardAdapter};
    use crate::ClipboardPort;
    use clipboard_domain::{ClipKind, ClipRecord};
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    /// 测试用握手结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Clone, Debug)]
    enum FakeHandshake {
        /// 返回正常版本
        Ready,
        /// 返回不匹配的版本
        WrongVersion,
        /// 不返回响应
        Timeout,
        /// 在指定延迟后返回正常版本
        Delayed(Duration),
        /// 在握手前关闭连接
        Closed,
        /// 返回非法帧
        ProtocolError,
    }

    /// 测试用单次响应脚本
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Clone, Debug)]
    enum FakeReply {
        /// 返回指定消息
        Message(HelperMessage),
        /// 在指定延迟后返回指定消息
        Delayed {
            /// 模拟的响应延迟
            delay: Duration,
            /// 延迟后返回的消息
            message: HelperMessage,
        },
        /// 等待超时
        Timeout,
        /// 关闭连接
        Closed,
        /// 返回协议错误
        ProtocolError,
    }

    /// 测试用单个假进程配置
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Clone, Debug)]
    struct FakeProcessConfig {
        /// 握手行为
        handshake: FakeHandshake,
        /// 按顺序消费的响应
        replies: VecDeque<FakeReply>,
        /// 脚本耗尽后的默认响应
        default_reply: FakeReply,
    }

    impl FakeProcessConfig {
        /// 创建正常握手的假进程配置
        ///
        /// @param replies 按顺序消费的响应
        /// @param default_reply 默认响应
        /// @return 假进程配置
        fn ready(replies: Vec<FakeReply>, default_reply: FakeReply) -> Self {
            Self {
                handshake: FakeHandshake::Ready,
                replies: replies.into(),
                default_reply,
            }
        }
    }

    /// 假工厂的共享可观察状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[derive(Default)]
    struct FakeFactoryState {
        /// 启动次数
        spawn_count: usize,
        /// 终止回收次数
        killed_count: usize,
        /// 累计发送的消息
        sent: Vec<HelperMessage>,
    }

    /// 测试用客户端类型
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    type TestClient = MacPasteboardHelperClient<FakeFactory, FakeClock>;

    /// 假工厂共享状态句柄
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    type FactoryStateHandle = Arc<Mutex<FakeFactoryState>>;

    /// 假时钟共享状态句柄
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    type ClockStateHandle = Arc<Mutex<FakeClockState>>;

    /// 可脚本化的假 helper 进程工厂
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct FakeFactory {
        /// 所有假进程共享的可观察状态
        state: Arc<Mutex<FakeFactoryState>>,
        /// 待启动进程配置
        configs: VecDeque<FakeProcessConfig>,
    }

    impl FakeFactory {
        /// 创建假工厂与可观察状态句柄
        ///
        /// @param configs 待启动进程配置
        /// @return 假工厂和共享状态
        fn new(configs: Vec<FakeProcessConfig>) -> (Self, Arc<Mutex<FakeFactoryState>>) {
            let state = Arc::new(Mutex::new(FakeFactoryState::default()));
            (
                Self {
                    state: Arc::clone(&state),
                    configs: configs.into(),
                },
                state,
            )
        }
    }

    impl HelperProcessFactory for FakeFactory {
        /// 启动下一个脚本化假进程
        ///
        /// @return 假进程
        /// @throws HelperErrorCode 当前假工厂不会返回错误
        fn spawn(&mut self) -> Result<Box<dyn HelperProcess>, HelperErrorCode> {
            let mut state = self.state.lock().expect("假工厂状态锁应可用");
            state.spawn_count += 1;
            drop(state);
            let config = self.configs.pop_front().unwrap_or_else(|| {
                FakeProcessConfig::ready(
                    Vec::new(),
                    FakeReply::Message(HelperMessage::Unavailable {
                        code: HelperErrorCode::ClipboardUnavailable,
                    }),
                )
            });
            Ok(Box::new(FakeProcess {
                state: Arc::clone(&self.state),
                config,
                pending: None,
            }))
        }
    }

    /// 可脚本化的假 helper 进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct FakeProcess {
        /// 共享可观察状态
        state: Arc<Mutex<FakeFactoryState>>,
        /// 当前进程脚本
        config: FakeProcessConfig,
        /// 等待接收的请求标识与响应
        pending: Option<(u64, FakeReply)>,
    }

    impl HelperProcess for FakeProcess {
        /// 记录发送的请求并生成脚本化响应
        ///
        /// @param frame 待发送帧
        /// @return 总是成功
        /// @throws HelperTransportError 当前假进程不会返回错误
        fn send(&mut self, frame: &HelperFrame) -> Result<(), HelperTransportError> {
            let reply = if matches!(frame.message, HelperMessage::Hello { .. }) {
                match self.config.handshake {
                    FakeHandshake::Ready => FakeReply::Message(HelperMessage::Ready {
                        protocol_version: HELPER_PROTOCOL_VERSION,
                    }),
                    FakeHandshake::WrongVersion => FakeReply::Message(HelperMessage::Ready {
                        protocol_version: HELPER_PROTOCOL_VERSION.saturating_add(1),
                    }),
                    FakeHandshake::Timeout => FakeReply::Timeout,
                    FakeHandshake::Delayed(delay) => FakeReply::Delayed {
                        delay,
                        message: HelperMessage::Ready {
                            protocol_version: HELPER_PROTOCOL_VERSION,
                        },
                    },
                    FakeHandshake::Closed => FakeReply::Closed,
                    FakeHandshake::ProtocolError => FakeReply::ProtocolError,
                }
            } else {
                self.config
                    .replies
                    .pop_front()
                    .unwrap_or_else(|| self.config.default_reply.clone())
            };
            self.state
                .lock()
                .expect("假工厂状态锁应可用")
                .sent
                .push(frame.message.clone());
            self.pending = Some((frame.request_id, reply));
            Ok(())
        }

        /// 返回脚本化的下一次响应
        ///
        /// @param timeout 等待响应的超时
        /// @return 响应帧或脚本化错误
        /// @throws HelperReceiveError 脚本化超时、关闭或协议错误时返回
        fn recv_timeout(&mut self, timeout: Duration) -> Result<HelperFrame, HelperReceiveError> {
            let Some((request_id, reply)) = self.pending.take() else {
                return Err(HelperReceiveError::Closed);
            };
            match reply {
                FakeReply::Message(message) => Ok(HelperFrame {
                    request_id,
                    message,
                }),
                FakeReply::Delayed { delay, message } if delay <= timeout => Ok(HelperFrame {
                    request_id,
                    message,
                }),
                FakeReply::Delayed { .. } => Err(HelperReceiveError::Timeout),
                FakeReply::Timeout => Err(HelperReceiveError::Timeout),
                FakeReply::Closed => Err(HelperReceiveError::Closed),
                FakeReply::ProtocolError => {
                    Err(HelperReceiveError::Protocol(HelperProtocolError::new(
                        HelperErrorCode::HelperProtocolError,
                        "fake_protocol_error",
                    )))
                }
            }
        }

        /// 记录一次终止回收
        fn terminate_and_reap(&mut self) {
            self.pending = None;
            self.state.lock().expect("假工厂状态锁应可用").killed_count += 1;
        }
    }

    /// 假时钟的可观察状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct FakeClockState {
        /// 当前单调时间
        now: Duration,
        /// 累计等待时长
        sleeps: Vec<Duration>,
    }

    /// 可确定性推进的假时钟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    struct FakeClock {
        /// 共享可观察状态
        state: Arc<Mutex<FakeClockState>>,
    }

    impl FakeClock {
        /// 创建假时钟与可观察状态句柄
        ///
        /// @return 假时钟和共享状态
        fn new() -> (Self, Arc<Mutex<FakeClockState>>) {
            let state = Arc::new(Mutex::new(FakeClockState {
                now: Duration::ZERO,
                sleeps: Vec::new(),
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    impl HelperClock for FakeClock {
        /// 返回当前假时间
        ///
        /// @return 当前假时间
        fn now(&mut self) -> Duration {
            self.state.lock().expect("假时钟状态锁应可用").now
        }

        /// 记录等待时长并推进假时间
        ///
        /// @param duration 等待时长
        fn sleep(&mut self, duration: Duration) {
            let mut state = self.state.lock().expect("假时钟状态锁应可用");
            state.sleeps.push(duration);
            state.now = state.now.saturating_add(duration);
        }
    }

    /// 在退避等待时写入关闭信号的假时钟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct SignalOnSleepClock {
        /// 委托推进假时间的内部时钟
        inner: FakeClock,
        /// 退避等待开始时写入的共享关闭信号
        shutdown_signal: Arc<AtomicBool>,
    }

    impl HelperClock for SignalOnSleepClock {
        /// 返回内部假时钟的当前时间
        ///
        /// @return 当前假时间
        fn now(&mut self) -> Duration {
            self.inner.now()
        }

        /// 记录退避信号并推进内部假时间
        ///
        /// @param duration 退避等待时长
        fn sleep(&mut self, duration: Duration) {
            self.shutdown_signal.store(true, Ordering::Release);
            self.inner.sleep(duration);
        }
    }

    /// 可在探测请求响应阶段阻塞的假 helper 进程共享状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[derive(Default)]
    struct BlockingRequestState {
        /// 假进程启动次数
        spawn_count: usize,
        /// 假进程终止回收次数
        killed_count: usize,
    }

    /// 可在探测请求响应阶段阻塞的假 helper 进程工厂
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct BlockingRequestFactory {
        /// 与假进程共享的可观察状态
        state: Arc<Mutex<BlockingRequestState>>,
        /// 请求进入阻塞阶段时通知测试
        entered: Sender<()>,
        /// 测试放行阻塞请求的接收端
        release: Arc<Mutex<Receiver<()>>>,
    }

    impl HelperProcessFactory for BlockingRequestFactory {
        /// 启动一个会在探测响应阶段阻塞的假进程
        ///
        /// @return 假 helper 进程
        /// @throws HelperErrorCode 当前假工厂不会返回错误
        fn spawn(&mut self) -> Result<Box<dyn HelperProcess>, HelperErrorCode> {
            self.state.lock().expect("阻塞状态锁应可用").spawn_count += 1;
            Ok(Box::new(BlockingRequestProcess {
                state: Arc::clone(&self.state),
                entered: self.entered.clone(),
                release: Arc::clone(&self.release),
                pending: None,
            }))
        }
    }

    /// 会在探测响应阶段阻塞的假 helper 进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct BlockingRequestProcess {
        /// 与假工厂共享的可观察状态
        state: Arc<Mutex<BlockingRequestState>>,
        /// 请求进入阻塞阶段时通知测试
        entered: Sender<()>,
        /// 测试放行阻塞请求的接收端
        release: Arc<Mutex<Receiver<()>>>,
        /// 当前等待接收的请求标识与消息
        pending: Option<(u64, HelperMessage)>,
    }

    impl HelperProcess for BlockingRequestProcess {
        /// 记录请求消息并准备对应响应
        ///
        /// @param frame 待发送帧
        /// @return 总是返回成功
        /// @throws HelperTransportError 当前假进程不会返回错误
        fn send(&mut self, frame: &HelperFrame) -> Result<(), HelperTransportError> {
            self.pending = Some((frame.request_id, frame.message.clone()));
            Ok(())
        }

        /// 立即完成握手并在探测请求上等待测试放行
        ///
        /// @param _timeout 未使用的等待超时
        /// @return 响应帧或测试等待超时
        /// @throws HelperReceiveError 没有待响应请求、等待放行超时或协议状态非法时返回
        fn recv_timeout(&mut self, _timeout: Duration) -> Result<HelperFrame, HelperReceiveError> {
            let Some((request_id, message)) = self.pending.take() else {
                return Err(HelperReceiveError::Closed);
            };
            match message {
                HelperMessage::Hello { .. } => Ok(HelperFrame {
                    request_id,
                    message: HelperMessage::Ready {
                        protocol_version: HELPER_PROTOCOL_VERSION,
                    },
                }),
                HelperMessage::ProbeChangeCount => {
                    let _ = self.entered.send(());
                    self.release
                        .lock()
                        .expect("阻塞放行锁应可用")
                        .recv_timeout(Duration::from_secs(2))
                        .map_err(|_| HelperReceiveError::Timeout)?;
                    Ok(HelperFrame {
                        request_id,
                        message: HelperMessage::ChangeCount { value: 7 },
                    })
                }
                _ => Err(HelperReceiveError::Closed),
            }
        }

        /// 记录一次终止回收
        fn terminate_and_reap(&mut self) {
            self.pending = None;
            self.state.lock().expect("阻塞状态锁应可用").killed_count += 1;
        }
    }

    /// 创建测试用超时配置
    ///
    /// @return 缩短但语义完整的超时配置
    fn test_timeouts() -> HelperTimeouts {
        HelperTimeouts {
            handshake: Duration::from_millis(10),
            capabilities: Duration::from_millis(10),
            probe_change_count: Duration::from_millis(10),
            read_snapshot: Duration::from_millis(20),
            write: Duration::from_millis(15),
            shutdown: Duration::from_millis(10),
        }
    }

    /// 创建单条消息假响应
    ///
    /// @param message 响应消息
    /// @return 假响应
    fn message_reply(message: HelperMessage) -> FakeReply {
        FakeReply::Message(message)
    }

    /// 创建带假工厂与假时钟的客户端
    ///
    /// @param configs 假进程配置
    /// @return 客户端、工厂状态与时钟状态
    fn test_client(
        configs: Vec<FakeProcessConfig>,
    ) -> (TestClient, FactoryStateHandle, ClockStateHandle) {
        let (factory, factory_state) = FakeFactory::new(configs);
        let (clock, clock_state) = FakeClock::new();
        (
            MacPasteboardHelperClient::new(factory, clock, test_timeouts()),
            factory_state,
            clock_state,
        )
    }

    /// 构造测试用多表示分组
    ///
    /// @return 含文本、图片和文件表示的独立 item 分组
    fn sample_groups() -> Vec<Vec<ClipboardRepresentation>> {
        vec![
            vec![
                ClipboardRepresentation::PlainText("hello".into()),
                ClipboardRepresentation::Html("<p>hello</p>".into()),
            ],
            vec![ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3, 4],
            }],
            vec![ClipboardRepresentation::File {
                name: "report.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: "file:///tmp/report.txt".into(),
            }],
        ]
    }

    /// 假 helper 后端的可观察状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Default)]
    struct FakeHelperBackendState {
        /// 能力查询次数
        capabilities_calls: usize,
        /// 变化计数探测次数
        probe_calls: usize,
        /// 快照请求携带的预期计数
        snapshot_expected_counts: Vec<u64>,
        /// 纯文本写回请求
        text_writes: Vec<(u64, String)>,
        /// 多表示写回请求
        representation_writes: Vec<(u64, PasteMode, Vec<Vec<ClipboardRepresentation>>)>,
    }

    /// 可确定性验证请求分发的假 helper 后端
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct FakeHelperBackend {
        /// 共享可观察状态
        state: Arc<Mutex<FakeHelperBackendState>>,
        /// 快照读取返回的表示分组
        snapshot_groups: Vec<Vec<ClipboardRepresentation>>,
    }

    impl FakeHelperBackend {
        /// 创建假 helper 后端及共享状态句柄
        ///
        /// @return 假后端和共享状态
        fn new() -> (Self, Arc<Mutex<FakeHelperBackendState>>) {
            let state = Arc::new(Mutex::new(FakeHelperBackendState::default()));
            (
                Self {
                    state: Arc::clone(&state),
                    snapshot_groups: sample_groups(),
                },
                state,
            )
        }
    }

    impl HelperBackend for FakeHelperBackend {
        /// 返回固定可用能力并记录调用
        ///
        /// @return 可用 helper 能力快照
        fn capabilities(&mut self) -> HelperCapabilities {
            self.state
                .lock()
                .expect("假后端状态锁应可用")
                .capabilities_calls += 1;
            HelperCapabilities {
                clipboard_available: true,
                source_app_available: true,
                appkit_available: true,
                error_code: None,
            }
        }

        /// 返回固定变化计数并记录调用
        ///
        /// @return 变化计数 42
        fn probe_change_count(&mut self) -> HelperProbeOutcome {
            self.state.lock().expect("假后端状态锁应可用").probe_calls += 1;
            HelperProbeOutcome::ChangeCount(42)
        }

        /// 记录预期计数并返回固定稳定快照
        ///
        /// @param expected_count 调用方预期读取的变化计数
        /// @return 稳定快照
        fn read_snapshot(&mut self, expected_count: u64) -> HelperReadOutcome {
            self.state
                .lock()
                .expect("假后端状态锁应可用")
                .snapshot_expected_counts
                .push(expected_count);
            HelperReadOutcome::Stable(HelperSnapshot {
                change_count: expected_count,
                source_app: Some(SourceApp {
                    process_name: "Notes".into(),
                    display_name: Some("Notes".into()),
                }),
                sensitive: SensitiveState::Excluded,
                groups: self.snapshot_groups.clone(),
            })
        }

        /// 记录纯文本写回并返回固定精确版本
        ///
        /// @param write_id 调用方分配的写回标识
        /// @param text 待写回文本
        /// @return 写回确认
        fn write_text(&mut self, write_id: u64, text: String) -> HelperWriteOutcome {
            self.state
                .lock()
                .expect("假后端状态锁应可用")
                .text_writes
                .push((write_id, text));
            HelperWriteOutcome::Confirmed(HelperWriteReceipt {
                write_id,
                before_count: 42,
                after_count: 43,
                backend: "fake".into(),
            })
        }

        /// 记录多表示写回并返回固定精确版本
        ///
        /// @param write_id 调用方分配的写回标识
        /// @param mode 写回模式
        /// @param groups 保留 item 边界的表示分组
        /// @return 写回确认
        fn write_representations(
            &mut self,
            write_id: u64,
            mode: PasteMode,
            groups: Vec<Vec<ClipboardRepresentation>>,
        ) -> HelperWriteOutcome {
            self.state
                .lock()
                .expect("假后端状态锁应可用")
                .representation_writes
                .push((write_id, mode, groups));
            HelperWriteOutcome::Confirmed(HelperWriteReceipt {
                write_id,
                before_count: 43,
                after_count: 44,
                backend: "fake".into(),
            })
        }
    }

    /// 构造带有效帧头的原始帧
    ///
    /// @param kind 消息种类编号
    /// @param payload 载荷字节
    /// @return 完整帧字节
    fn raw_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&HELPER_FRAME_MAGIC);
        frame.extend_from_slice(&HELPER_PROTOCOL_VERSION.to_le_bytes());
        frame.push(kind);
        frame.push(0);
        frame.extend_from_slice(&7u64.to_le_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    /// 验证主要请求与响应可以往返编码
    ///
    #[test]
    fn frame_roundtrip_preserves_grouped_representations_and_write_receipt() {
        let messages = vec![
            HelperMessage::Hello {
                protocol_version: HELPER_PROTOCOL_VERSION,
                binary_version: "0.1.0".into(),
            },
            HelperMessage::Ready {
                protocol_version: HELPER_PROTOCOL_VERSION,
            },
            HelperMessage::GetCapabilities,
            HelperMessage::Capabilities {
                clipboard_available: true,
                source_app_available: false,
                appkit_available: true,
                error_code: Some(HelperErrorCode::ClipboardUnavailable),
            },
            HelperMessage::ProbeChangeCount,
            HelperMessage::ChangeCount { value: 42 },
            HelperMessage::ReadSnapshot { expected_count: 42 },
            HelperMessage::Stable {
                change_count: 42,
                source_app: Some(SourceApp {
                    process_name: "Notes".into(),
                    display_name: Some("Notes".into()),
                }),
                sensitive: SensitiveState::Normal,
                groups: sample_groups(),
            },
            HelperMessage::Unsupported { change_count: 43 },
            HelperMessage::Stale { current_count: 44 },
            HelperMessage::Failed {
                code: HelperErrorCode::ClipboardReadFailed,
                observed_count: Some(45),
            },
            HelperMessage::WriteText {
                write_id: 9,
                text: "hello".into(),
            },
            HelperMessage::WriteRepresentations {
                write_id: 10,
                mode: PasteMode::PlainText,
                groups: sample_groups(),
            },
            HelperMessage::WriteConfirmed {
                write_id: 10,
                before_count: 45,
                after_count: 46,
                backend: "appkit".into(),
            },
            HelperMessage::WriteFailed {
                write_id: 11,
                code: HelperErrorCode::ClipboardWriteFailed,
                observed_count: Some(46),
            },
            HelperMessage::Shutdown,
            HelperMessage::Closing,
        ];
        for (index, message) in messages.into_iter().enumerate() {
            let frame = HelperFrame {
                request_id: index as u64 + 1,
                message,
            };
            let bytes = encode_frame(&frame).expect("编码应成功");
            let decoded = decode_frame(&bytes).expect("解码应成功");
            assert_eq!(decoded, frame);
        }
    }

    /// 验证截断帧头和截断载荷都返回协议错误
    ///
    #[test]
    fn frame_decode_rejects_truncated_header_and_payload() {
        let frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::Hello {
                protocol_version: HELPER_PROTOCOL_VERSION,
                binary_version: "test".into(),
            },
        };
        let bytes = encode_frame(&frame).expect("编码应成功");
        let header_error = decode_frame(&bytes[..10]).expect_err("截断帧头应失败");
        assert_eq!(header_error.code(), HelperErrorCode::HelperProtocolError);
        assert_eq!(header_error.reason(), "truncated_header");
        let payload_error = decode_frame(&bytes[..bytes.len() - 1]).expect_err("截断载荷应失败");
        assert_eq!(payload_error.reason(), "truncated_payload");
    }

    /// 验证非法魔数、版本、标志和未知种类都会被拒绝
    ///
    #[test]
    fn frame_decode_rejects_invalid_header_fields() {
        let valid = raw_frame(KIND_GET_CAPABILITIES, &[]);
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            decode_frame(&bad_magic)
                .expect_err("魔数错误应失败")
                .reason(),
            "invalid_magic"
        );
        let mut bad_version = valid.clone();
        bad_version[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            decode_frame(&bad_version)
                .expect_err("版本错误应失败")
                .reason(),
            "unsupported_protocol_version"
        );
        let mut bad_flags = valid.clone();
        bad_flags[7] = 1;
        assert_eq!(
            decode_frame(&bad_flags)
                .expect_err("标志错误应失败")
                .reason(),
            "unsupported_flags"
        );
        let mut bad_kind = valid;
        bad_kind[6] = 0xff;
        assert_eq!(
            decode_frame(&bad_kind)
                .expect_err("未知种类应失败")
                .reason(),
            "unknown_kind"
        );
    }

    /// 验证超大声明长度在分配载荷前被拒绝
    ///
    #[test]
    fn frame_decode_rejects_oversized_declared_payload_before_allocation() {
        let mut header = Vec::new();
        header.extend_from_slice(&HELPER_FRAME_MAGIC);
        header.extend_from_slice(&HELPER_PROTOCOL_VERSION.to_le_bytes());
        header.push(KIND_GET_CAPABILITIES);
        header.push(0);
        header.extend_from_slice(&1u64.to_le_bytes());
        header.extend_from_slice(&(u32::MAX).to_le_bytes());
        let error = decode_frame(&header).expect_err("超大长度应失败");
        assert_eq!(error.reason(), "wire_frame_too_large");
        let mut reader = Cursor::new(header);
        match read_frame(&mut reader) {
            Err(HelperReadError::Protocol(error)) => {
                assert_eq!(error.reason(), "wire_frame_too_large");
            }
            other => panic!("预期协议错误，实际为 {other:?}"),
        }
    }

    /// 验证非法 UTF-8、空正文和尾随字节都会被拒绝
    ///
    #[test]
    fn frame_decode_rejects_invalid_utf8_empty_body_and_trailing_bytes() {
        let mut invalid_utf8_payload = Vec::new();
        invalid_utf8_payload.extend_from_slice(&1u16.to_le_bytes());
        invalid_utf8_payload.extend_from_slice(&2u32.to_le_bytes());
        invalid_utf8_payload.extend_from_slice(&[0xff, 0xfe]);
        let invalid_utf8 = raw_frame(KIND_HELLO, &invalid_utf8_payload);
        assert_eq!(
            decode_frame(&invalid_utf8)
                .expect_err("非法 UTF-8 应失败")
                .reason(),
            "invalid_utf8"
        );
        let empty_text_payload = [0u8; 12];
        let empty_text = raw_frame(KIND_WRITE_TEXT, &empty_text_payload);
        assert_eq!(
            decode_frame(&empty_text)
                .expect_err("空正文应失败")
                .reason(),
            "empty_body"
        );
        let mut trailing_payload = Vec::new();
        trailing_payload.extend_from_slice(&7u64.to_le_bytes());
        trailing_payload.push(0);
        let trailing = raw_frame(KIND_READ_SNAPSHOT, &trailing_payload);
        assert_eq!(
            decode_frame(&trailing)
                .expect_err("尾随字节应失败")
                .reason(),
            "trailing_payload_bytes"
        );
    }

    /// 验证内容与元数据预算边界以及错误码
    ///
    #[test]
    fn frame_encode_enforces_content_metadata_item_and_type_limits() {
        let exact_content = "a".repeat(MAX_CLIPBOARD_OBJECT_BYTES);
        let exact_frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteText {
                write_id: 1,
                text: exact_content,
            },
        };
        let bytes = encode_frame(&exact_frame).expect("精确内容上限应允许");
        assert!(bytes.len() <= HELPER_MAX_WIRE_FRAME_BYTES);

        let oversized_frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteText {
                write_id: 1,
                text: "a".repeat(MAX_CLIPBOARD_OBJECT_BYTES + 1),
            },
        };
        assert_eq!(
            encode_frame(&oversized_frame)
                .expect_err("超限内容应失败")
                .code(),
            HelperErrorCode::ClipboardSizeLimitExceeded
        );

        let metadata_frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteRepresentations {
                write_id: 1,
                mode: PasteMode::Default,
                groups: vec![vec![ClipboardRepresentation::Image {
                    mime_type: "m".repeat(HELPER_MAX_METADATA_BYTES + 1),
                    data: vec![1],
                }]],
            },
        };
        assert_eq!(
            encode_frame(&metadata_frame)
                .expect_err("超限元数据应失败")
                .code(),
            HelperErrorCode::ClipboardMetadataLimitExceeded
        );

        let too_many_items = (0..=HELPER_MAX_ITEM_ENTRIES)
            .map(|index| vec![ClipboardRepresentation::PlainText(format!("v{index}"))])
            .collect::<Vec<_>>();
        let item_frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteRepresentations {
                write_id: 1,
                mode: PasteMode::Default,
                groups: too_many_items,
            },
        };
        assert_eq!(
            encode_frame(&item_frame)
                .expect_err("超限 item 应失败")
                .code(),
            HelperErrorCode::ClipboardItemLimitExceeded
        );

        let too_many_types =
            vec![ClipboardRepresentation::PlainText("x".into()); HELPER_MAX_TYPE_ENTRIES + 1];
        let type_frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteRepresentations {
                write_id: 1,
                mode: PasteMode::Default,
                groups: vec![too_many_types],
            },
        };
        assert_eq!(
            encode_frame(&type_frame)
                .expect_err("超限类型应失败")
                .code(),
            HelperErrorCode::ClipboardTypeLimitExceeded
        );
    }

    /// 验证空写回请求与空 item 分组不能编码
    ///
    #[test]
    fn frame_encode_rejects_empty_write_requests_and_empty_groups() {
        let empty_text = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteText {
                write_id: 1,
                text: String::new(),
            },
        };
        assert_eq!(
            encode_frame(&empty_text)
                .expect_err("空文本应失败")
                .reason(),
            "empty_body"
        );
        let empty_groups = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteRepresentations {
                write_id: 1,
                mode: PasteMode::Default,
                groups: Vec::new(),
            },
        };
        assert_eq!(
            encode_frame(&empty_groups)
                .expect_err("空分组应失败")
                .reason(),
            "empty_body"
        );
        let empty_group = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteRepresentations {
                write_id: 1,
                mode: PasteMode::Default,
                groups: vec![Vec::new()],
            },
        };
        assert_eq!(
            encode_frame(&empty_group)
                .expect_err("空 item 分组应失败")
                .reason(),
            "empty_item_group"
        );
    }

    /// 验证解码端独立执行内容、元数据、item 与类型预算
    ///
    #[test]
    fn frame_decode_enforces_same_content_metadata_item_and_type_budgets() {
        let exact_frame = HelperFrame {
            request_id: 1,
            message: HelperMessage::WriteText {
                write_id: 1,
                text: "a".repeat(MAX_CLIPBOARD_OBJECT_BYTES),
            },
        };
        let exact_bytes = encode_frame(&exact_frame).expect("精确上限编码应成功");
        let decoded = decode_frame(&exact_bytes).expect("精确上限解码应成功");
        match decoded.message {
            HelperMessage::WriteText { text, .. } => {
                assert_eq!(text.len(), MAX_CLIPBOARD_OBJECT_BYTES);
            }
            other => panic!("预期 WriteText，实际为 {other:?}"),
        }

        let mut oversized_payload = Vec::new();
        oversized_payload.extend_from_slice(&1u64.to_le_bytes());
        oversized_payload
            .extend_from_slice(&((MAX_CLIPBOARD_OBJECT_BYTES + 1) as u32).to_le_bytes());
        oversized_payload.resize(
            oversized_payload.len() + MAX_CLIPBOARD_OBJECT_BYTES + 1,
            b'a',
        );
        let oversized = raw_frame(KIND_WRITE_TEXT, &oversized_payload);
        assert_eq!(
            decode_frame(&oversized)
                .expect_err("解码超限内容应失败")
                .code(),
            HelperErrorCode::ClipboardSizeLimitExceeded
        );

        let metadata_length = HELPER_MAX_METADATA_BYTES + 1;
        let mut metadata_payload = Vec::new();
        metadata_payload.extend_from_slice(&1u64.to_le_bytes());
        metadata_payload.push(0);
        metadata_payload.extend_from_slice(&1u32.to_le_bytes());
        metadata_payload.extend_from_slice(&1u32.to_le_bytes());
        metadata_payload.push(3);
        metadata_payload.extend_from_slice(&(metadata_length as u32).to_le_bytes());
        metadata_payload.resize(metadata_payload.len() + metadata_length, b'm');
        metadata_payload.extend_from_slice(&1u32.to_le_bytes());
        metadata_payload.push(1);
        let metadata_frame = raw_frame(KIND_WRITE_REPRESENTATIONS, &metadata_payload);
        assert_eq!(
            decode_frame(&metadata_frame)
                .expect_err("解码超限元数据应失败")
                .code(),
            HelperErrorCode::ClipboardMetadataLimitExceeded
        );

        let mut item_payload = Vec::new();
        item_payload.extend_from_slice(&1u64.to_le_bytes());
        item_payload.push(0);
        item_payload.extend_from_slice(&((HELPER_MAX_ITEM_ENTRIES + 1) as u32).to_le_bytes());
        let item_frame = raw_frame(KIND_WRITE_REPRESENTATIONS, &item_payload);
        assert_eq!(
            decode_frame(&item_frame)
                .expect_err("解码超限 item 应失败")
                .code(),
            HelperErrorCode::ClipboardItemLimitExceeded
        );

        let mut type_payload = Vec::new();
        type_payload.extend_from_slice(&1u64.to_le_bytes());
        type_payload.push(0);
        type_payload.extend_from_slice(&1u32.to_le_bytes());
        type_payload.extend_from_slice(&((HELPER_MAX_TYPE_ENTRIES + 1) as u32).to_le_bytes());
        let type_frame = raw_frame(KIND_WRITE_REPRESENTATIONS, &type_payload);
        assert_eq!(
            decode_frame(&type_frame)
                .expect_err("解码超限类型应失败")
                .code(),
            HelperErrorCode::ClipboardTypeLimitExceeded
        );

        let mut empty_group_payload = Vec::new();
        empty_group_payload.extend_from_slice(&1u64.to_le_bytes());
        empty_group_payload.push(0);
        empty_group_payload.extend_from_slice(&1u32.to_le_bytes());
        empty_group_payload.extend_from_slice(&0u32.to_le_bytes());
        let empty_group_frame = raw_frame(KIND_WRITE_REPRESENTATIONS, &empty_group_payload);
        assert_eq!(
            decode_frame(&empty_group_frame)
                .expect_err("空 item 分组解码应失败")
                .reason(),
            "empty_item_group"
        );
    }

    /// 验证 helper 会话拒绝重复的请求标识
    ///
    #[test]
    fn helper_session_rejects_duplicate_request_id() {
        let mut input = Vec::new();
        for request in [
            HelperFrame {
                request_id: 1,
                message: HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: "test".into(),
                },
            },
            HelperFrame {
                request_id: 2,
                message: HelperMessage::GetCapabilities,
            },
            HelperFrame {
                request_id: 2,
                message: HelperMessage::GetCapabilities,
            },
        ] {
            input.extend_from_slice(&encode_frame(&request).expect("请求编码应成功"));
        }
        let mut output = Vec::new();
        let error =
            serve_helper_io(&mut Cursor::new(input), &mut output).expect_err("重复请求标识应失败");
        assert_eq!(error.reason(), "duplicate_request_id");
    }

    /// 验证 helper 会话在大量请求后仍拒绝重复与乱序的请求标识
    ///
    #[test]
    fn helper_session_rejects_replayed_and_out_of_order_request_ids_after_many_requests() {
        const REQUEST_COUNT: u64 = 20_000;
        const SKIPPED_REQUEST_ID: u64 = 100;

        let mut session = HelperSession::new(UnavailableHelperBackend);
        let (ready, close) = session
            .handle_frame(HelperFrame {
                request_id: 1,
                message: HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: "test".into(),
                },
            })
            .expect("握手应成功");
        assert_eq!(ready.request_id, 1);
        assert!(!close);

        let mut last_request_id = 1;
        for request_id in 2..=REQUEST_COUNT + 1 {
            if request_id == SKIPPED_REQUEST_ID {
                continue;
            }
            let (response, close) = session
                .handle_frame(HelperFrame {
                    request_id,
                    message: HelperMessage::ProbeChangeCount,
                })
                .expect("单调递增请求应成功");
            assert_eq!(response.request_id, request_id);
            assert!(!close);
            last_request_id = request_id;
        }

        for rejected_request_id in [
            SKIPPED_REQUEST_ID,
            1,
            2,
            last_request_id - 1,
            last_request_id,
        ] {
            let error = session
                .handle_frame(HelperFrame {
                    request_id: rejected_request_id,
                    message: HelperMessage::ProbeChangeCount,
                })
                .expect_err("重复或乱序请求应被拒绝");
            assert_eq!(error.code(), HelperErrorCode::HelperProtocolError);
            assert_eq!(error.reason(), "duplicate_request_id");
        }

        let (response, close) = session
            .handle_frame(HelperFrame {
                request_id: last_request_id + 1,
                message: HelperMessage::ProbeChangeCount,
            })
            .expect("拒绝异常请求后新的递增请求应成功");
        assert_eq!(response.request_id, last_request_id + 1);
        assert!(!close);
    }

    /// 验证占位 helper 会话完成握手、能力降级和关闭
    ///
    #[test]
    fn placeholder_helper_session_answers_handshake_capabilities_and_shutdown() {
        let mut input = Vec::new();
        let requests = vec![
            HelperFrame {
                request_id: 1,
                message: HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: "test".into(),
                },
            },
            HelperFrame {
                request_id: 2,
                message: HelperMessage::GetCapabilities,
            },
            HelperFrame {
                request_id: 3,
                message: HelperMessage::ProbeChangeCount,
            },
            HelperFrame {
                request_id: 4,
                message: HelperMessage::ReadSnapshot { expected_count: 1 },
            },
            HelperFrame {
                request_id: 5,
                message: HelperMessage::WriteText {
                    write_id: 7,
                    text: "hello".into(),
                },
            },
            HelperFrame {
                request_id: 6,
                message: HelperMessage::Shutdown,
            },
        ];
        for request in &requests {
            input.extend_from_slice(&encode_frame(request).expect("请求编码应成功"));
        }
        let mut output = Vec::new();
        let mut reader = Cursor::new(input);
        serve_helper_io(&mut reader, &mut output).expect("占位会话应正常结束");
        let mut responses = Vec::new();
        let mut cursor = Cursor::new(output);
        loop {
            match read_frame(&mut cursor) {
                Ok(frame) => responses.push(frame),
                Err(HelperReadError::Closed) => break,
                Err(error) => panic!("响应解码失败: {error:?}"),
            }
        }
        assert_eq!(responses.len(), 6);
        assert_eq!(
            responses[0].message,
            HelperMessage::Ready {
                protocol_version: HELPER_PROTOCOL_VERSION
            }
        );
        assert_eq!(
            responses[1].message,
            HelperMessage::Capabilities {
                clipboard_available: false,
                source_app_available: false,
                appkit_available: false,
                error_code: Some(HelperErrorCode::ClipboardUnavailable),
            }
        );
        assert_eq!(
            responses[2].message,
            HelperMessage::Unavailable {
                code: HelperErrorCode::ClipboardUnavailable
            }
        );
        assert_eq!(
            responses[3].message,
            HelperMessage::Failed {
                code: HelperErrorCode::ClipboardUnavailable,
                observed_count: None,
            }
        );
        assert_eq!(
            responses[4].message,
            HelperMessage::WriteFailed {
                write_id: 7,
                code: HelperErrorCode::ClipboardUnavailable,
                observed_count: None,
            }
        );
        assert_eq!(responses[5].message, HelperMessage::Closing);
        for (request, response) in requests.iter().zip(responses.iter()) {
            assert_eq!(request.request_id, response.request_id);
        }
    }

    /// 验证 helper 输入在帧边界 EOF 时正常退出
    ///
    #[test]
    fn placeholder_helper_session_exits_cleanly_on_eof() {
        let mut output = Vec::new();
        let mut empty = Cursor::new(Vec::new());
        serve_helper_io(&mut empty, &mut output).expect("空输入应按 EOF 正常退出");
        assert!(output.is_empty());

        let hello = encode_frame(&HelperFrame {
            request_id: 1,
            message: HelperMessage::Hello {
                protocol_version: HELPER_PROTOCOL_VERSION,
                binary_version: "test".into(),
            },
        })
        .expect("握手编码应成功");
        let mut reader = Cursor::new(hello);
        let mut output = Vec::new();
        serve_helper_io(&mut reader, &mut output).expect("握手后 EOF 应正常退出");
        let ready = read_frame(&mut Cursor::new(output)).expect("应写出 Ready");
        assert_eq!(
            ready.message,
            HelperMessage::Ready {
                protocol_version: HELPER_PROTOCOL_VERSION
            }
        );
    }

    /// 验证 macOS 能力状态映射不会泄露原始不可用原因
    ///
    #[test]
    fn helper_capabilities_map_mac_status_without_leaking_reasons() {
        assert_eq!(
            helper_capabilities_from_mac(&MacClipboardCapabilities::available()),
            HelperCapabilities {
                clipboard_available: true,
                source_app_available: true,
                appkit_available: true,
                error_code: None,
            }
        );

        let mut unavailable = MacClipboardCapabilities::available();
        unavailable.clipboard = CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::Unknown,
        };
        unavailable.source_app = CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::Unknown,
        };
        let mapped = helper_capabilities_from_mac(&unavailable);
        assert_eq!(
            mapped,
            HelperCapabilities {
                clipboard_available: false,
                source_app_available: false,
                appkit_available: false,
                error_code: Some(HelperErrorCode::ClipboardUnavailable),
            }
        );

        let mut source_app_unavailable = MacClipboardCapabilities::available();
        source_app_unavailable.source_app = CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
        };
        assert_eq!(
            helper_capabilities_from_mac(&source_app_unavailable),
            HelperCapabilities {
                clipboard_available: true,
                source_app_available: false,
                appkit_available: true,
                error_code: None,
            }
        );
    }

    /// 验证快照映射保留独立 item 分组并只暴露稳定错误码
    ///
    #[test]
    fn helper_read_mapping_preserves_groups_and_allowlists_errors() {
        use crate::macos::MacClipboardSnapshot;

        let grouped = ClipboardRepresentations::from_groups(vec![
            vec![ClipboardRepresentation::PlainText("first".into())],
            vec![
                ClipboardRepresentation::PlainText("second".into()),
                ClipboardRepresentation::Html("<p>second</p>".into()),
            ],
        ]);
        let snapshot = MacClipboardSnapshot::with_representations(
            77,
            grouped,
            Some(SourceApp {
                process_name: "Notes".into(),
                display_name: Some("Notes".into()),
            }),
            1_000,
            SensitiveState::Excluded,
        );
        assert_eq!(
            helper_read_outcome_from_native(MacClipboardSnapshotRead::Stable(snapshot)),
            HelperReadOutcome::Stable(HelperSnapshot {
                change_count: 77,
                source_app: Some(SourceApp {
                    process_name: "Notes".into(),
                    display_name: Some("Notes".into()),
                }),
                sensitive: SensitiveState::Excluded,
                groups: vec![
                    vec![ClipboardRepresentation::PlainText("first".into())],
                    vec![
                        ClipboardRepresentation::PlainText("second".into()),
                        ClipboardRepresentation::Html("<p>second</p>".into()),
                    ],
                ],
            })
        );
        assert_eq!(
            helper_read_outcome_from_native(MacClipboardSnapshotRead::Unsupported {
                change_count: 78,
            }),
            HelperReadOutcome::Unsupported { change_count: 78 }
        );
        assert_eq!(
            helper_read_outcome_from_native(MacClipboardSnapshotRead::Stale { current_count: 79 }),
            HelperReadOutcome::Stale { current_count: 79 }
        );
        assert_eq!(
            helper_read_outcome_from_native(MacClipboardSnapshotRead::Failed {
                error: PortError::new(CLIPBOARD_SIZE_LIMIT_ERROR_CODE, "internal-size-detail",),
                observed_count: Some(77),
            }),
            HelperReadOutcome::Failed {
                code: HelperErrorCode::ClipboardSizeLimitExceeded,
                observed_count: Some(77),
            }
        );
        assert_eq!(
            helper_read_outcome_from_native(MacClipboardSnapshotRead::Failed {
                error: PortError::new("unknown_internal_error", "internal-detail"),
                observed_count: None,
            }),
            HelperReadOutcome::Failed {
                code: HelperErrorCode::ClipboardReadFailed,
                observed_count: None,
            }
        );
        assert_eq!(
            helper_probe_outcome_from_result(Err(PortError::new(
                "native_clipboard_unavailable",
                "internal-detail",
            ))),
            HelperProbeOutcome::Unavailable(HelperErrorCode::ClipboardUnavailable)
        );
        assert_eq!(
            helper_probe_outcome_from_result(Err(PortError::new(
                "unknown_internal_error",
                "internal-detail",
            ))),
            HelperProbeOutcome::Unavailable(HelperErrorCode::ClipboardReadFailed)
        );
    }

    /// 验证写回映射只在计数完整时确认版本并区分结果未知
    ///
    #[test]
    fn helper_write_mapping_requires_exact_revision_and_marks_unknown_outcome() {
        assert_eq!(
            helper_write_outcome_from_native(
                9,
                MacClipboardNativeWriteOutcome::Confirmed {
                    before_count: 5,
                    after_count: 6,
                },
            ),
            HelperWriteOutcome::Confirmed(HelperWriteReceipt {
                write_id: 9,
                before_count: 5,
                after_count: 6,
                backend: "appkit".into(),
            })
        );
        assert_eq!(
            helper_write_outcome_from_native(
                9,
                MacClipboardNativeWriteOutcome::Failed {
                    error: PortError::new("clipboard_write_failed", "internal-detail"),
                    observed_count: Some(6),
                },
            ),
            HelperWriteOutcome::Failed {
                write_id: 9,
                code: HelperErrorCode::ClipboardWriteFailed,
                observed_count: Some(6),
            }
        );
        assert_eq!(
            helper_write_outcome_from_native(
                9,
                MacClipboardNativeWriteOutcome::OutcomeUnknown {
                    observed_count: Some(5),
                },
            ),
            HelperWriteOutcome::Failed {
                write_id: 9,
                code: HelperErrorCode::ClipboardWriteOutcomeUnknown,
                observed_count: Some(5),
            }
        );
        assert_eq!(
            helper_write_outcome_from_native(
                9,
                MacClipboardNativeWriteOutcome::Failed {
                    error: PortError::new("unknown_internal_error", "internal-detail"),
                    observed_count: None,
                },
            ),
            HelperWriteOutcome::Failed {
                write_id: 9,
                code: HelperErrorCode::ClipboardWriteFailed,
                observed_count: None,
            }
        );
    }

    /// 验证纯文本模式使用安全回退且默认模式保留独立 item 分组
    ///
    #[test]
    fn plain_text_write_mode_uses_safe_fallback_and_default_preserves_item_groups() {
        let groups = vec![
            vec![
                ClipboardRepresentation::PlainText("first".into()),
                ClipboardRepresentation::Html("<p>first</p>".into()),
            ],
            vec![ClipboardRepresentation::PlainText("second".into())],
        ];
        let default = prepare_native_write_representations(PasteMode::Default, groups.clone())
            .expect("默认模式应保留全部表示");
        assert_eq!(default.len(), 3);
        assert_eq!(default.groups().len(), 2);

        let plain = prepare_native_write_representations(PasteMode::PlainText, groups)
            .expect("纯文本模式应提取安全文本");
        assert_eq!(
            plain.as_slice(),
            &[ClipboardRepresentation::PlainText("first".into())]
        );
        assert_eq!(plain.groups().len(), 1);

        let html_only = vec![vec![ClipboardRepresentation::Html(
            "<p>Hello world</p>".into(),
        )]];
        let fallback = prepare_native_write_representations(PasteMode::PlainText, html_only)
            .expect("HTML 应能回退为纯文本");
        assert!(matches!(
            fallback.as_slice(),
            [ClipboardRepresentation::PlainText(_)]
        ));

        let image_only = vec![vec![ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        }]];
        assert_eq!(
            prepare_native_write_representations(PasteMode::PlainText, image_only)
                .expect_err("纯图片不能伪造纯文本"),
            HelperErrorCode::ClipboardWriteFailed
        );
    }

    /// 验证可注入后端会话完整分发所有请求并返回对应响应
    ///
    #[test]
    fn helper_session_dispatches_all_requests_to_injected_backend() {
        let (backend, state) = FakeHelperBackend::new();
        let requests = vec![
            HelperFrame {
                request_id: 1,
                message: HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: "test".into(),
                },
            },
            HelperFrame {
                request_id: 2,
                message: HelperMessage::GetCapabilities,
            },
            HelperFrame {
                request_id: 3,
                message: HelperMessage::ProbeChangeCount,
            },
            HelperFrame {
                request_id: 4,
                message: HelperMessage::ReadSnapshot { expected_count: 42 },
            },
            HelperFrame {
                request_id: 5,
                message: HelperMessage::WriteText {
                    write_id: 9,
                    text: "hello".into(),
                },
            },
            HelperFrame {
                request_id: 6,
                message: HelperMessage::WriteRepresentations {
                    write_id: 10,
                    mode: PasteMode::Default,
                    groups: sample_groups(),
                },
            },
            HelperFrame {
                request_id: 7,
                message: HelperMessage::Shutdown,
            },
        ];
        let mut input = Vec::new();
        for request in &requests {
            input.extend_from_slice(&encode_frame(request).expect("请求编码应成功"));
        }
        let mut output = Vec::new();
        serve_helper_io_with_backend(&mut Cursor::new(input), &mut output, backend)
            .expect("注入后端会话应正常结束");
        let mut responses = Vec::new();
        let mut cursor = Cursor::new(output);
        loop {
            match read_frame(&mut cursor) {
                Ok(frame) => responses.push(frame),
                Err(HelperReadError::Closed) => break,
                Err(error) => panic!("响应解码失败: {error:?}"),
            }
        }
        assert_eq!(responses.len(), 7);
        assert_eq!(
            responses[0].message,
            HelperMessage::Ready {
                protocol_version: HELPER_PROTOCOL_VERSION
            }
        );
        assert_eq!(
            responses[1].message,
            HelperMessage::Capabilities {
                clipboard_available: true,
                source_app_available: true,
                appkit_available: true,
                error_code: None,
            }
        );
        assert_eq!(
            responses[2].message,
            HelperMessage::ChangeCount { value: 42 }
        );
        assert_eq!(
            responses[3].message,
            HelperMessage::Stable {
                change_count: 42,
                source_app: Some(SourceApp {
                    process_name: "Notes".into(),
                    display_name: Some("Notes".into()),
                }),
                sensitive: SensitiveState::Excluded,
                groups: sample_groups(),
            }
        );
        assert_eq!(
            responses[4].message,
            HelperMessage::WriteConfirmed {
                write_id: 9,
                before_count: 42,
                after_count: 43,
                backend: "fake".into(),
            }
        );
        assert_eq!(
            responses[5].message,
            HelperMessage::WriteConfirmed {
                write_id: 10,
                before_count: 43,
                after_count: 44,
                backend: "fake".into(),
            }
        );
        assert_eq!(responses[6].message, HelperMessage::Closing);
        for (request, response) in requests.iter().zip(responses.iter()) {
            assert_eq!(request.request_id, response.request_id);
        }

        let state = state.lock().expect("假后端状态锁应可用");
        assert_eq!(state.capabilities_calls, 1);
        assert_eq!(state.probe_calls, 1);
        assert_eq!(state.snapshot_expected_counts, vec![42]);
        assert_eq!(state.text_writes, vec![(9, "hello".to_owned())]);
        assert_eq!(
            state.representation_writes,
            vec![(10, PasteMode::Default, sample_groups())]
        );
    }

    /// 验证输入线程转发帧与 EOF 且主线程事件循环在响应间驱动 RunLoop
    ///
    #[test]
    fn helper_event_loop_pumps_run_loop_between_requests() {
        let hello = HelperFrame {
            request_id: 1,
            message: HelperMessage::Hello {
                protocol_version: HELPER_PROTOCOL_VERSION,
                binary_version: "test".into(),
            },
        };
        let encoded = encode_frame(&hello).expect("握手编码应成功");
        let (reader_sender, reader_receiver) = mpsc::channel();
        read_helper_stdin(
            Cursor::new(encoded),
            reader_sender,
            Arc::new(AtomicBool::new(true)),
        );
        match reader_receiver
            .recv_timeout(Duration::from_millis(100))
            .expect("应收到握手帧")
        {
            HelperInputEvent::Frame(frame) => assert_eq!(frame, hello),
            other => panic!("预期握手帧，实际为 {other:?}"),
        }
        assert!(matches!(
            reader_receiver
                .recv_timeout(Duration::from_millis(100))
                .expect("应收到 EOF 事件"),
            HelperInputEvent::Closed
        ));

        let (sender, receiver) = mpsc::channel();
        sender
            .send(HelperInputEvent::Frame(hello))
            .expect("发送握手事件应成功");
        sender
            .send(HelperInputEvent::Frame(HelperFrame {
                request_id: 2,
                message: HelperMessage::GetCapabilities,
            }))
            .expect("发送能力请求应成功");
        sender
            .send(HelperInputEvent::Closed)
            .expect("发送 EOF 事件应成功");
        let (backend, _state) = FakeHelperBackend::new();
        let mut output = Vec::new();
        let mut pump_calls = 0usize;
        serve_helper_events_with_backend(&receiver, &mut output, backend, || {
            pump_calls += 1;
        })
        .expect("事件循环应正常结束");
        assert_eq!(pump_calls, 2);
        let mut cursor = Cursor::new(output);
        let ready = read_frame(&mut cursor).expect("应写出 Ready");
        assert_eq!(
            ready.message,
            HelperMessage::Ready {
                protocol_version: HELPER_PROTOCOL_VERSION
            }
        );
        let capabilities = read_frame(&mut cursor).expect("应写出能力响应");
        assert_eq!(
            capabilities.message,
            HelperMessage::Capabilities {
                clipboard_available: true,
                source_app_available: true,
                appkit_available: true,
                error_code: None,
            }
        );
    }

    /// 验证写回成功记录精确版本且明确失败不会重启进程
    ///
    #[test]
    fn client_records_exact_write_revision_and_returns_explicit_failure_without_restart() {
        let (client, factory_state, clock_state) = test_client(vec![FakeProcessConfig::ready(
            vec![
                message_reply(HelperMessage::WriteConfirmed {
                    write_id: 11,
                    before_count: 5,
                    after_count: 6,
                    backend: "appkit".into(),
                }),
                message_reply(HelperMessage::WriteFailed {
                    write_id: 12,
                    code: HelperErrorCode::ClipboardWriteFailed,
                    observed_count: Some(6),
                }),
            ],
            FakeReply::Timeout,
        )]);
        let confirmed = client.write_text(11, "hello").expect("写回应返回确认结果");
        assert_eq!(
            confirmed,
            HelperWriteOutcome::Confirmed(HelperWriteReceipt {
                write_id: 11,
                before_count: 5,
                after_count: 6,
                backend: "appkit".into(),
            })
        );
        assert_eq!(client.last_write_revision(), Some(6));
        assert_eq!(client.generation(), 1);
        assert_eq!(client.diagnostics().last_write_revision, Some(6));

        let failed = client
            .write_text(12, "bad")
            .expect("明确失败应作为正常结果返回");
        assert_eq!(
            failed,
            HelperWriteOutcome::Failed {
                write_id: 12,
                code: HelperErrorCode::ClipboardWriteFailed,
                observed_count: Some(6),
            }
        );
        assert_eq!(client.last_write_revision(), Some(6));
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(factory_state.killed_count, 0);
        assert_eq!(
            factory_state.sent,
            vec![
                HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: env!("CARGO_PKG_VERSION").to_owned(),
                },
                HelperMessage::WriteText {
                    write_id: 11,
                    text: "hello".into(),
                },
                HelperMessage::WriteText {
                    write_id: 12,
                    text: "bad".into(),
                },
            ]
        );
        assert!(clock_state
            .lock()
            .expect("假时钟状态锁应可用")
            .sleeps
            .is_empty());
    }

    /// 验证写回超时返回结果未知且不会重试同一写回
    ///
    #[test]
    fn write_timeout_returns_unknown_without_retry_or_success_revision() {
        let (client, factory_state, _clock_state) = test_client(vec![FakeProcessConfig::ready(
            vec![FakeReply::Timeout],
            FakeReply::Timeout,
        )]);
        let error = client
            .write_text(7, "secret")
            .expect_err("写回超时不应返回确认");
        assert_eq!(error.code(), HelperErrorCode::ClipboardWriteOutcomeUnknown);
        assert!(error.is_write_outcome_unknown());
        assert_eq!(error.operation(), Some(HelperOperation::WriteText));
        assert_eq!(client.last_write_revision(), None);
        assert_eq!(client.generation(), 1);
        assert_eq!(
            client.diagnostics().last_timeout,
            Some(HelperOperation::WriteText)
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(factory_state.killed_count, 1);
        assert_eq!(
            factory_state.sent,
            vec![
                HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: env!("CARGO_PKG_VERSION").to_owned(),
                },
                HelperMessage::WriteText {
                    write_id: 7,
                    text: "secret".into(),
                },
            ]
        );
    }

    /// 验证读取超时后同一变化版本被隔离，只有观察到新计数才解除
    ///
    #[test]
    fn read_timeout_quarantines_same_change_count_until_probe_observes_change() {
        let (client, factory_state, clock_state) = test_client(vec![
            FakeProcessConfig::ready(vec![FakeReply::Timeout], FakeReply::Timeout),
            FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::ChangeCount { value: 41 }),
                    message_reply(HelperMessage::ChangeCount { value: 42 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 42,
                        source_app: Some(SourceApp {
                            process_name: "Notes".into(),
                            display_name: Some("Notes".into()),
                        }),
                        sensitive: SensitiveState::Normal,
                        groups: vec![vec![ClipboardRepresentation::PlainText("ok".into())]],
                    }),
                ],
                FakeReply::Timeout,
            ),
        ]);
        let first = client.read_snapshot(41).expect_err("首次读取应超时");
        assert_eq!(first.code(), HelperErrorCode::HelperTimedOut);
        assert_eq!(first.operation(), Some(HelperOperation::ReadSnapshot));
        assert_eq!(client.diagnostics().quarantined_change_count, Some(41));
        assert_eq!(
            factory_state
                .lock()
                .expect("假工厂状态锁应可用")
                .spawn_count,
            1
        );

        let blocked = client.read_snapshot(41).expect_err("同一失败计数应被隔离");
        assert_eq!(
            blocked,
            HelperSupervisorError::Quarantined { change_count: 41 }
        );
        assert_eq!(
            factory_state
                .lock()
                .expect("假工厂状态锁应可用")
                .spawn_count,
            1
        );
        assert!(clock_state
            .lock()
            .expect("假时钟状态锁应可用")
            .sleeps
            .is_empty());

        let same_probe = client.probe_change_count().expect("探测应成功");
        assert_eq!(same_probe, HelperProbeOutcome::ChangeCount(41));
        assert_eq!(client.diagnostics().quarantined_change_count, Some(41));
        let still_blocked = client.read_snapshot(41).expect_err("计数未变时仍应隔离");
        assert_eq!(
            still_blocked,
            HelperSupervisorError::Quarantined { change_count: 41 }
        );

        let changed_probe = client.probe_change_count().expect("第二次探测应成功");
        assert_eq!(changed_probe, HelperProbeOutcome::ChangeCount(42));
        assert_eq!(client.diagnostics().quarantined_change_count, None);
        assert_eq!(client.generation(), 2);

        let snapshot = client.read_snapshot(42).expect("新计数应允许读取");
        assert_eq!(
            snapshot,
            HelperReadOutcome::Stable(HelperSnapshot {
                change_count: 42,
                source_app: Some(SourceApp {
                    process_name: "Notes".into(),
                    display_name: Some("Notes".into()),
                }),
                sensitive: SensitiveState::Normal,
                groups: vec![vec![ClipboardRepresentation::PlainText("ok".into())]],
            })
        );
        let clock_state = clock_state.lock().expect("假时钟状态锁应可用");
        assert_eq!(clock_state.sleeps, vec![Duration::from_millis(100)]);
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 2);
        assert_eq!(factory_state.killed_count, 1);
        assert_eq!(
            factory_state.sent,
            vec![
                HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: env!("CARGO_PKG_VERSION").to_owned(),
                },
                HelperMessage::ReadSnapshot { expected_count: 41 },
                HelperMessage::Hello {
                    protocol_version: HELPER_PROTOCOL_VERSION,
                    binary_version: env!("CARGO_PKG_VERSION").to_owned(),
                },
                HelperMessage::ProbeChangeCount,
                HelperMessage::ProbeChangeCount,
                HelperMessage::ReadSnapshot { expected_count: 42 },
            ]
        );
    }

    /// 验证连续失败按退避递增并在稳定成功后重置
    ///
    #[test]
    fn restart_backoff_escalates_and_resets_after_stable_successes() {
        let (client, factory_state, clock_state) = test_client(vec![
            FakeProcessConfig::ready(Vec::new(), FakeReply::Timeout),
            FakeProcessConfig::ready(Vec::new(), FakeReply::Timeout),
            FakeProcessConfig::ready(Vec::new(), FakeReply::Timeout),
            FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::ChangeCount { value: 1 }),
                    message_reply(HelperMessage::ChangeCount { value: 1 }),
                    message_reply(HelperMessage::ChangeCount { value: 1 }),
                    FakeReply::Timeout,
                ],
                message_reply(HelperMessage::ChangeCount { value: 1 }),
            ),
            FakeProcessConfig::ready(
                Vec::new(),
                message_reply(HelperMessage::ChangeCount { value: 2 }),
            ),
        ]);
        for _ in 0..3 {
            assert!(client.probe_change_count().is_err());
        }
        for _ in 0..3 {
            assert_eq!(
                client.probe_change_count().expect("稳定成功应返回计数"),
                HelperProbeOutcome::ChangeCount(1)
            );
        }
        assert!(client.probe_change_count().is_err());
        assert_eq!(
            client.probe_change_count().expect("重置后应重新启动"),
            HelperProbeOutcome::ChangeCount(2)
        );
        let clock_state = clock_state.lock().expect("假时钟状态锁应可用");
        assert_eq!(
            clock_state.sleeps,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(250),
                Duration::from_millis(500),
                Duration::from_millis(100),
            ]
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 5);
        assert_eq!(factory_state.killed_count, 4);
        assert_eq!(client.generation(), 5);
        assert_eq!(client.diagnostics().restart_count, 4);
    }

    /// 验证握手版本不匹配会终止进程并按退避重启
    ///
    #[test]
    fn handshake_version_mismatch_reaps_process_and_restarts() {
        let (client, factory_state, clock_state) = test_client(vec![
            FakeProcessConfig {
                handshake: FakeHandshake::WrongVersion,
                replies: VecDeque::new(),
                default_reply: FakeReply::Timeout,
            },
            FakeProcessConfig::ready(
                Vec::new(),
                message_reply(HelperMessage::ChangeCount { value: 9 }),
            ),
        ]);
        let error = client.probe_change_count().expect_err("错误握手版本应失败");
        assert_eq!(
            error,
            HelperSupervisorError::Protocol {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProtocolError,
            }
        );
        assert_eq!(
            client.probe_change_count().expect("重启后应成功"),
            HelperProbeOutcome::ChangeCount(9)
        );
        assert_eq!(client.generation(), 2);
        assert_eq!(
            clock_state.lock().expect("假时钟状态锁应可用").sleeps,
            vec![Duration::from_millis(100)]
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 2);
        assert_eq!(factory_state.killed_count, 1);
    }

    /// 验证握手超时、关闭和协议错误都会回收进程并按退避恢复
    ///
    #[test]
    fn handshake_timeout_closed_and_protocol_errors_restart_with_backoff() {
        let (client, factory_state, clock_state) = test_client(vec![
            FakeProcessConfig {
                handshake: FakeHandshake::Timeout,
                replies: VecDeque::new(),
                default_reply: FakeReply::Timeout,
            },
            FakeProcessConfig {
                handshake: FakeHandshake::Closed,
                replies: VecDeque::new(),
                default_reply: FakeReply::Timeout,
            },
            FakeProcessConfig {
                handshake: FakeHandshake::ProtocolError,
                replies: VecDeque::new(),
                default_reply: FakeReply::Timeout,
            },
            FakeProcessConfig::ready(
                Vec::new(),
                message_reply(HelperMessage::ChangeCount { value: 7 }),
            ),
        ]);
        assert_eq!(
            client.probe_change_count().expect_err("握手超时应失败"),
            HelperSupervisorError::TimedOut {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperTimedOut,
            }
        );
        assert_eq!(
            client.probe_change_count().expect_err("握手关闭应失败"),
            HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            }
        );
        assert_eq!(
            client.probe_change_count().expect_err("握手协议错误应失败"),
            HelperSupervisorError::Protocol {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProtocolError,
            }
        );
        assert_eq!(
            client.probe_change_count().expect("重启后应成功"),
            HelperProbeOutcome::ChangeCount(7)
        );
        assert_eq!(
            clock_state.lock().expect("假时钟状态锁应可用").sleeps,
            vec![
                Duration::from_millis(100),
                Duration::from_millis(250),
                Duration::from_millis(500),
            ]
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 4);
        assert_eq!(factory_state.killed_count, 3);
        assert_eq!(client.generation(), 4);
    }

    /// 验证默认握手预算允许三百毫秒响应而显式短预算仍返回握手超时
    ///
    #[test]
    fn default_handshake_budget_allows_delayed_response_but_short_budget_times_out() {
        let default_timeouts = HelperTimeouts::default();
        assert_eq!(default_timeouts.handshake, Duration::from_secs(1));
        assert_eq!(default_timeouts.capabilities, Duration::from_millis(250));
        assert_eq!(
            default_timeouts.probe_change_count,
            Duration::from_millis(250)
        );
        assert_eq!(default_timeouts.read_snapshot, Duration::from_millis(1_000));
        assert_eq!(default_timeouts.write, Duration::from_millis(500));
        assert_eq!(default_timeouts.shutdown, Duration::from_millis(200));

        let (default_factory, default_factory_state) = FakeFactory::new(vec![FakeProcessConfig {
            handshake: FakeHandshake::Delayed(Duration::from_millis(300)),
            replies: vec![
                message_reply(HelperMessage::ChangeCount { value: 12 }),
                message_reply(HelperMessage::Closing),
            ]
            .into(),
            default_reply: FakeReply::Timeout,
        }]);
        let (default_clock, _default_clock_state) = FakeClock::new();
        let default_client =
            MacPasteboardHelperClient::new(default_factory, default_clock, default_timeouts);
        assert_eq!(
            default_client
                .probe_change_count()
                .expect("默认握手预算应容纳三百毫秒响应"),
            HelperProbeOutcome::ChangeCount(12)
        );
        default_client
            .shutdown()
            .expect("成功握手的 helper 应可关闭");
        assert_eq!(
            default_factory_state
                .lock()
                .expect("默认假工厂状态锁应可用")
                .killed_count,
            1
        );

        let (short_factory, short_factory_state) = FakeFactory::new(vec![FakeProcessConfig {
            handshake: FakeHandshake::Delayed(Duration::from_millis(300)),
            replies: VecDeque::new(),
            default_reply: FakeReply::Timeout,
        }]);
        let (short_clock, _short_clock_state) = FakeClock::new();
        let short_timeouts = HelperTimeouts {
            handshake: Duration::from_millis(100),
            ..HelperTimeouts::default()
        };
        let short_client =
            MacPasteboardHelperClient::new(short_factory, short_clock, short_timeouts);
        assert_eq!(
            short_client
                .probe_change_count()
                .expect_err("显式短握手预算应超时"),
            HelperSupervisorError::TimedOut {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperTimedOut,
            }
        );
        assert_eq!(
            short_factory_state
                .lock()
                .expect("短预算假工厂状态锁应可用")
                .killed_count,
            1
        );
    }

    /// 验证请求期间连接关闭会被识别为进程失败并自动重启
    ///
    #[test]
    fn closed_process_during_request_is_reaped_and_restarted() {
        let (client, factory_state, _clock_state) = test_client(vec![
            FakeProcessConfig::ready(vec![FakeReply::Closed], FakeReply::Closed),
            FakeProcessConfig::ready(
                Vec::new(),
                message_reply(HelperMessage::ChangeCount { value: 3 }),
            ),
        ]);
        let error = client.probe_change_count().expect_err("连接关闭应失败");
        assert_eq!(
            error,
            HelperSupervisorError::Transport {
                operation: HelperOperation::ProbeChangeCount,
                code: HelperErrorCode::HelperProcessFailed,
            }
        );
        assert_eq!(
            client.probe_change_count().expect("重启后应成功"),
            HelperProbeOutcome::ChangeCount(3)
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 2);
        assert_eq!(factory_state.killed_count, 1);
    }

    /// 验证关闭请求发送 Closing 后回收进程
    ///
    #[test]
    fn shutdown_sends_closing_and_reaps_process() {
        let (client, factory_state, _clock_state) = test_client(vec![FakeProcessConfig::ready(
            vec![
                message_reply(HelperMessage::ChangeCount { value: 5 }),
                message_reply(HelperMessage::Closing),
            ],
            FakeReply::Timeout,
        )]);
        assert_eq!(
            client.probe_change_count().expect("探测应成功"),
            HelperProbeOutcome::ChangeCount(5)
        );
        client.shutdown().expect("关闭应成功");
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(factory_state.killed_count, 1);
        assert_eq!(factory_state.sent.last(), Some(&HelperMessage::Shutdown));
    }

    /// 验证关闭后的请求直接失败且不会重新拉起 helper 进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn shutdown_is_terminal_and_does_not_respawn_helper() {
        let (client, factory_state, _clock_state) = test_client(vec![FakeProcessConfig::ready(
            vec![
                message_reply(HelperMessage::ChangeCount { value: 7 }),
                message_reply(HelperMessage::Closing),
            ],
            FakeReply::Timeout,
        )]);
        assert_eq!(
            client.probe_change_count().expect("探测应成功"),
            HelperProbeOutcome::ChangeCount(7)
        );
        client.shutdown().expect("关闭应成功");
        client.shutdown().expect("重复关闭应保持成功");
        let error = client.probe_change_count().expect_err("关闭后请求应失败");
        assert_eq!(
            error,
            HelperSupervisorError::Transport {
                operation: HelperOperation::ProbeChangeCount,
                code: HelperErrorCode::HelperProcessFailed,
            }
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(factory_state.killed_count, 1);
    }

    /// 验证关闭信号在退避等待期间写入时不会重新启动 helper 进程
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn shutdown_signal_during_backoff_prevents_helper_respawn() {
        let (factory, factory_state) = FakeFactory::new(vec![
            FakeProcessConfig::ready(vec![FakeReply::Timeout], FakeReply::Timeout),
            FakeProcessConfig::ready(
                Vec::new(),
                message_reply(HelperMessage::ChangeCount { value: 9 }),
            ),
        ]);
        let (inner_clock, clock_state) = FakeClock::new();
        let shutdown_signal = Arc::new(AtomicBool::new(false));
        let clock = SignalOnSleepClock {
            inner: inner_clock,
            shutdown_signal: Arc::clone(&shutdown_signal),
        };
        let mut supervisor = MacPasteboardHelperSupervisor::with_shutdown_signal(
            factory,
            clock,
            test_timeouts(),
            shutdown_signal,
        );

        assert!(supervisor.request(HelperRequest::ProbeChangeCount).is_err());
        assert_eq!(
            supervisor
                .request(HelperRequest::ProbeChangeCount)
                .expect_err("退避期间收到关闭信号后不得重启"),
            HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            }
        );

        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(factory_state.killed_count, 1);
        assert_eq!(
            clock_state.lock().expect("假时钟状态锁应可用").sleeps,
            vec![Duration::from_millis(100)]
        );
    }

    /// 验证请求持有监督锁时有界关闭立即返回并阻止后续请求
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn bounded_shutdown_returns_while_request_holds_supervisor_lock() {
        let (entered_sender, entered_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let state = Arc::new(Mutex::new(BlockingRequestState::default()));
        let factory = BlockingRequestFactory {
            state: Arc::clone(&state),
            entered: entered_sender,
            release: Arc::new(Mutex::new(release_receiver)),
        };
        let (clock, _clock_state) = FakeClock::new();
        let client = Arc::new(MacPasteboardHelperClient::new(
            factory,
            clock,
            test_timeouts(),
        ));
        let worker_client = Arc::clone(&client);
        let worker = thread::spawn(move || worker_client.probe_change_count());
        entered_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("探测请求应进入阻塞阶段");

        assert_eq!(
            client.shutdown_bounded(Duration::ZERO),
            Err(HelperSupervisorError::TimedOut {
                operation: HelperOperation::Shutdown,
                code: HelperErrorCode::HelperTimedOut,
            })
        );
        assert_eq!(
            client.probe_change_count(),
            Err(HelperSupervisorError::Transport {
                operation: HelperOperation::ProbeChangeCount,
                code: HelperErrorCode::HelperProcessFailed,
            })
        );

        release_sender.send(()).expect("应放行阻塞探测");
        assert_eq!(
            worker.join().expect("阻塞探测线程不应异常退出"),
            Ok(HelperProbeOutcome::ChangeCount(7))
        );
        let state = state.lock().expect("阻塞状态锁应可用");
        assert_eq!(state.spawn_count, 1);
        assert_eq!(state.killed_count, 1);
    }

    /// 验证父进程关闭标准输入管道后真实子进程会退出并可被回收
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[cfg(target_os = "macos")]
    #[test]
    fn closing_parent_pipe_lets_stdio_child_exit_and_reap() {
        let mut process =
            StdioHelperProcess::spawn(Path::new("/bin/cat")).expect("测试子进程应可启动");
        process.stdin.take();
        let child = process.child.as_mut().expect("子进程句柄应存在");
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            if let Some(status) = child.try_wait().expect("查询子进程状态应成功") {
                break status;
            }
            assert!(Instant::now() < deadline, "父管道关闭后子进程应及时退出");
            thread::sleep(Duration::from_millis(5));
        };
        assert!(status.success());
        drop(process);
    }

    /// 验证非法本地写回请求不会启动 helper 进程
    ///
    #[test]
    fn invalid_local_write_request_does_not_spawn_helper() {
        let (client, factory_state, clock_state) = test_client(Vec::new());
        let error = client
            .write_text(1, "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES + 1))
            .expect_err("超限内容应本地拒绝");
        assert_eq!(
            error,
            HelperSupervisorError::Protocol {
                operation: HelperOperation::WriteText,
                code: HelperErrorCode::ClipboardSizeLimitExceeded,
            }
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 0);
        assert_eq!(factory_state.killed_count, 0);
        assert!(clock_state
            .lock()
            .expect("假时钟状态锁应可用")
            .sleeps
            .is_empty());
    }

    /// 验证能力、不可用、过期、未支持和失败读取结果映射
    ///
    #[test]
    fn client_maps_capabilities_and_read_outcomes_and_quarantines_failed_count() {
        let (client, factory_state, _clock_state) = test_client(vec![FakeProcessConfig::ready(
            vec![
                message_reply(HelperMessage::Capabilities {
                    clipboard_available: true,
                    source_app_available: false,
                    appkit_available: true,
                    error_code: Some(HelperErrorCode::ClipboardUnavailable),
                }),
                message_reply(HelperMessage::Unavailable {
                    code: HelperErrorCode::ClipboardUnavailable,
                }),
                message_reply(HelperMessage::Stale { current_count: 9 }),
                message_reply(HelperMessage::Unsupported { change_count: 10 }),
                message_reply(HelperMessage::Failed {
                    code: HelperErrorCode::ClipboardReadFailed,
                    observed_count: Some(11),
                }),
            ],
            FakeReply::Timeout,
        )]);
        assert_eq!(
            client.capabilities().expect("能力查询应成功"),
            HelperCapabilities {
                clipboard_available: true,
                source_app_available: false,
                appkit_available: true,
                error_code: Some(HelperErrorCode::ClipboardUnavailable),
            }
        );
        assert_eq!(
            client.probe_change_count().expect("探测应成功"),
            HelperProbeOutcome::Unavailable(HelperErrorCode::ClipboardUnavailable)
        );
        assert_eq!(
            client.read_snapshot(8).expect("过期读取应成功"),
            HelperReadOutcome::Stale { current_count: 9 }
        );
        assert_eq!(
            client.read_snapshot(9).expect("未支持读取应成功"),
            HelperReadOutcome::Unsupported { change_count: 10 }
        );
        assert_eq!(
            client.read_snapshot(10).expect("失败读取应成功"),
            HelperReadOutcome::Failed {
                code: HelperErrorCode::ClipboardReadFailed,
                observed_count: Some(11),
            }
        );
        assert_eq!(client.diagnostics().quarantined_change_count, Some(11));
        assert_eq!(
            client.read_snapshot(11).expect_err("失败计数应被隔离"),
            HelperSupervisorError::Quarantined { change_count: 11 }
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(factory_state.killed_count, 0);
    }

    /// 验证不健康 helper 的能力快照显式降级并在恢复后更新
    ///
    #[test]
    fn capability_snapshot_degrades_while_unhealthy_and_recovers_after_restart() {
        let (client, factory_state, clock_state) = test_client(vec![
            FakeProcessConfig {
                handshake: FakeHandshake::Timeout,
                replies: VecDeque::new(),
                default_reply: FakeReply::Timeout,
            },
            FakeProcessConfig::ready(
                vec![message_reply(HelperMessage::Capabilities {
                    clipboard_available: true,
                    source_app_available: true,
                    appkit_available: true,
                    error_code: None,
                })],
                FakeReply::Timeout,
            ),
        ]);
        assert_eq!(
            client.capability_snapshot(),
            HelperCapabilities {
                clipboard_available: false,
                source_app_available: false,
                appkit_available: false,
                error_code: Some(HelperErrorCode::HelperTimedOut),
            }
        );
        assert_eq!(
            client.capability_snapshot(),
            HelperCapabilities {
                clipboard_available: true,
                source_app_available: true,
                appkit_available: true,
                error_code: None,
            }
        );
        assert_eq!(
            clock_state.lock().expect("假时钟状态锁应可用").sleeps,
            vec![Duration::from_millis(100)]
        );
        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 2);
        assert_eq!(factory_state.killed_count, 1);
    }

    /// 验证标准输入输出传输能启动子进程、读取帧并回收错误握手进程
    ///
    #[test]
    fn stdio_factory_rejects_echoed_handshake_and_reaps_child() {
        let (clock, _clock_state) = FakeClock::new();
        let mut timeouts = test_timeouts();
        timeouts.handshake = Duration::from_secs(5);
        let supervisor = MacPasteboardHelperSupervisor::new(
            StdioHelperProcessFactory::new("/bin/cat"),
            clock,
            timeouts,
        );
        let mut supervisor = supervisor;
        let error = supervisor
            .request(HelperRequest::ProbeChangeCount)
            .expect_err("回显 Hello 不应当作 Ready");
        assert_eq!(
            error,
            HelperSupervisorError::Protocol {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProtocolError,
            }
        );
        assert_eq!(supervisor.generation(), 1);
        assert_eq!(supervisor.diagnostics().restart_count, 1);
    }

    /// 验证子进程无法启动时返回稳定传输错误并安排退避
    ///
    #[test]
    fn stdio_factory_missing_executable_returns_transport_error() {
        let (clock, clock_state) = FakeClock::new();
        let mut supervisor = MacPasteboardHelperSupervisor::new(
            StdioHelperProcessFactory::new("/private/tmp/lumaclip-helper-does-not-exist"),
            clock,
            test_timeouts(),
        );
        let error = supervisor
            .request(HelperRequest::GetCapabilities)
            .expect_err("缺失可执行文件应失败");
        assert_eq!(
            error,
            HelperSupervisorError::Transport {
                operation: HelperOperation::Handshake,
                code: HelperErrorCode::HelperProcessFailed,
            }
        );
        assert_eq!(supervisor.generation(), 1);
        assert_eq!(supervisor.diagnostics().restart_count, 1);
        assert!(clock_state
            .lock()
            .expect("假时钟状态锁应可用")
            .sleeps
            .is_empty());
    }

    /// 创建使用脚本化 helper 客户端的适配器
    ///
    /// @param configs 假 helper 进程配置
    /// @return 适配器、工厂状态与时钟状态
    fn test_helper_clipboard(
        configs: Vec<FakeProcessConfig>,
    ) -> (
        MacPasteboardHelperClipboard<FakeFactory, FakeClock>,
        FactoryStateHandle,
        ClockStateHandle,
    ) {
        let (client, factory_state, clock_state) = test_client(configs);
        (
            MacPasteboardHelperClipboard::from_client(client),
            factory_state,
            clock_state,
        )
    }

    /// 构造测试用文本记录
    ///
    /// @param text 记录纯文本
    /// @return 可写回的文本记录
    fn helper_test_record(text: &str) -> ClipRecord {
        ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: text.to_owned(),
            plain_text: Some(text.to_owned()),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 验证 helper 适配器以首轮计数为基线并在稳定读取后投递快照
    ///
    #[test]
    fn helper_clipboard_baselines_and_observes_stable_unsupported_and_stale_reads() {
        let (mut adapter, factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::ChangeCount { value: 10 }),
                    message_reply(HelperMessage::ChangeCount { value: 10 }),
                    message_reply(HelperMessage::ChangeCount { value: 11 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 11,
                        source_app: Some(SourceApp {
                            process_name: "Notes".into(),
                            display_name: Some("Notes".into()),
                        }),
                        sensitive: SensitiveState::Normal,
                        groups: sample_groups(),
                    }),
                    message_reply(HelperMessage::ChangeCount { value: 12 }),
                    message_reply(HelperMessage::Unsupported { change_count: 12 }),
                    message_reply(HelperMessage::ChangeCount { value: 13 }),
                    message_reply(HelperMessage::Stale { current_count: 14 }),
                    message_reply(HelperMessage::ChangeCount { value: 14 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 14,
                        source_app: None,
                        sensitive: SensitiveState::Normal,
                        groups: vec![vec![ClipboardRepresentation::PlainText(
                            "after-stale".into(),
                        )]],
                    }),
                ],
                FakeReply::Timeout,
            )]);

        assert_eq!(
            adapter.poll_change_outcome().expect("首次探测应成功"),
            MacClipboardPoll::Idle
        );
        assert_eq!(
            adapter.poll_change_outcome().expect("未变化时应空闲"),
            MacClipboardPoll::Idle
        );
        let observed = adapter.poll_change_outcome().expect("稳定读取应成功");
        let MacClipboardPoll::Observed(snapshot) = observed else {
            panic!("计数变化后应返回稳定快照");
        };
        assert_eq!(snapshot.change_count, 11);
        assert_eq!(snapshot.plain_text(), Some("hello"));
        assert_eq!(
            snapshot.representations,
            ClipboardRepresentations::from_groups(sample_groups())
        );
        assert_eq!(
            adapter.poll_change_outcome().expect("不支持类型应正常返回"),
            MacClipboardPoll::Unsupported { change_count: 12 }
        );
        assert_eq!(
            adapter.poll_change_outcome().expect("过期读取应成功"),
            MacClipboardPoll::Idle
        );
        let observed = adapter.poll_change_outcome().expect("重试读取应成功");
        let MacClipboardPoll::Observed(snapshot) = observed else {
            panic!("过期后的最新变化应返回稳定快照");
        };
        assert_eq!(snapshot.change_count, 14);
        assert_eq!(snapshot.plain_text(), Some("after-stale"));

        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(factory_state.spawn_count, 1);
        assert_eq!(
            factory_state
                .sent
                .iter()
                .filter(|message| matches!(message, HelperMessage::ReadSnapshot { .. }))
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                HelperMessage::ReadSnapshot { expected_count: 11 },
                HelperMessage::ReadSnapshot { expected_count: 12 },
                HelperMessage::ReadSnapshot { expected_count: 13 },
                HelperMessage::ReadSnapshot { expected_count: 14 },
            ]
        );
    }

    /// 验证 helper 适配器保留写回标识、独立 item 分组与精确版本
    ///
    #[test]
    fn helper_clipboard_preserves_write_revision_and_item_groups() {
        let (mut adapter, factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::WriteConfirmed {
                        write_id: 1,
                        before_count: 20,
                        after_count: 21,
                        backend: "fake".into(),
                    }),
                    message_reply(HelperMessage::WriteConfirmed {
                        write_id: 2,
                        before_count: 21,
                        after_count: 22,
                        backend: "fake".into(),
                    }),
                    message_reply(HelperMessage::WriteFailed {
                        write_id: 3,
                        code: HelperErrorCode::ClipboardWriteFailed,
                        observed_count: Some(22),
                    }),
                    message_reply(HelperMessage::ChangeCount { value: 23 }),
                ],
                FakeReply::Timeout,
            )]);

        assert_eq!(
            adapter
                .write_text_with_revision("hello")
                .expect("文本写回应成功"),
            Some(21)
        );
        let representations = ClipboardRepresentations::from_groups(sample_groups());
        assert_eq!(
            adapter
                .write_representations_with_revision(&representations, PasteMode::Default)
                .expect("多表示写回应成功"),
            Some(22)
        );
        assert_eq!(
            adapter
                .write_text_with_revision("bad")
                .expect_err("明确写回失败应返回错误"),
            helper_port_error(HelperErrorCode::ClipboardWriteFailed)
        );
        assert_eq!(adapter.current_change_count(), Some(23));

        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(
            factory_state.sent.get(1),
            Some(&HelperMessage::WriteText {
                write_id: 1,
                text: "hello".into(),
            })
        );
        assert_eq!(
            factory_state.sent.get(2),
            Some(&HelperMessage::WriteRepresentations {
                write_id: 2,
                mode: PasteMode::Default,
                groups: sample_groups(),
            })
        );
        assert_eq!(
            factory_state.sent.get(3),
            Some(&HelperMessage::WriteText {
                write_id: 3,
                text: "bad".into(),
            })
        );
    }

    /// 验证写回超时映射为结果未知而不是成功版本
    ///
    #[test]
    fn helper_clipboard_maps_write_timeout_to_outcome_unknown() {
        let (mut adapter, _factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![FakeReply::Timeout],
                FakeReply::Timeout,
            )]);

        let error = adapter
            .write_text_with_revision("unknown")
            .expect_err("写回超时应返回结果未知");
        assert_eq!(
            error.code,
            HelperErrorCode::ClipboardWriteOutcomeUnknown.as_str()
        );
    }

    /// 验证失败变化计数被隔离且不会重复发送读取请求
    ///
    #[test]
    fn helper_clipboard_maps_quarantined_count_and_recovers_on_new_change() {
        let (mut adapter, factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::ChangeCount { value: 10 }),
                    message_reply(HelperMessage::ChangeCount { value: 11 }),
                    message_reply(HelperMessage::Failed {
                        code: HelperErrorCode::ClipboardReadFailed,
                        observed_count: Some(11),
                    }),
                    message_reply(HelperMessage::ChangeCount { value: 11 }),
                    message_reply(HelperMessage::ChangeCount { value: 12 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 12,
                        source_app: None,
                        sensitive: SensitiveState::Normal,
                        groups: vec![vec![ClipboardRepresentation::PlainText("recovered".into())]],
                    }),
                ],
                FakeReply::Timeout,
            )]);

        assert_eq!(
            adapter.poll_change_outcome().expect("基线探测应成功"),
            MacClipboardPoll::Idle
        );
        assert!(matches!(
            adapter.poll_change_outcome().expect("失败应结构化返回"),
            MacClipboardPoll::Failed {
                error,
                change_observed: true,
                change_count: Some(11),
            } if error.code == HelperErrorCode::ClipboardReadFailed.as_str()
        ));
        assert!(matches!(
            adapter
                .poll_change_outcome()
                .expect("隔离状态应结构化返回"),
            MacClipboardPoll::Failed {
                error,
                change_observed: true,
                change_count: Some(11),
            } if error.code == HelperErrorCode::HelperQuarantined.as_str()
        ));
        let observed = adapter.poll_change_outcome().expect("新变化应恢复");
        let MacClipboardPoll::Observed(snapshot) = observed else {
            panic!("新变化应返回稳定快照");
        };
        assert_eq!(snapshot.plain_text(), Some("recovered"));
        assert_eq!(adapter.diagnostics().quarantined_change_count, None);

        let factory_state = factory_state.lock().expect("假工厂状态锁应可用");
        assert_eq!(
            factory_state
                .sent
                .iter()
                .filter(|message| matches!(message, HelperMessage::ReadSnapshot { .. }))
                .count(),
            2
        );
    }

    /// 验证超限读取会推进变化基线，避免对同一超限对象重复报错
    ///
    #[test]
    fn helper_clipboard_advances_baseline_after_size_limit_failure() {
        let (mut adapter, _factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::ChangeCount { value: 10 }),
                    message_reply(HelperMessage::ChangeCount { value: 11 }),
                    message_reply(HelperMessage::Failed {
                        code: HelperErrorCode::ClipboardSizeLimitExceeded,
                        observed_count: Some(11),
                    }),
                    message_reply(HelperMessage::ChangeCount { value: 11 }),
                    message_reply(HelperMessage::ChangeCount { value: 12 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 12,
                        source_app: None,
                        sensitive: SensitiveState::Normal,
                        groups: vec![vec![ClipboardRepresentation::PlainText("next".into())]],
                    }),
                ],
                FakeReply::Timeout,
            )]);

        assert_eq!(
            adapter.poll_change_outcome().expect("基线探测应成功"),
            MacClipboardPoll::Idle
        );
        assert!(matches!(
            adapter.poll_change_outcome().expect("超限应结构化返回"),
            MacClipboardPoll::Failed {
                error,
                change_observed: true,
                change_count: Some(11),
            } if error.code == HelperErrorCode::ClipboardSizeLimitExceeded.as_str()
        ));
        assert_eq!(
            adapter.poll_change_outcome().expect("同一超限计数应空闲"),
            MacClipboardPoll::Idle
        );
        let observed = adapter.poll_change_outcome().expect("新变化应成功");
        let MacClipboardPoll::Observed(snapshot) = observed else {
            panic!("新变化应返回稳定快照");
        };
        assert_eq!(snapshot.plain_text(), Some("next"));
    }

    /// 验证能力映射保留 helper 能力状态并明确宿主探测边界
    ///
    #[test]
    fn helper_clipboard_maps_capabilities_and_degrades_source_app() {
        let (adapter, _factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::Capabilities {
                        clipboard_available: true,
                        source_app_available: true,
                        appkit_available: true,
                        error_code: None,
                    }),
                    message_reply(HelperMessage::Capabilities {
                        clipboard_available: true,
                        source_app_available: false,
                        appkit_available: true,
                        error_code: Some(HelperErrorCode::ClipboardUnavailable),
                    }),
                ],
                FakeReply::Timeout,
            )]);

        let available = adapter.capabilities();
        assert_eq!(available.clipboard, CapabilityStatus::Available);
        assert_eq!(available.source_app, CapabilityStatus::Available);
        assert!(matches!(
            available.accessibility,
            CapabilityStatus::Unavailable { .. }
        ));
        assert!(matches!(
            available.auto_paste,
            CapabilityStatus::Unavailable { .. }
        ));
        assert!(matches!(
            available.foreground_window,
            CapabilityStatus::Unavailable { .. }
        ));

        let degraded = adapter.capabilities();
        assert_eq!(degraded.clipboard, CapabilityStatus::Available);
        assert_eq!(
            degraded.source_app,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
            }
        );
    }

    /// 验证采集端口与写回端口共享 helper 客户端和精确变化序列
    ///
    #[test]
    fn helper_clipboard_wires_capture_and_write_ports_with_exact_revision() {
        let (adapter, _factory_state, _clock_state) =
            test_helper_clipboard(vec![FakeProcessConfig::ready(
                vec![
                    message_reply(HelperMessage::ChangeCount { value: 10 }),
                    message_reply(HelperMessage::ChangeCount { value: 11 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 11,
                        source_app: None,
                        sensitive: SensitiveState::Normal,
                        groups: vec![vec![ClipboardRepresentation::PlainText("first".into())]],
                    }),
                    message_reply(HelperMessage::WriteConfirmed {
                        write_id: 1,
                        before_count: 11,
                        after_count: 12,
                        backend: "fake".into(),
                    }),
                    message_reply(HelperMessage::ChangeCount { value: 12 }),
                    message_reply(HelperMessage::Stable {
                        change_count: 12,
                        source_app: None,
                        sensitive: SensitiveState::Normal,
                        groups: vec![vec![ClipboardRepresentation::PlainText("written".into())]],
                    }),
                ],
                FakeReply::Timeout,
            )]);
        let mut capture = MacTextCapture::new(adapter.clone());
        let mut clipboard = MacTextClipboardAdapter::new(adapter);

        assert!(capture
            .next_observation()
            .expect("基线轮询应成功")
            .is_none());
        let observation = capture
            .next_observation()
            .expect("读取应成功")
            .expect("应有新快照");
        assert_eq!(observation.plain_text(), "first");

        clipboard
            .write(&helper_test_record("written"), PasteMode::Default)
            .expect("写回应成功");
        assert_eq!(clipboard.last_write_revision(), Some(12));

        let observation = capture
            .next_observation()
            .expect("写回后的轮询应成功")
            .expect("写回后的变化应可观察");
        assert_eq!(observation.plain_text(), "written");
        assert_eq!(capture.last_consumed_revision(), Some(12));
    }

    /// 验证 helper 路径固定解析到当前可执行文件同目录
    ///
    #[test]
    fn helper_path_resolves_to_sibling_binary() {
        let path =
            sibling_pasteboard_helper_path(Path::new("/Applications/LumaClip/bin/lumaclip-native"))
                .expect("绝对路径应能推导同目录 helper");
        assert_eq!(
            path,
            PathBuf::from("/Applications/LumaClip/bin/lumaclip-macos-pasteboard-helper")
        );
        assert_eq!(
            sibling_pasteboard_helper_path(Path::new("/"))
                .expect_err("根目录不能推导 helper 路径")
                .code,
            HelperErrorCode::HelperProcessFailed.as_str()
        );
    }
}

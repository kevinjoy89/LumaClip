use super::{ApplicationService, CapabilityStatus, ClipboardObservation, ClipboardPort, PortError};
use clipboard_domain::{ClipRecord, PasteMode, SourceApp, UiEvent};

/// macOS 剪切板观察到的一次文本快照
///
/// `change_count` 对应 `NSPasteboard.changeCount`，平台适配层负责提供单调变化令牌
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacClipboardSnapshot {
    /// macOS 剪切板所有权变化计数
    pub change_count: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用，权限不足时为 `None`
    pub source_app: Option<SourceApp>,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl MacClipboardSnapshot {
    /// 创建一次 macOS 纯文本剪切板快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 macOS 采集循环的快照
    pub fn text(
        change_count: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        Self {
            change_count,
            plain_text: Some(plain_text.into()),
            source_app,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的 macOS 剪切板快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(
        change_count: u64,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        Self {
            change_count,
            plain_text: None,
            source_app,
            observed_at_ms,
        }
    }
}

/// macOS 剪切板及权限状态的最小抽象
///
/// 真实 AppKit 实现可在 `cfg(target_os = "macos")` 集成层中注入，本 crate 不链接 Objective-C 依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait MacClipboardApi: Send {
    /// 读取下一次剪切板变化
    ///
    /// 平台实现通常轮询 `NSPasteboard.changeCount`，并在计数变化后读取文本和可选来源应用
    ///
    /// @return 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError>;

    /// 写入纯文本到系统剪切板
    ///
    /// @param text 要写入的纯文本
    /// @throws PortError 平台 API 写入失败时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError>;

    /// 读取剪切板及 macOS 权限能力状态
    ///
    /// 默认值适合不需要额外权限的 fake 和基础文本读写实现
    ///
    /// @return macOS 剪切板能力状态
    fn capabilities(&self) -> MacClipboardCapabilities {
        MacClipboardCapabilities::available()
    }
}

/// macOS 剪切板相关能力状态
///
/// Accessibility 通常决定自动粘贴和来源应用读取能力，剪切板读写本身不依赖该权限
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacClipboardCapabilities {
    /// 系统剪切板读写能力
    pub clipboard: CapabilityStatus,
    /// Accessibility 辅助功能权限状态
    pub accessibility: CapabilityStatus,
    /// 自动粘贴能力状态
    pub auto_paste: CapabilityStatus,
    /// 来源应用信息读取能力状态
    pub source_app: CapabilityStatus,
}

impl MacClipboardCapabilities {
    /// 创建所有 macOS 剪切板相关能力均可用的状态
    ///
    /// @return 所有能力均可用的状态
    pub fn available() -> Self {
        Self {
            clipboard: CapabilityStatus::Available,
            accessibility: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            source_app: CapabilityStatus::Available,
        }
    }
}

/// macOS 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，AppKit 句柄由 `MacClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct MacTextClipboardAdapter<A> {
    api: A,
}

impl<A> MacTextClipboardAdapter<A> {
    /// 使用平台 API 创建文本剪切板适配器
    ///
    /// @param api macOS 平台 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self { api }
    }

    /// 返回底层平台 API 的可变引用
    ///
    /// @return 平台 API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次平台剪切板变化
    ///
    /// @return 平台剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    pub fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError>
    where
        A: MacClipboardApi,
    {
        self.api.next_change()
    }

    /// 读取平台剪切板及权限能力状态
    ///
    /// @return macOS 剪切板能力状态
    pub fn capabilities(&self) -> MacClipboardCapabilities
    where
        A: MacClipboardApi,
    {
        self.api.capabilities()
    }
}

impl<A> ClipboardPort for MacTextClipboardAdapter<A>
where
    A: MacClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 macOS 文本端口无法写回该条目的纯文本表示",
            )
        })?;
        match mode {
            PasteMode::Default | PasteMode::PlainText => self.api.write_text(text),
        }
    }
}

/// macOS 文本采集循环
///
/// 每个 `NSPasteboard.changeCount` 最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct MacTextCapture<A> {
    adapter: MacTextClipboardAdapter<A>,
    last_change_count: Option<u64>,
}

impl<A> MacTextCapture<A>
where
    A: MacClipboardApi,
{
    /// 创建 macOS 文本采集循环
    ///
    /// @param api macOS 平台 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: MacTextClipboardAdapter::new(api),
            last_change_count: None,
        }
    }

    /// 轮询一次剪切板变化并交给应用服务
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn poll(&mut self, service: &mut ApplicationService) -> Result<Vec<UiEvent>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_change_count == Some(snapshot.change_count) {
            return Ok(Vec::new());
        }
        self.last_change_count = Some(snapshot.change_count);
        let Some(plain_text) = snapshot.plain_text else {
            return Ok(Vec::new());
        };
        Ok(service.capture(ClipboardObservation::new(
            plain_text,
            snapshot.source_app,
            snapshot.observed_at_ms,
        )))
    }

    /// 返回已消费的最后 `changeCount`
    ///
    /// @return 最后变化计数，没有消费时为 `None`
    pub fn last_change_count(&self) -> Option<u64> {
        self.last_change_count
    }

    /// 读取平台剪切板及权限能力状态
    ///
    /// @return macOS 剪切板能力状态
    pub fn capabilities(&self) -> MacClipboardCapabilities {
        self.adapter.capabilities()
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> MacTextClipboardAdapter<A> {
        self.adapter
    }
}

/// macOS 平台真实适配器的编译边界
///
/// 原生 AppKit 实现由上层集成注入，非 macOS 构建不会引用平台句柄或平台依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(target_os = "macos")]
pub mod native {
    /// macOS 原生适配器占位模块
    ///
    /// 原生 API 由桌面集成层实现并通过 `MacClipboardApi` 注入
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct MacNativeBoundary;
}

/// 非 macOS 构建的适配器边界
///
/// 本机测试使用 fake API，不链接任何 AppKit 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(target_os = "macos"))]
pub mod native {
    /// 非 macOS 平台边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct MacNativeBoundary;
}

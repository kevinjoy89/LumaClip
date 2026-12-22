use super::{
    ApplicationService, CapabilityStatus, ClipboardObservation, ClipboardPort,
    PlatformCapabilities, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SourceApp, UiEvent};

/// Linux X11 剪切板来源应用的可用状态
///
/// X11 选择所有权事件可以稳定地报告剪切板变化，但来源窗口属性可能被窗口管理器隐藏
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum X11SourceAppStatus {
    /// 已读取到来源应用信息
    Available(SourceApp),
    /// 当前会话无法读取来源应用信息
    Unavailable { reason: String },
}

impl X11SourceAppStatus {
    /// 创建可用的来源应用状态
    ///
    /// @param source_app 来源应用信息
    /// @return 可用的来源应用状态
    pub fn available(source_app: SourceApp) -> Self {
        Self::Available(source_app)
    }

    /// 创建不可用的来源应用状态
    ///
    /// @param reason 来源应用不可用的原因
    /// @return 不可用的来源应用状态
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    /// 将来源应用状态转换为应用服务使用的可选元数据
    ///
    /// @return 可用时返回来源应用，不可用时返回 `None`
    pub fn into_option(self) -> Option<SourceApp> {
        match self {
            Self::Available(source_app) => Some(source_app),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Linux X11 剪切板支持等级
///
/// Tier A 表示监听、文本读写和应用服务闭环均可提供
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X11CapabilityTier {
    /// X11 首版完整能力等级
    TierA,
}

/// Linux X11 平台能力快照
///
/// 来源应用信息属于可降级元数据，缺失时不影响文本历史和写回能力
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11Capabilities {
    /// 当前 X11 支持等级
    pub tier: X11CapabilityTier,
    /// X11 剪切板监听和文本读写状态
    pub clipboard: CapabilityStatus,
    /// 来源应用属性读取状态
    pub source_app: CapabilityStatus,
}

impl X11Capabilities {
    /// 创建全部 X11 文本能力可用的 Tier A 快照
    ///
    /// @return X11 Tier A 能力快照
    pub fn tier_a() -> Self {
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard: CapabilityStatus::Available,
            source_app: CapabilityStatus::Available,
        }
    }

    /// 创建来源应用不可用但剪切板闭环仍可用的 Tier A 快照
    ///
    /// @param reason 来源应用属性不可用的原因
    /// @return 带降级来源应用状态的 X11 Tier A 能力快照
    pub fn tier_a_without_source_app(reason: impl Into<String>) -> Self {
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard: CapabilityStatus::Available,
            source_app: CapabilityStatus::Unavailable {
                reason: reason.into(),
            },
        }
    }

    /// 将 X11 能力映射到应用服务的通用能力快照
    ///
    /// @return 应用服务可直接消费的平台能力快照
    pub fn platform_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::available()
    }
}

/// Linux X11 剪切板观察到的一次文本快照
///
/// `sequence` 由 XFixes selection-owner 变化或平台适配层提供的单调标识填充
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11ClipboardSnapshot {
    /// X11 剪切板变化序号
    pub sequence: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用，无法读取时为 `None`
    pub source_app: Option<SourceApp>,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl X11ClipboardSnapshot {
    /// 创建一次 X11 纯文本快照
    ///
    /// @param sequence X11 剪切板变化序号
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 X11 采集循环的快照
    pub fn text(
        sequence: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        Self {
            sequence,
            plain_text: Some(plain_text.into()),
            source_app,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的 X11 剪切板快照
    ///
    /// @param sequence X11 剪切板变化序号
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(sequence: u64, source_app: Option<SourceApp>, observed_at_ms: i64) -> Self {
        Self {
            sequence,
            plain_text: None,
            source_app,
            observed_at_ms,
        }
    }

    /// 返回此快照中来源应用的可用状态
    ///
    /// X11 未提供窗口属性时使用稳定的降级原因，不影响文本采集
    ///
    /// @return 来源应用可用或不可用状态
    pub fn source_app_status(&self) -> X11SourceAppStatus {
        self.source_app.clone().map_or_else(
            || X11SourceAppStatus::unavailable("X11 窗口属性不可用"),
            X11SourceAppStatus::available,
        )
    }
}

/// Linux X11 剪切板 API 的最小抽象
///
/// 真实 X11 适配器可以在上层注入 XFixes/X11 句柄，应用服务和测试只依赖此端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait X11ClipboardApi: Send {
    /// 等待并读取下一次 X11 剪切板变化
    ///
    /// @return X11 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<X11ClipboardSnapshot, PortError>;

    /// 写入纯文本到 X11 系统剪切板
    ///
    /// @param text 要写入的纯文本
    /// @throws PortError 平台 API 写入失败时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError>;
}

/// Linux X11 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，原生 X11 句柄由 `X11ClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct X11TextClipboardAdapter<A> {
    api: A,
}

impl<A> X11TextClipboardAdapter<A> {
    /// 使用 X11 平台 API 创建文本剪切板适配器
    ///
    /// @param api X11 剪切板 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self { api }
    }

    /// 返回底层 X11 平台 API 的可变引用
    ///
    /// @return X11 平台 API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次 X11 剪切板变化
    ///
    /// @return X11 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    pub fn next_change(&mut self) -> Result<X11ClipboardSnapshot, PortError>
    where
        A: X11ClipboardApi,
    {
        self.api.next_change()
    }
}

impl<A> ClipboardPort for X11TextClipboardAdapter<A>
where
    A: X11ClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 Linux X11 文本端口无法写回该条目的纯文本表示",
            )
        })?;
        match mode {
            PasteMode::Default | PasteMode::PlainText => self.api.write_text(text),
        }
    }
}

/// Linux X11 文本剪切板采集循环
///
/// 每个变化序号最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct X11TextCapture<A> {
    adapter: X11TextClipboardAdapter<A>,
    last_sequence: Option<u64>,
}

impl<A> X11TextCapture<A>
where
    A: X11ClipboardApi,
{
    /// 创建 Linux X11 文本采集循环
    ///
    /// @param api X11 剪切板 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: X11TextClipboardAdapter::new(api),
            last_sequence: None,
        }
    }

    /// 轮询一次 X11 剪切板变化并交给应用服务
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn poll(&mut self, service: &mut ApplicationService) -> Result<Vec<UiEvent>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_sequence == Some(snapshot.sequence) {
            return Ok(Vec::new());
        }
        self.last_sequence = Some(snapshot.sequence);
        let Some(plain_text) = snapshot.plain_text else {
            return Ok(Vec::new());
        };
        Ok(service.capture(ClipboardObservation::new(
            plain_text,
            snapshot.source_app,
            snapshot.observed_at_ms,
        )))
    }

    /// 执行一次 X11 文本采集 runner
    ///
    /// 该方法与 `poll` 等价，便于桌面集成层按 runner 语义接入事件循环
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn run_once(
        &mut self,
        service: &mut ApplicationService,
    ) -> Result<Vec<UiEvent>, PortError> {
        self.poll(service)
    }

    /// 返回已消费的最后变化序号
    ///
    /// @return 最后变化序号，没有消费时为 `None`
    pub fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> X11TextClipboardAdapter<A> {
        self.adapter
    }
}

/// Linux X11 文本采集 runner 的语义别名
///
/// 该别名保留采集循环与应用服务之间的测试 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type X11TextCaptureRunner<A> = X11TextCapture<A>;

/// Linux 平台真实 X11 适配器的编译边界
///
/// 原生 API 由上层桌面集成层实现并通过 `X11ClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(target_os = "linux")]
pub mod native {
    /// Linux X11 原生适配器占位模块
    ///
    /// 该模块不链接 X11 库，便于在没有开发头文件的环境中构建核心 crate
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct X11NativeBoundary;
}

/// 非 Linux 构建的 X11 适配器边界
///
/// 本机测试使用 fake API，不链接任何 X11 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(target_os = "linux"))]
pub mod native {
    /// 非 Linux 平台 X11 边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct X11NativeBoundary;
}

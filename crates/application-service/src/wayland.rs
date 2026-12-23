use super::{
    ApplicationService, CapabilityStatus, ClipboardObservation, ClipboardObservationPort,
    ClipboardPort, ClipboardRepresentations, PlatformCapabilities, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, UiEvent};

/// Wayland 会话中可识别的 compositor 类型
///
/// 该枚举只描述探测到的桌面类型，不代表该 compositor 一定提供所有协议
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaylandCompositor {
    /// GNOME Wayland 会话
    Gnome,
    /// KDE Plasma Wayland 会话
    Kde,
    /// Hyprland Wayland 会话
    Hyprland,
    /// 已确认是 Wayland 但桌面类型未识别
    Other,
    /// 当前环境无法确认是 Wayland
    Unknown,
}

impl WaylandCompositor {
    /// 根据会话环境变量识别 compositor 类型
    ///
    /// @param environment 可注入的会话环境
    /// @return 识别到的 compositor 类型
    pub fn detect(environment: &WaylandEnvironment) -> Self {
        if !environment.is_wayland() {
            return Self::Unknown;
        }

        let desktop = environment.desktop_hint().to_ascii_lowercase();
        if desktop.contains("hyprland") || environment.hyprland_instance_signature {
            Self::Hyprland
        } else if desktop.contains("gnome") {
            Self::Gnome
        } else if desktop.contains("kde") || desktop.contains("plasma") {
            Self::Kde
        } else {
            Self::Other
        }
    }

    /// 返回面向诊断和界面的稳定名称
    ///
    /// @return compositor 稳定名称
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gnome => "GNOME",
            Self::Kde => "KDE",
            Self::Hyprland => "Hyprland",
            Self::Other => "Other Wayland compositor",
            Self::Unknown => "Unknown session",
        }
    }
}

/// 参与 Wayland compositor 探测的会话环境
///
/// 结构体允许测试在不修改进程环境和不连接 Wayland socket 的情况下复现不同桌面会话
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaylandEnvironment {
    /// `WAYLAND_DISPLAY` 的值
    pub wayland_display: Option<String>,
    /// `XDG_SESSION_TYPE` 的值
    pub xdg_session_type: Option<String>,
    /// `XDG_CURRENT_DESKTOP` 的值
    pub xdg_current_desktop: Option<String>,
    /// `XDG_SESSION_DESKTOP` 的值
    pub xdg_session_desktop: Option<String>,
    /// `DESKTOP_SESSION` 的值
    pub desktop_session: Option<String>,
    /// 是否检测到 Hyprland 的实例签名
    pub hyprland_instance_signature: bool,
}

impl WaylandEnvironment {
    /// 创建 GNOME Wayland fake 环境
    ///
    /// @return GNOME Wayland 会话环境
    pub fn gnome() -> Self {
        Self {
            wayland_display: Some("wayland-0".into()),
            xdg_session_type: Some("wayland".into()),
            xdg_current_desktop: Some("GNOME".into()),
            xdg_session_desktop: Some("gnome".into()),
            desktop_session: Some("gnome".into()),
            hyprland_instance_signature: false,
        }
    }

    /// 创建 KDE Plasma Wayland fake 环境
    ///
    /// @return KDE Wayland 会话环境
    pub fn kde() -> Self {
        Self {
            wayland_display: Some("wayland-0".into()),
            xdg_session_type: Some("wayland".into()),
            xdg_current_desktop: Some("KDE".into()),
            xdg_session_desktop: Some("plasma".into()),
            desktop_session: Some("plasma".into()),
            hyprland_instance_signature: false,
        }
    }

    /// 创建 Hyprland Wayland fake 环境
    ///
    /// @return Hyprland Wayland 会话环境
    pub fn hyprland() -> Self {
        Self {
            wayland_display: Some("wayland-1".into()),
            xdg_session_type: Some("wayland".into()),
            xdg_current_desktop: Some("Hyprland".into()),
            xdg_session_desktop: Some("Hyprland".into()),
            desktop_session: Some("hyprland".into()),
            hyprland_instance_signature: true,
        }
    }

    /// 从当前进程环境读取 Wayland 探测输入
    ///
    /// @return 当前进程可见的会话环境
    pub fn from_process() -> Self {
        Self {
            wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
            xdg_session_type: std::env::var("XDG_SESSION_TYPE").ok(),
            xdg_current_desktop: std::env::var("XDG_CURRENT_DESKTOP").ok(),
            xdg_session_desktop: std::env::var("XDG_SESSION_DESKTOP").ok(),
            desktop_session: std::env::var("DESKTOP_SESSION").ok(),
            hyprland_instance_signature: std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some(),
        }
    }

    /// 判断当前输入是否描述 Wayland 会话
    ///
    /// @return 会话类型是 Wayland 时返回 `true`
    pub fn is_wayland(&self) -> bool {
        self.xdg_session_type
            .as_deref()
            .is_some_and(|value| value.eq_ignore_ascii_case("wayland"))
            || self.wayland_display.is_some()
    }

    /// 合并桌面环境变量作为 compositor 识别提示
    ///
    /// @return 用分号连接的非空桌面提示
    fn desktop_hint(&self) -> String {
        [
            self.xdg_current_desktop.as_deref(),
            self.xdg_session_desktop.as_deref(),
            self.desktop_session.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(";")
    }
}

/// Wayland capability 探测所需的最小平台端口
///
/// 真实集成层可以把 socket 协议枚举和 D-Bus portal 查询放在实现中，核心服务只消费稳定能力状态
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait WaylandCapabilityProbe: Send {
    /// 读取 compositor 所在的会话环境
    ///
    /// @return 可用于识别 compositor 的会话环境
    fn environment(&self) -> WaylandEnvironment;

    /// 探测 `ext-data-control-v1` 或 `zwlr-data-control-manager-v1`
    ///
    /// @return data-control 能力状态
    fn data_control(&self) -> CapabilityStatus;

    /// 探测 XDG Desktop Portal `GlobalShortcuts`
    ///
    /// @return GlobalShortcuts portal 能力状态
    fn global_shortcuts_portal(&self) -> CapabilityStatus;
}

/// Wayland capability 探针兼容别名
///
/// 该别名让平台集成层可以使用更短的端口名称
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub use WaylandCapabilityProbe as WaylandProbe;

/// 可注入的 Wayland capability fake
///
/// 该 fake 不连接本机 compositor，适合 GNOME、KDE 和 Hyprland 的契约测试
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug)]
pub struct FakeWaylandProbe {
    /// 会话环境
    pub environment: WaylandEnvironment,
    /// data-control 状态
    pub data_control: CapabilityStatus,
    /// GlobalShortcuts portal 状态
    pub global_shortcuts_portal: CapabilityStatus,
}

impl FakeWaylandProbe {
    /// 创建一个带 GNOME 环境的 fake
    ///
    /// @return GNOME fake 探针
    pub fn gnome() -> Self {
        Self::new(WaylandEnvironment::gnome())
    }

    /// 创建一个带 KDE 环境的 fake
    ///
    /// @return KDE fake 探针
    pub fn kde() -> Self {
        Self::new(WaylandEnvironment::kde())
    }

    /// 创建一个带 Hyprland 环境的 fake
    ///
    /// @return Hyprland fake 探针
    pub fn hyprland() -> Self {
        Self::new(WaylandEnvironment::hyprland())
    }

    /// 使用指定会话环境创建 fake
    ///
    /// @param environment 会话环境
    /// @return 使用默认降级状态的 fake 探针
    pub fn new(environment: WaylandEnvironment) -> Self {
        Self {
            environment,
            data_control: CapabilityStatus::Unavailable {
                reason: "尚未探测 data-control 协议".into(),
            },
            global_shortcuts_portal: CapabilityStatus::Unavailable {
                reason: "尚未探测 GlobalShortcuts portal".into(),
            },
        }
    }

    /// 设置 data-control 探测状态
    ///
    /// @param status data-control 能力状态
    /// @return 更新后的 fake 探针
    pub fn with_data_control(mut self, status: CapabilityStatus) -> Self {
        self.data_control = status;
        self
    }

    /// 设置 GlobalShortcuts portal 探测状态
    ///
    /// @param status GlobalShortcuts portal 能力状态
    /// @return 更新后的 fake 探针
    pub fn with_global_shortcuts_portal(mut self, status: CapabilityStatus) -> Self {
        self.global_shortcuts_portal = status;
        self
    }
}

impl WaylandCapabilityProbe for FakeWaylandProbe {
    fn environment(&self) -> WaylandEnvironment {
        self.environment.clone()
    }

    fn data_control(&self) -> CapabilityStatus {
        self.data_control.clone()
    }

    fn global_shortcuts_portal(&self) -> CapabilityStatus {
        self.global_shortcuts_portal.clone()
    }
}

/// Wayland 首版 capability tier
///
/// Tier B 表示具备 data-control 后台剪切板能力，Tier C 表示只能走手动复制降级路径
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaylandCapabilityTier {
    /// 具备 data-control 的 Wayland 能力
    TierB,
    /// 不具备 data-control，仅保留手动复制的 Wayland 能力
    TierC,
}

/// Wayland 平台能力探测结果
///
/// 该结果把 compositor、data-control、GlobalShortcuts 和自动粘贴分别建模，避免把单项能力误报为完整支持
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaylandCapabilities {
    /// 能力分层
    pub tier: WaylandCapabilityTier,
    /// 探测到的 compositor
    pub compositor: WaylandCompositor,
    /// compositor 未识别时的具体原因
    pub compositor_reason: Option<String>,
    /// data-control 协议能力状态
    pub data_control: CapabilityStatus,
    /// GlobalShortcuts portal 能力状态
    pub global_shortcuts_portal: CapabilityStatus,
    /// 手动复制降级路径状态
    pub manual_copy: CapabilityStatus,
    /// 手动复制降级路径的说明
    pub manual_copy_reason: String,
    /// Wayland 自动粘贴能力状态
    pub auto_paste: CapabilityStatus,
    /// 原前台窗口恢复能力状态
    pub foreground_window: CapabilityStatus,
}

impl WaylandCapabilities {
    /// 使用可注入探针创建 Wayland 能力快照
    ///
    /// @param probe Wayland 平台能力探针
    /// @return 带有每项状态和原因的能力快照
    pub fn probe<P>(probe: &P) -> Self
    where
        P: WaylandCapabilityProbe,
    {
        let environment = probe.environment();
        let compositor = WaylandCompositor::detect(&environment);
        let compositor_reason = (compositor == WaylandCompositor::Unknown)
            .then(|| "当前会话不是可识别的 Wayland 会话".to_string());
        let data_control = probe.data_control();
        let global_shortcuts_portal = probe.global_shortcuts_portal();
        let has_data_control = data_control == CapabilityStatus::Available;
        let has_global_shortcuts = global_shortcuts_portal == CapabilityStatus::Available;
        let tier = if has_data_control && has_global_shortcuts {
            WaylandCapabilityTier::TierB
        } else {
            WaylandCapabilityTier::TierC
        };
        let manual_copy_reason = if has_data_control {
            "data-control 可用，无需手动复制降级".into()
        } else {
            "当前会话无法后台持久化剪切板，请使用手动复制".into()
        };

        Self {
            tier,
            compositor,
            compositor_reason,
            data_control,
            global_shortcuts_portal,
            manual_copy: CapabilityStatus::Available,
            manual_copy_reason,
            auto_paste: CapabilityStatus::Unavailable {
                reason: "Wayland compositor 安全策略不保证自动粘贴，请手动粘贴".into(),
            },
            foreground_window: CapabilityStatus::Unavailable {
                reason: "Wayland 不提供可靠的原前台窗口恢复接口".into(),
            },
        }
    }

    /// 使用可注入探针创建 Wayland 能力快照的兼容入口
    ///
    /// @param probe Wayland 平台能力探针
    /// @return 带有每项状态和原因的能力快照
    pub fn detect<P>(probe: &P) -> Self
    where
        P: WaylandCapabilityProbe,
    {
        Self::probe(probe)
    }

    /// 读取 compositor 状态及不可识别原因
    ///
    /// @return 已识别时返回名称，未识别时返回稳定原因
    pub fn compositor_status(&self) -> Result<WaylandCompositor, &str> {
        self.compositor_reason
            .as_deref()
            .map_or(Ok(self.compositor), Err)
    }

    /// 返回 data-control 的能力状态
    ///
    /// @return data-control 能力状态
    pub fn data_control_status(&self) -> &CapabilityStatus {
        &self.data_control
    }

    /// 返回 GlobalShortcuts portal 的能力状态
    ///
    /// @return GlobalShortcuts portal 能力状态
    pub fn global_shortcuts_status(&self) -> &CapabilityStatus {
        &self.global_shortcuts_portal
    }

    /// 使用当前进程环境和显式协议状态创建能力快照
    ///
    /// 该方法只读取环境变量，不连接 Wayland 或 D-Bus；协议状态仍由集成层注入
    ///
    /// @param data_control data-control 能力状态
    /// @param global_shortcuts_portal GlobalShortcuts portal 能力状态
    /// @return 当前会话的 Wayland 能力快照
    pub fn from_current_environment(
        data_control: CapabilityStatus,
        global_shortcuts_portal: CapabilityStatus,
    ) -> Self {
        let probe = FakeWaylandProbe {
            environment: WaylandEnvironment::from_process(),
            data_control,
            global_shortcuts_portal,
        };
        Self::probe(&probe)
    }

    /// 从当前进程环境探测 Wayland 命令边界
    ///
    /// data-control 仅在会话和 `wl-clipboard` 命令都存在时启用
    /// 该无宿主探针不持有 GlobalShortcuts 会话，因此保留明确降级状态
    ///
    /// @return 当前 Wayland 会话的能力快照
    pub fn from_process() -> Self {
        let environment = WaylandEnvironment::from_process();
        let data_control = if !environment.is_wayland() {
            CapabilityStatus::Unavailable {
                reason: "当前进程不是 Wayland 会话".into(),
            }
        } else if crate::native_command::command_available("wl-paste")
            && crate::native_command::command_available("wl-copy")
        {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: "未找到 wl-paste 或 wl-copy，保留手动复制路径".into(),
            }
        };
        let global_shortcuts_portal = CapabilityStatus::Unavailable {
            reason: "Wayland GlobalShortcuts portal 尚未接入，保留手动打开路径".into(),
        };
        Self::probe(&FakeWaylandProbe {
            environment,
            data_control,
            global_shortcuts_portal,
        })
    }

    /// 将 Wayland 能力映射为应用服务通用能力
    ///
    /// @return 应用服务可消费的平台能力快照
    pub fn platform_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            clipboard: self.data_control.clone(),
            global_hotkey: self.global_shortcuts_portal.clone(),
            auto_paste: self.auto_paste.clone(),
            foreground_window: self.foreground_window.clone(),
        }
    }

    /// 返回手动复制降级原因
    ///
    /// @return 面向用户的手动复制说明
    pub fn manual_copy_reason(&self) -> &str {
        &self.manual_copy_reason
    }

    /// 返回是否只能使用手动复制降级路径
    ///
    /// @return data-control 不可用时返回 `true`
    pub fn is_manual_copy_only(&self) -> bool {
        self.data_control != CapabilityStatus::Available
    }
}

/// Wayland 剪切板观察到的一次文本快照
///
/// `sequence` 由 data-control 适配层提供，用于避免重复消费同一变化
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaylandClipboardSnapshot {
    /// 剪切板变化序号
    pub sequence: u64,
    /// 当前剪切板中的纯文本
    pub plain_text: Option<String>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl WaylandClipboardSnapshot {
    /// 创建一次 Wayland 纯文本快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param plain_text 纯文本内容
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给采集循环的快照
    pub fn text(sequence: u64, plain_text: impl Into<String>, observed_at_ms: i64) -> Self {
        let plain_text = plain_text.into();
        Self {
            sequence,
            plain_text: Some(plain_text.clone()),
            representations: ClipboardRepresentations::from_plain_text(plain_text),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的 Wayland 快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(sequence: u64, observed_at_ms: i64) -> Self {
        Self {
            sequence,
            plain_text: None,
            representations: ClipboardRepresentations::default(),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建包含多表示和敏感状态的 Wayland 快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param representations 可用内容表示
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 Wayland 采集循环的快照
    pub fn with_representations(
        sequence: u64,
        representations: ClipboardRepresentations,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        Self {
            sequence,
            plain_text: representations.plain_text().map(str::to_owned),
            representations,
            sensitive,
            observed_at_ms,
        }
    }
}

/// Wayland data-control 剪切板 API 的最小抽象
///
/// 真实实现可在集成层选择 `ext-data-control-v1` 或 `zwlr-data-control-manager-v1`
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait WaylandClipboardApi: Send {
    /// 读取下一次剪切板变化
    ///
    /// @return Wayland 剪切板快照
    /// @throws PortError 平台协议读取失败时返回
    fn next_change(&mut self) -> Result<WaylandClipboardSnapshot, PortError>;

    /// 写入纯文本到 Wayland 剪切板
    ///
    /// @param text 要写入的纯文本
    /// @throws PortError 平台协议写入失败时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError>;

    /// 写入剪切板中的全部可用表示
    ///
    /// 默认实现回退到纯文本，原生集成可覆盖以保留 HTML、图片和文件表示
    ///
    /// @param representations 要写回的表示集合
    /// @param _mode 写回模式
    /// @throws PortError 平台 API 写入失败时返回
    fn write_representations(
        &mut self,
        representations: &ClipboardRepresentations,
        _mode: PasteMode,
    ) -> Result<(), PortError> {
        let text = representations
            .plain_text()
            .map(str::to_owned)
            .or_else(|| representations.preview_source())
            .ok_or_else(|| {
                PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
            })?;
        self.write_text(&text)
    }
}

/// Wayland 文本剪切板端口适配器
///
/// 适配器只依赖注入的 data-control API，不链接任何本机 Wayland 库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct WaylandTextClipboardAdapter<A> {
    api: A,
}

impl<A> WaylandTextClipboardAdapter<A> {
    /// 使用 Wayland 平台 API 创建文本适配器
    ///
    /// @param api Wayland 剪切板 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self { api }
    }

    /// 返回底层 Wayland API 的可变引用
    ///
    /// @return Wayland API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次 Wayland 剪切板变化
    ///
    /// @return Wayland 剪切板快照
    /// @throws PortError 平台协议读取失败时返回
    pub fn next_change(&mut self) -> Result<WaylandClipboardSnapshot, PortError>
    where
        A: WaylandClipboardApi,
    {
        self.api.next_change()
    }
}

impl<A> ClipboardPort for WaylandTextClipboardAdapter<A>
where
    A: WaylandClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 Linux Wayland 文本端口无法写回该条目的纯文本表示",
            )
        })?;
        match mode {
            PasteMode::Default | PasteMode::PlainText => self.api.write_text(text),
        }
    }

    fn write_representations(
        &mut self,
        record: &ClipRecord,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        if representations.is_empty() {
            return self.write(record, mode);
        }
        self.api.write_representations(representations, mode)
    }
}

/// Wayland 文本剪切板采集循环
///
/// 每个变化序号最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct WaylandTextCapture<A> {
    adapter: WaylandTextClipboardAdapter<A>,
    last_sequence: Option<u64>,
}

impl<A> WaylandTextCapture<A>
where
    A: WaylandClipboardApi,
{
    /// 创建 Wayland 文本采集循环
    ///
    /// @param api Wayland 剪切板 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: WaylandTextClipboardAdapter::new(api),
            last_sequence: None,
        }
    }

    /// 读取一次尚未消费的 Wayland 剪切板变化
    ///
    /// @return 尚未消费的剪切板观察结果
    /// @throws PortError 平台观察 API 失败时返回
    pub fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_sequence == Some(snapshot.sequence) {
            return Ok(None);
        }
        self.last_sequence = Some(snapshot.sequence);
        let representations = if snapshot.representations.is_empty() {
            match snapshot.plain_text {
                Some(plain_text) => ClipboardRepresentations::from_plain_text(plain_text),
                None => return Ok(None),
            }
        } else {
            snapshot.representations
        };
        Ok(Some(
            ClipboardObservation::with_representations_and_sensitive_state(
                representations,
                None,
                snapshot.observed_at_ms,
                snapshot.sensitive,
            ),
        ))
    }

    /// 轮询一次剪切板变化并交给应用服务
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn poll(&mut self, service: &mut ApplicationService) -> Result<Vec<UiEvent>, PortError> {
        Ok(self
            .next_observation()?
            .map(|observation| service.capture(observation))
            .unwrap_or_default())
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
    pub fn into_clipboard_port(self) -> WaylandTextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for WaylandTextCapture<A>
where
    A: WaylandClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }
}

/// Wayland 文本采集 runner 的语义别名
///
/// 该别名保留采集循环与应用服务之间的测试 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type WaylandTextCaptureRunner<A> = WaylandTextCapture<A>;

/// Wayland 平台真实适配器的编译边界
///
/// 原生实现由上层集成注入，不引入本机不可用的 Wayland 依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub mod native {
    use super::{WaylandClipboardApi, WaylandClipboardSnapshot};
    use crate::native_command::{
        capture, capture_bytes, now_ms, sequence_bytes, write, write_bytes,
    };
    use crate::{ClipboardRepresentation, ClipboardRepresentations, GlobalHotkeyPort, PortError};

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    use ashpd::desktop::{
        global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut},
        CreateSessionOptions,
    };
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    use futures_util::StreamExt;
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{sync_channel, SyncSender},
    };
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    use std::thread;
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    use std::time::Duration;

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    const PORTAL_SHORTCUT_ID: &str = "open-history";
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    const PORTAL_APP_ID: &str = "org.lumaclip.LumaClip";
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    static PORTAL_PRESSED_EVENTS: AtomicUsize = AtomicUsize::new(0);
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    static PORTAL_EVENT_STREAM_FAILURES: AtomicUsize = AtomicUsize::new(0);

    /// 通过 `wl-paste` 和 `wl-copy` 接入 Wayland data-control 剪切板
    ///
    /// 该实现使用 wl-clipboard 命令，不链接协议生成库；协议能力和全局快捷键状态仍由 compositor 探针提供
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WaylandCommandClipboard;

    impl WaylandClipboardApi for WaylandCommandClipboard {
        fn next_change(&mut self) -> Result<WaylandClipboardSnapshot, crate::PortError> {
            let text = capture("wl-paste", &["--no-newline"])?;
            let mut values = vec![ClipboardRepresentation::PlainText(text)];
            append_text_representation(&mut values, "text/html");
            append_bytes_representation(&mut values, "text/rtf");
            append_bytes_representation(&mut values, "image/png");
            let representations = ClipboardRepresentations::new(values);
            Ok(WaylandClipboardSnapshot::with_representations(
                representation_sequence(&representations),
                representations,
                now_ms(),
                clipboard_domain::SensitiveState::Normal,
            ))
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            write("wl-copy", &[], text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            if matches!(mode, clipboard_domain::PasteMode::PlainText) {
                return write_plain_text(self, representations);
            }
            for value in representations.iter() {
                let (ClipboardRepresentation::Image { mime_type, data }
                | ClipboardRepresentation::RichText { mime_type, data }) = value
                else {
                    continue;
                };
                if mime_type.eq_ignore_ascii_case("text/html")
                    || mime_type.eq_ignore_ascii_case("text/rtf")
                    || mime_type.eq_ignore_ascii_case("image/png")
                {
                    return write_bytes("wl-copy", &["--type", mime_type], data);
                }
            }
            if let Some(html) = representations.iter().find_map(|value| match value {
                ClipboardRepresentation::Html(value) => Some(value.as_bytes()),
                _ => None,
            }) {
                return write_bytes("wl-copy", &["--type", "text/html"], html);
            }
            write_plain_text(self, representations)
        }
    }

    /// 尝试读取指定 MIME 类型的 UTF-8 表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param mime_type 要读取的 MIME 类型
    fn append_text_representation(values: &mut Vec<ClipboardRepresentation>, mime_type: &str) {
        let Ok(value) = capture("wl-paste", &["--no-newline", "--type", mime_type]) else {
            return;
        };
        if value.is_empty() || !mime_type.eq_ignore_ascii_case("text/html") {
            return;
        }
        values.push(ClipboardRepresentation::Html(value));
    }

    /// 尝试读取指定 MIME 类型的二进制表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param mime_type 要读取的 MIME 类型
    fn append_bytes_representation(values: &mut Vec<ClipboardRepresentation>, mime_type: &str) {
        let Ok(data) = capture_bytes("wl-paste", &["--no-newline", "--type", mime_type]) else {
            return;
        };
        if data.is_empty() {
            return;
        }
        if mime_type.starts_with("image/") {
            values.push(ClipboardRepresentation::Image {
                mime_type: mime_type.into(),
                data,
            });
        } else {
            values.push(ClipboardRepresentation::RichText {
                mime_type: mime_type.into(),
                data,
            });
        }
    }

    /// 计算所有表示的变化令牌
    ///
    /// @param representations 剪切板表示集合
    /// @return 稳定的非零变化令牌
    fn representation_sequence(representations: &ClipboardRepresentations) -> u64 {
        let mut bytes = Vec::new();
        for value in representations.iter() {
            match value {
                ClipboardRepresentation::PlainText(text) | ClipboardRepresentation::Html(text) => {
                    bytes.extend_from_slice(text.as_bytes());
                }
                ClipboardRepresentation::RichText { mime_type, data }
                | ClipboardRepresentation::Image { mime_type, data } => {
                    bytes.extend_from_slice(mime_type.as_bytes());
                    bytes.extend_from_slice(data);
                }
                ClipboardRepresentation::File { uri, .. }
                | ClipboardRepresentation::Uri { uri } => bytes.extend_from_slice(uri.as_bytes()),
            }
        }
        sequence_bytes(&bytes)
    }

    /// 用集合中的纯文本表示写回 Wayland 剪切板
    ///
    /// @param clipboard Wayland 剪切板端口
    /// @param representations 剪切板表示集合
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 没有纯文本表示或系统写回失败时返回
    fn write_plain_text(
        clipboard: &mut WaylandCommandClipboard,
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        let text = representations
            .plain_text()
            .map(str::to_owned)
            .or_else(|| representations.preview_source())
            .ok_or_else(|| {
                PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
            })?;
        clipboard.write_text(&text)
    }

    /// Wayland 原生剪切板边界的兼容别名
    pub type WaylandNativeBoundary = WaylandCommandClipboard;

    /// 将应用快捷键格式转换为 XDG GlobalShortcuts 格式
    ///
    /// @param shortcut 应用内部的快捷键描述
    /// @return XDG 规范快捷键，或稳定的解析错误
    pub fn normalize_portal_shortcut(shortcut: &str) -> Result<String, PortError> {
        let mut modifiers = Vec::new();
        let mut key = None;
        for token in shortcut.split('+') {
            let token = token.trim();
            if token.is_empty() {
                return Err(PortError::new(
                    "hotkey_invalid",
                    "Wayland 快捷键包含空白按键片段",
                ));
            }
            let normalized = token.to_ascii_lowercase();
            let modifier = match normalized.as_str() {
                "cmdorctrl" | "ctrl" | "control" => Some("CTRL"),
                "shift" => Some("SHIFT"),
                "alt" | "option" => Some("ALT"),
                "logo" | "meta" | "super" | "cmd" | "command" => Some("LOGO"),
                _ => None,
            };
            if let Some(modifier) = modifier {
                if modifiers.contains(&modifier) {
                    return Err(PortError::new(
                        "hotkey_invalid",
                        "Wayland 快捷键包含重复修饰键",
                    ));
                }
                modifiers.push(modifier);
            } else {
                if key.is_some() {
                    return Err(PortError::new(
                        "hotkey_invalid",
                        "Wayland 快捷键只能包含一个主按键",
                    ));
                }
                key = Some(token.to_owned());
            }
        }
        let key =
            key.ok_or_else(|| PortError::new("hotkey_invalid", "Wayland 快捷键缺少主按键"))?;
        let key = if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() {
            key.to_ascii_lowercase()
        } else {
            key
        };
        if modifiers.is_empty() {
            Ok(key)
        } else {
            Ok(format!("{}+{key}", modifiers.join("+")))
        }
    }

    /// 读取 Wayland portal 快捷键事件并清空队列
    ///
    /// @return 当前已按下的 portal 快捷键数量
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    pub fn drain_portal_pressed_event_count() -> usize {
        PORTAL_PRESSED_EVENTS.swap(0, Ordering::AcqRel)
    }

    /// 读取并清空 portal 事件流失败次数
    ///
    /// @return 自上次读取以来的失败或断流次数
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    pub fn drain_portal_event_stream_failure_count() -> usize {
        PORTAL_EVENT_STREAM_FAILURES.swap(0, Ordering::AcqRel)
    }

    /// 通过 XDG GlobalShortcuts portal 注册 Wayland 快捷键
    ///
    /// 该端口保留 portal 会话和 Activated 事件流，并将按下事件压入宿主轮询队列
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    #[derive(Default)]
    pub struct WaylandPortalGlobalHotkey {
        registered: bool,
    }

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    impl GlobalHotkeyPort for WaylandPortalGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if self.registered {
                return Ok(());
            }
            let trigger = normalize_portal_shortcut(shortcut)?;
            let (sender, receiver) = sync_channel(1);
            thread::Builder::new()
                .name("lumaclip-wayland-portal".into())
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = sender.send(Err(format!("无法创建 portal 运行时: {error}")));
                            return;
                        }
                    };
                    runtime.block_on(portal_event_loop(trigger, sender));
                })
                .map_err(|error| {
                    PortError::new(
                        "hotkey_unavailable",
                        format!("无法启动 Wayland GlobalShortcuts 线程: {error}"),
                    )
                })?;
            match receiver.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => {
                    self.registered = true;
                    Ok(())
                }
                Ok(Err(reason)) => Err(PortError::new("hotkey_unavailable", reason)),
                Err(error) => Err(PortError::new(
                    "hotkey_unavailable",
                    format!("Wayland GlobalShortcuts portal 注册超时: {error}"),
                )),
            }
        }
    }

    /// 建立 portal 会话并消费 Activated 信号
    ///
    /// @param trigger XDG 规范快捷键
    /// @param ready 注册结果发送端
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    async fn portal_event_loop(trigger: String, ready: SyncSender<Result<(), String>>) {
        if let Ok(app_id) = PORTAL_APP_ID.parse::<ashpd::AppID>() {
            if let Err(error) = ashpd::register_host_app(app_id).await {
                eprintln!("Wayland host app 注册不可用: {error}");
            }
        }
        let portal = match GlobalShortcuts::new().await {
            Ok(portal) => portal,
            Err(error) => {
                let _ = ready.send(Err(format!("GlobalShortcuts portal 不可用: {error}")));
                return;
            }
        };
        let session = match portal.create_session(CreateSessionOptions::default()).await {
            Ok(session) => session,
            Err(error) => {
                let _ = ready.send(Err(format!("无法创建 GlobalShortcuts 会话: {error}")));
                return;
            }
        };
        let request = match portal
            .bind_shortcuts(
                &session,
                &[NewShortcut::new(PORTAL_SHORTCUT_ID, "打开 LumaClip 历史")
                    .preferred_trigger(Some(trigger.as_str()))],
                None,
                BindShortcutsOptions::default(),
            )
            .await
        {
            Ok(request) => request,
            Err(error) => {
                let _ = ready.send(Err(format!("无法绑定 GlobalShortcuts 快捷键: {error}")));
                return;
            }
        };
        let bound = match request.response() {
            Ok(bound) => bound,
            Err(error) => {
                let _ = ready.send(Err(format!("GlobalShortcuts 绑定被拒绝: {error}")));
                return;
            }
        };
        if !bound
            .shortcuts()
            .iter()
            .any(|shortcut| shortcut.id() == PORTAL_SHORTCUT_ID)
        {
            let _ = ready.send(Err(
                "GlobalShortcuts 未返回 open-history 绑定，保留手动打开路径".into(),
            ));
            return;
        }
        if ready.send(Ok(())).is_err() {
            return;
        }
        loop {
            let mut activated = match portal.receive_activated().await {
                Ok(activated) => activated,
                Err(error) => {
                    PORTAL_EVENT_STREAM_FAILURES.fetch_add(1, Ordering::AcqRel);
                    eprintln!("Wayland GlobalShortcuts 事件流不可用，将重试: {error}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            while let Some(event) = activated.next().await {
                if event.shortcut_id() == PORTAL_SHORTCUT_ID {
                    PORTAL_PRESSED_EVENTS.fetch_add(1, Ordering::AcqRel);
                }
            }
            PORTAL_EVENT_STREAM_FAILURES.fetch_add(1, Ordering::AcqRel);
            eprintln!("Wayland GlobalShortcuts 事件流已结束，将重试");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// 未启用 GlobalShortcuts portal 时的 Wayland 全局快捷键降级边界
    ///
    /// 该边界用于命令行 seam 或未启用 portal 依赖的构建
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WaylandUnavailableGlobalHotkey;

    impl GlobalHotkeyPort for WaylandUnavailableGlobalHotkey {
        fn register(&mut self, _shortcut: &str) -> Result<(), PortError> {
            Err(PortError::new(
                "hotkey_unavailable",
                "当前构建未启用 Wayland GlobalShortcuts portal，请手动打开历史",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GNOME data-control 和 GlobalShortcuts 同时可用时应报告 Tier B
    #[test]
    fn gnome_data_control_and_portal_are_tier_b() {
        let probe = FakeWaylandProbe::gnome()
            .with_data_control(CapabilityStatus::Available)
            .with_global_shortcuts_portal(CapabilityStatus::Available);

        let capabilities = WaylandCapabilities::probe(&probe);

        assert_eq!(capabilities.compositor, WaylandCompositor::Gnome);
        assert_eq!(capabilities.tier, WaylandCapabilityTier::TierB);
        assert_eq!(capabilities.data_control, CapabilityStatus::Available);
        assert_eq!(
            capabilities.global_shortcuts_portal,
            CapabilityStatus::Available
        );
        assert_eq!(capabilities.manual_copy, CapabilityStatus::Available);
        assert!(capabilities.manual_copy_reason().contains("无需"));
    }

    /// KDE 缺少 data-control 时应保留手动复制路径和具体原因
    #[test]
    fn kde_without_data_control_exposes_manual_copy_reason() {
        let probe = FakeWaylandProbe::kde()
            .with_data_control(CapabilityStatus::Unavailable {
                reason: "compositor 未发布 data-control 协议".into(),
            })
            .with_global_shortcuts_portal(CapabilityStatus::Available);

        let capabilities = WaylandCapabilities::probe(&probe);

        assert_eq!(capabilities.compositor, WaylandCompositor::Kde);
        assert_eq!(capabilities.tier, WaylandCapabilityTier::TierC);
        assert_eq!(
            capabilities.data_control,
            CapabilityStatus::Unavailable {
                reason: "compositor 未发布 data-control 协议".into(),
            }
        );
        assert_eq!(capabilities.manual_copy, CapabilityStatus::Available);
        assert!(capabilities.manual_copy_reason().contains("手动复制"));
        assert_eq!(
            capabilities.platform_capabilities().clipboard,
            CapabilityStatus::Unavailable {
                reason: "compositor 未发布 data-control 协议".into(),
            }
        );
    }

    /// Hyprland 缺少 GlobalShortcuts 时必须降级 Tier，同时保留 data-control 剪切板能力
    #[test]
    fn hyprland_without_portal_keeps_clipboard_but_degrades_hotkey() {
        let probe = FakeWaylandProbe::hyprland()
            .with_data_control(CapabilityStatus::Available)
            .with_global_shortcuts_portal(CapabilityStatus::Unavailable {
                reason: "GlobalShortcuts portal 不可用".into(),
            });

        let capabilities = WaylandCapabilities::probe(&probe);

        assert_eq!(capabilities.compositor, WaylandCompositor::Hyprland);
        assert_eq!(capabilities.tier, WaylandCapabilityTier::TierC);
        assert_eq!(capabilities.data_control, CapabilityStatus::Available);
        assert_eq!(
            capabilities.global_shortcuts_portal,
            CapabilityStatus::Unavailable {
                reason: "GlobalShortcuts portal 不可用".into(),
            }
        );
        assert_eq!(
            capabilities.platform_capabilities().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: "GlobalShortcuts portal 不可用".into(),
            }
        );
        assert!(!capabilities.is_manual_copy_only());
    }

    /// 默认快捷键应转换为 XDG portal 使用的修饰键和小写字母
    #[test]
    fn portal_shortcut_normalization_uses_xdg_tokens() {
        assert_eq!(
            native::normalize_portal_shortcut("CmdOrCtrl+Shift+V").unwrap(),
            "CTRL+SHIFT+v"
        );
        assert_eq!(
            native::normalize_portal_shortcut("Alt+F1").unwrap(),
            "ALT+F1"
        );
    }

    /// portal 快捷键应拒绝重复修饰键和多个主按键
    #[test]
    fn portal_shortcut_normalization_rejects_ambiguous_input() {
        assert_eq!(
            native::normalize_portal_shortcut("Ctrl+Ctrl+V")
                .unwrap_err()
                .code,
            "hotkey_invalid"
        );
        assert_eq!(
            native::normalize_portal_shortcut("Ctrl+V+L")
                .unwrap_err()
                .code,
            "hotkey_invalid"
        );
    }
}

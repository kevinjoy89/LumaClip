use super::{
    ApplicationService, CapabilityStatus, CapabilityUnavailableReason, ClipboardObservation,
    ClipboardObservationPort, ClipboardPort, ClipboardRepresentations, PlatformCapabilities,
    PortError,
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
                reason: CapabilityUnavailableReason::WaylandDataControlNotProbed,
            },
            global_shortcuts_portal: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandGlobalShortcutsNotProbed,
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
        self.data_control
    }

    fn global_shortcuts_portal(&self) -> CapabilityStatus {
        self.global_shortcuts_portal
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

/// Wayland data-control 协议探测结果
///
/// 区分协议可用但当前没有内容与工具缺失、协议缺失或连接失败，避免把空剪贴板当作能力不可用
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaylandDataControlProbe {
    /// data-control 协议可用且当前剪贴板有内容
    #[cfg(any(target_os = "linux", test))]
    ContentAvailable,
    /// data-control 协议可用但当前剪贴板为空或没有可读 MIME
    #[cfg(any(target_os = "linux", test))]
    ClipboardEmpty,
    /// compositor 未提供 data-control 协议
    #[cfg(any(target_os = "linux", test))]
    ProtocolUnavailable,
    /// Wayland socket 连接或协议通信失败
    ConnectionFailed,
}

/// 根据会话、命令边界与 data-control 探测结果生成能力状态
///
/// 空剪贴板属于可用协议下的正常状态，只有工具缺失、协议缺失或连接失败才报告不可用
///
/// @param is_wayland 当前进程是否处于 Wayland 会话
/// @param wl_paste_available `wl-paste` 是否可执行
/// @param wl_copy_available `wl-copy` 是否可执行
/// @param probe data-control 协议探测结果
/// @return data-control 能力状态
pub(crate) fn wayland_data_control_status(
    is_wayland: bool,
    wl_paste_available: bool,
    wl_copy_available: bool,
    probe: WaylandDataControlProbe,
) -> CapabilityStatus {
    if !is_wayland {
        return CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::WaylandNotWaylandSession,
        };
    }
    if !wl_paste_available || !wl_copy_available {
        return CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::WaylandWlClipboardUnavailable,
        };
    }
    match probe {
        #[cfg(any(target_os = "linux", test))]
        WaylandDataControlProbe::ContentAvailable | WaylandDataControlProbe::ClipboardEmpty => {
            CapabilityStatus::Available
        }
        #[cfg(any(target_os = "linux", test))]
        WaylandDataControlProbe::ProtocolUnavailable => CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::WaylandDataControlProtocolUnavailable,
        },
        WaylandDataControlProbe::ConnectionFailed => CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::WaylandWlClipboardUnavailable,
        },
    }
}

/// 在一次能力探测中短暂重试连接类失败
///
/// 只重试可恢复的 `ConnectionFailed`，不掩盖协议缺失或工具缺失；这样启动瞬间的连接抖动
/// 不会让静态能力快照永久停在不可用状态
///
/// @param probe data-control 协议探测函数
/// @return 重试后得到的探测结果
fn probe_data_control_with_retry<P>(probe: &mut P) -> WaylandDataControlProbe
where
    P: FnMut() -> WaylandDataControlProbe,
{
    const MAX_ATTEMPTS: usize = 3;

    let mut outcome = probe();
    let mut attempts = 1;
    while outcome == WaylandDataControlProbe::ConnectionFailed && attempts < MAX_ATTEMPTS {
        attempts += 1;
        outcome = probe();
    }
    outcome
}

/// 探测当前 Wayland 会话的 data-control 协议
///
/// 真实实现连接 compositor 并枚举当前 MIME 类型；剪贴板为空时仍视为协议可用
///
/// @return 不依赖当前剪贴板内容的协议探测结果
#[cfg(target_os = "linux")]
fn probe_wayland_data_control() -> WaylandDataControlProbe {
    use wl_clipboard_rs::paste::{get_mime_types, ClipboardType, Error, Seat};

    match get_mime_types(ClipboardType::Regular, Seat::Unspecified) {
        Ok(_) => WaylandDataControlProbe::ContentAvailable,
        Err(Error::ClipboardEmpty | Error::NoMimeType | Error::NoSeats) => {
            WaylandDataControlProbe::ClipboardEmpty
        }
        Err(Error::MissingProtocol { .. }) => WaylandDataControlProbe::ProtocolUnavailable,
        Err(
            Error::SocketOpenError(_)
            | Error::WaylandConnection(_)
            | Error::WaylandCommunication(_)
            | Error::PipeCreation(_)
            | Error::PrimarySelectionUnsupported
            | Error::SeatNotFound,
        ) => WaylandDataControlProbe::ConnectionFailed,
    }
}

/// 非 Linux 构建的 data-control 协议探测占位
///
/// @return 固定报告连接失败，不伪造协议可用
#[cfg(not(target_os = "linux"))]
fn probe_wayland_data_control() -> WaylandDataControlProbe {
    WaylandDataControlProbe::ConnectionFailed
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
                reason: CapabilityUnavailableReason::WaylandAutoPasteUnsupported,
            },
            foreground_window: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandForegroundRestoreUnsupported,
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
    /// data-control 仅在会话和 `wl-clipboard` 命令都存在时启用，并实际连接 compositor 探测协议；
    /// 当前剪贴板为空不视为协议不可用
    /// 该无宿主探针不持有 GlobalShortcuts 会话，因此保留明确降级状态
    ///
    /// @return 当前 Wayland 会话的能力快照
    pub fn from_process() -> Self {
        Self::from_environment_with(
            WaylandEnvironment::from_process(),
            crate::native_command::command_available,
            probe_wayland_data_control,
        )
    }

    /// 使用可注入的环境、命令检查与协议探测创建 Wayland 能力快照
    ///
    /// @param environment Wayland 会话环境
    /// @param command_available 判断命令是否可执行的函数
    /// @param probe_data_control data-control 协议探测函数
    /// @return 当前会话的 Wayland 能力快照
    fn from_environment_with<C, P>(
        environment: WaylandEnvironment,
        command_available: C,
        mut probe_data_control: P,
    ) -> Self
    where
        C: Fn(&str) -> bool,
        P: FnMut() -> WaylandDataControlProbe,
    {
        let is_wayland = environment.is_wayland();
        let wl_paste = is_wayland && command_available("wl-paste");
        let wl_copy = is_wayland && command_available("wl-copy");
        let data_control = if is_wayland && wl_paste && wl_copy {
            let probe = probe_data_control_with_retry(&mut probe_data_control);
            wayland_data_control_status(true, true, true, probe)
        } else {
            wayland_data_control_status(
                is_wayland,
                wl_paste,
                wl_copy,
                WaylandDataControlProbe::ConnectionFailed,
            )
        };
        let global_shortcuts_portal = CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::WaylandGlobalShortcutsNotIntegrated,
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
            clipboard: self.data_control,
            global_hotkey: self.global_shortcuts_portal,
            auto_paste: self.auto_paste,
            foreground_window: self.foreground_window,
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
    /// 当前协议或桌面集成可提供的来源应用
    pub source_app: Option<clipboard_domain::SourceApp>,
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
            source_app: None,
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
            source_app: None,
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
            source_app: None,
            representations,
            sensitive,
            observed_at_ms,
        }
    }

    /// 为快照设置平台可提供的来源应用
    ///
    /// @param source_app 来源应用元数据
    /// @return 更新来源应用后的快照
    pub fn with_source_app(mut self, source_app: Option<clipboard_domain::SourceApp>) -> Self {
        self.source_app = source_app;
        self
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
                snapshot.source_app,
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
    #[cfg(not(target_os = "linux"))]
    use crate::native_command::{capture, capture_bytes, sequence_bytes};
    use crate::native_command::{
        now_ms, parse_uri_list, uri_list_from_representations, write, write_bytes,
        write_with_plain_fallback,
    };
    use crate::{ClipboardRepresentation, ClipboardRepresentations, GlobalHotkeyPort, PortError};
    #[cfg(target_os = "linux")]
    use std::io::Read;
    #[cfg(target_os = "linux")]
    use std::sync::mpsc::{self, Receiver, TryRecvError};
    #[cfg(target_os = "linux")]
    use std::thread;
    #[cfg(target_os = "linux")]
    use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};
    #[cfg(target_os = "linux")]
    use wl_clipboard_rs::paste::Seat;
    #[cfg(target_os = "linux")]
    use wl_clipboard_rs::watch::{
        CancelHandle, ClipboardEvent, ClipboardType as WatchClipboardType, Offer, Watcher,
    };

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
    use std::time::Duration;

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    const PORTAL_SHORTCUT_ID: &str = "open-history";
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    const PORTAL_APP_ID: &str = "org.lumaclip.LumaClip";
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    static PORTAL_PRESSED_EVENTS: AtomicUsize = AtomicUsize::new(0);
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    static PORTAL_EVENT_STREAM_FAILURES: AtomicUsize = AtomicUsize::new(0);

    /// 通过 data-control 事件流与 `wl-copy` 接入 Wayland 剪切板
    ///
    /// 变化监听由 `wl-clipboard-rs` data-control watcher 提供，正文、敏感标记和来源从同一个
    /// selection offer 读取；无新事件时返回上一变化令牌，避免相同正文再次复制被误吞
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Default)]
    pub struct WaylandCommandClipboard {
        #[cfg(target_os = "linux")]
        watcher: Option<WaylandWatchReceiver>,
    }

    impl WaylandClipboardApi for WaylandCommandClipboard {
        fn next_change(&mut self) -> Result<WaylandClipboardSnapshot, crate::PortError> {
            #[cfg(target_os = "linux")]
            {
                if self.watcher.is_none() {
                    self.watcher = Some(WaylandWatchReceiver::start()?);
                }
                self.watcher
                    .as_mut()
                    .expect("watcher 已初始化")
                    .next_snapshot()
            }
            #[cfg(not(target_os = "linux"))]
            {
                let plain_text = capture("wl-paste", &["--no-newline"]);
                let mut values = Vec::new();
                match plain_text {
                    Ok(text) if !text.is_empty() => {
                        values.push(ClipboardRepresentation::PlainText(text));
                    }
                    Ok(_) => {}
                    Err(error) if !has_other_wayland_representation() => return Err(error),
                    Err(_) => {}
                }
                append_text_representation(&mut values, "text/html");
                append_bytes_representation(&mut values, "text/rtf");
                append_bytes_representation(&mut values, "image/png");
                append_uri_list_representation(&mut values);
                if values.is_empty() {
                    return Err(PortError::new(
                        "clipboard_read_failed",
                        "当前 Wayland 剪切板没有可支持的表示",
                    ));
                }
                let representations = ClipboardRepresentations::new(values);
                let sensitive = crate::native_command::password_manager_hint_state(
                    || capture("wl-paste", &["--list-types"]),
                    || {
                        capture(
                            "wl-paste",
                            &["--no-newline", "--type", "x-kde-passwordManagerHint"],
                        )
                    },
                );
                Ok(WaylandClipboardSnapshot::with_representations(
                    representation_sequence(&representations),
                    representations,
                    now_ms(),
                    sensitive,
                ))
            }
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
            // data-control 可用时一次性发布全部 MIME，失败再沿用单 target 命令降级
            #[cfg(target_os = "linux")]
            if write_native_representations(representations).is_ok() {
                return Ok(());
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
                    return write_with_plain_fallback(
                        self,
                        representations,
                        |_clipboard| write_bytes("wl-copy", &["--type", mime_type], data),
                        |clipboard, text| clipboard.write_text(text),
                    );
                }
            }
            if let Some(html) = representations.iter().find_map(|value| match value {
                ClipboardRepresentation::Html(value) => Some(value.as_bytes()),
                _ => None,
            }) {
                return write_with_plain_fallback(
                    self,
                    representations,
                    |_clipboard| write_bytes("wl-copy", &["--type", "text/html"], html),
                    |clipboard, text| clipboard.write_text(text),
                );
            }
            if let Some(uri_list) = uri_list_from_representations(representations) {
                return write_with_plain_fallback(
                    self,
                    representations,
                    |_clipboard| {
                        write_bytes("wl-copy", &["--type", "text/uri-list"], uri_list.as_bytes())
                    },
                    |clipboard, text| clipboard.write_text(text),
                );
            }
            write_plain_text(self, representations)
        }
    }

    /// Wayland data-control 监听线程的接收端
    ///
    /// 监听线程在同一个不可变 selection offer 内读取全部内容和敏感标记，再通过通道交给轮询入口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[cfg(target_os = "linux")]
    struct WaylandWatchReceiver {
        receiver: Receiver<WaylandWatchEvent>,
        cancel: CancelHandle,
        state: WaylandWatchState,
    }

    /// Wayland data-control 监听线程发送的事件
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-30
    #[cfg(any(target_os = "linux", test))]
    #[derive(Debug)]
    pub(super) enum WaylandWatchEvent {
        /// 成功读取或降级后的剪切板快照
        Snapshot(WaylandClipboardSnapshot),
        /// 非致命的剪切板对象超限错误
        SizeLimitExceeded {
            /// 本次变化事件对应的选择序号
            sequence: u64,
            /// 稳定的超限端口错误
            error: PortError,
        },
        /// 监听线程不可恢复的致命错误
        Fatal(PortError),
    }

    /// Wayland data-control 监听轮询的纯状态机
    ///
    /// 超限错误只返回给当前轮询并推进序号，不写入致命错误；监听线程断开或协议失败才锁死后续轮询
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-30
    #[cfg(any(target_os = "linux", test))]
    #[derive(Debug, Default)]
    pub(super) struct WaylandWatchState {
        last_sequence: u64,
        fatal_error: Option<PortError>,
    }

    #[cfg(any(target_os = "linux", test))]
    impl WaylandWatchState {
        /// 应用一次监听事件并生成当前轮询结果
        ///
        /// @param event 监听线程发送的事件，通道暂无事件时为 `None`
        /// @param observed_at_ms 当前轮询时间戳
        /// @return 应交给上层的快照或错误
        /// @throws PortError 超限非致命错误或监听器致命错误时返回
        pub(super) fn apply_event(
            &mut self,
            event: Option<WaylandWatchEvent>,
            observed_at_ms: i64,
        ) -> Result<WaylandClipboardSnapshot, PortError> {
            if let Some(error) = &self.fatal_error {
                return Err(error.clone());
            }
            match event {
                Some(WaylandWatchEvent::Snapshot(snapshot)) => {
                    self.last_sequence = snapshot.sequence;
                    Ok(snapshot)
                }
                Some(WaylandWatchEvent::SizeLimitExceeded { sequence, error }) => {
                    self.last_sequence = sequence;
                    Err(error)
                }
                Some(WaylandWatchEvent::Fatal(error)) => {
                    self.fatal_error = Some(error.clone());
                    Err(error)
                }
                None => Ok(WaylandClipboardSnapshot::without_text(
                    self.last_sequence,
                    observed_at_ms,
                )),
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl WaylandWatchReceiver {
        /// 建立 data-control 监听线程
        ///
        /// @return 可非阻塞轮询的监听接收端
        /// @throws PortError 当前会话无法建立 data-control watcher 时返回
        fn start() -> Result<Self, PortError> {
            let mut watcher = Watcher::new(WatchClipboardType::Regular, Seat::Unspecified)
                .map_err(|_| monitor_unavailable())?;
            let cancel = watcher.cancel_handle();
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let mut sequence = 0_u64;
                loop {
                    match watcher.next_event() {
                        Ok(Some(ClipboardEvent::Cleared { .. })) => {
                            sequence = sequence.wrapping_add(1);
                            if sender
                                .send(WaylandWatchEvent::Snapshot(
                                    WaylandClipboardSnapshot::without_text(sequence, now_ms()),
                                ))
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(Some(ClipboardEvent::Changed {
                            mime_types,
                            mut offer,
                            ..
                        })) => {
                            sequence = sequence.wrapping_add(1);
                            // 超限错误透传给上层，其余不可读取或不支持的内容以空快照推进令牌
                            let event = match read_watch_snapshot(&mut offer, &mime_types, sequence)
                            {
                                Ok(snapshot) => WaylandWatchEvent::Snapshot(snapshot),
                                Err(error)
                                    if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE =>
                                {
                                    WaylandWatchEvent::SizeLimitExceeded { sequence, error }
                                }
                                Err(_) => WaylandWatchEvent::Snapshot(
                                    WaylandClipboardSnapshot::without_text(sequence, now_ms()),
                                ),
                            };
                            if sender.send(event).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            let _ = sender.send(WaylandWatchEvent::Fatal(monitor_unavailable()));
                            break;
                        }
                    }
                }
            });
            Ok(Self {
                receiver,
                cancel,
                state: WaylandWatchState::default(),
            })
        }

        /// 读取最新事件；无事件时返回同一变化令牌的空快照供上层去重
        ///
        /// @return 最新 Wayland 剪切板快照
        /// @throws PortError 监听线程失败时返回稳定错误
        fn next_snapshot(&mut self) -> Result<WaylandClipboardSnapshot, PortError> {
            let event = match self.receiver.try_recv() {
                Ok(event) => Some(event),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(WaylandWatchEvent::Fatal(monitor_unavailable()))
                }
            };
            self.state.apply_event(event, now_ms())
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for WaylandWatchReceiver {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }

    /// 从单个 data-control offer 读取内容与敏感标记
    ///
    /// 所有读取都绑定同一个 offer，协议层保证内容与 `x-kde-passwordManagerHint` 不会来自
    /// 不相关的选择代次；提示读取或解析失败时保持敏感排除
    ///
    /// @param offer 当前 selection 事件持有的数据 offer
    /// @param mime_types 该 offer 声明的 MIME 类型
    /// @param sequence 当前选择事件的单调序号
    /// @return 与该 offer 一致的剪切板快照
    /// @throws PortError 没有可支持内容或读取超大对象时返回
    #[cfg(target_os = "linux")]
    fn read_watch_snapshot(
        offer: &mut Offer<'_>,
        mime_types: &[String],
        sequence: u64,
    ) -> Result<WaylandClipboardSnapshot, PortError> {
        const TEXT_MIMES: [&str; 4] = [
            "text/plain;charset=utf-8",
            "text/plain;charset=UTF-8",
            "UTF8_STRING",
            "text/plain",
        ];
        let mut values = Vec::new();
        for candidate in TEXT_MIMES {
            let Some(mime_type) = offered_mime(mime_types, |mime| mime == candidate) else {
                continue;
            };
            match read_offer_bytes(offer, mime_type) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) if !text.is_empty() => {
                        values.push(ClipboardRepresentation::PlainText(text));
                        break;
                    }
                    _ => {}
                },
                Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => {
                    return Err(error)
                }
                Err(_) => {}
            }
        }
        if let Some(mime_type) =
            offered_mime(mime_types, |mime| mime.eq_ignore_ascii_case("text/html"))
        {
            match read_offer_bytes(offer, mime_type) {
                Ok(bytes) => {
                    if let Ok(html) = String::from_utf8(bytes) {
                        if !html.is_empty() {
                            values.push(ClipboardRepresentation::Html(html));
                        }
                    }
                }
                Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => {
                    return Err(error)
                }
                Err(_) => {}
            }
        }
        for (candidate, mime_type) in [
            ("text/rtf", "text/rtf"),
            ("application/rtf", "application/rtf"),
            ("image/png", "image/png"),
            ("image/tiff", "image/tiff"),
        ] {
            let Some(offered) =
                offered_mime(mime_types, |mime| mime.eq_ignore_ascii_case(candidate))
            else {
                continue;
            };
            let data = match read_offer_bytes(offer, offered) {
                Ok(data) => data,
                Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => {
                    return Err(error)
                }
                Err(_) => continue,
            };
            if data.is_empty() {
                continue;
            }
            if mime_type.starts_with("image/") {
                values.push(ClipboardRepresentation::Image {
                    mime_type: mime_type.to_owned(),
                    data,
                });
            } else {
                values.push(ClipboardRepresentation::RichText {
                    mime_type: mime_type.to_owned(),
                    data,
                });
            }
        }
        if let Some(mime_type) = offered_mime(mime_types, |mime| {
            mime.eq_ignore_ascii_case("text/uri-list")
        }) {
            match read_offer_bytes(offer, mime_type) {
                Ok(bytes) => {
                    if let Ok(uri_list) = String::from_utf8(bytes) {
                        values.extend(parse_uri_list(&uri_list));
                    }
                }
                Err(error) if error.code == crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE => {
                    return Err(error)
                }
                Err(_) => {}
            }
        }
        if values.is_empty() {
            return Err(PortError::new(
                "clipboard_read_failed",
                "当前 Wayland 剪切板没有可支持的表示",
            ));
        }
        let sensitive = offered_mime(mime_types, |mime| {
            mime.eq_ignore_ascii_case("x-kde-passwordManagerHint")
        })
        .map_or(clipboard_domain::SensitiveState::Normal, |hint_type| {
            read_offer_bytes(offer, hint_type).map_or(
                clipboard_domain::SensitiveState::Excluded,
                |bytes| {
                    String::from_utf8(bytes)
                        .map_or(clipboard_domain::SensitiveState::Excluded, |hint| {
                            crate::native_command::sensitive_state_from_hint(&hint)
                        })
                },
            )
        });
        Ok(WaylandClipboardSnapshot::with_representations(
            sequence,
            ClipboardRepresentations::new(values),
            now_ms(),
            sensitive,
        ))
    }

    /// 查找当前 offer 声明的指定 MIME
    ///
    /// @param mime_types offer 声明的 MIME 类型
    /// @param predicate MIME 匹配条件
    /// @return 声明的原始 MIME 类型
    #[cfg(target_os = "linux")]
    fn offered_mime<F>(mime_types: &[String], predicate: F) -> Option<&str>
    where
        F: Fn(&str) -> bool,
    {
        mime_types
            .iter()
            .find(|mime_type| predicate(mime_type.as_str()))
            .map(String::as_str)
    }

    /// 从 data-control offer 有界读取一个 MIME 对象
    ///
    /// @param offer 当前 selection offer
    /// @param mime_type 要读取的 MIME 类型
    /// @return 不超过单项大小上限的原始字节
    /// @throws PortError 协议读取失败或对象超过大小上限时返回
    #[cfg(target_os = "linux")]
    fn read_offer_bytes(offer: &mut Offer<'_>, mime_type: &str) -> Result<Vec<u8>, PortError> {
        let reader = offer.receive(mime_type).map_err(|_| {
            PortError::new(
                "clipboard_read_failed",
                "Wayland data-control 无法读取请求的 MIME",
            )
        })?;
        let mut bytes = Vec::new();
        reader
            .take((crate::MAX_CLIPBOARD_OBJECT_BYTES as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| {
                PortError::new("clipboard_read_failed", "Wayland data-control 读取失败")
            })?;
        if bytes.len() > crate::MAX_CLIPBOARD_OBJECT_BYTES {
            return Err(PortError::new(
                crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                "Wayland 剪切板对象超过大小上限",
            ));
        }
        Ok(bytes)
    }

    /// 构造稳定的 Wayland 监听不可用错误
    ///
    /// @return 不包含 compositor 原始文本的端口错误
    #[cfg(target_os = "linux")]
    fn monitor_unavailable() -> PortError {
        PortError::new(
            "clipboard_change_monitor_unavailable",
            "Wayland data-control 剪切板变化监听不可用",
        )
    }

    /// 通过 data-control 一次发布全部可用 MIME 表示
    ///
    /// 纯文本使用 `MimeType::Text` 让目标应用可读取常见文本别名，其余表示保持原始 MIME
    ///
    /// @param representations 要写回的表示集合
    /// @return 发布成功时返回 `Ok(())`
    /// @throws wl_clipboard_rs::copy::Error Wayland 连接、协议或写回失败时返回
    #[cfg(target_os = "linux")]
    fn write_native_representations(
        representations: &ClipboardRepresentations,
    ) -> Result<(), wl_clipboard_rs::copy::Error> {
        let mut sources = Vec::new();
        let mut text_source_added = false;
        for (target, data) in crate::native_command::clipboard_payloads(representations) {
            if target.eq_ignore_ascii_case("UTF8_STRING")
                || target.eq_ignore_ascii_case("text/plain")
                || target.eq_ignore_ascii_case("text/plain;charset=utf-8")
            {
                if !text_source_added {
                    sources.push(MimeSource {
                        source: Source::Bytes(data.into()),
                        mime_type: MimeType::Text,
                    });
                    text_source_added = true;
                }
                continue;
            }
            sources.push(MimeSource {
                source: Source::Bytes(data.into()),
                mime_type: MimeType::Specific(target),
            });
        }
        Options::new().copy_multi(sources)
    }

    /// 尝试读取指定 MIME 类型的 UTF-8 表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param mime_type 要读取的 MIME 类型
    #[cfg(not(target_os = "linux"))]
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
    #[cfg(not(target_os = "linux"))]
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

    /// 尝试读取 Wayland `text/uri-list` 并追加文件和普通 URI 表示
    ///
    /// @param values 表示集合
    #[cfg(not(target_os = "linux"))]
    fn append_uri_list_representation(values: &mut Vec<ClipboardRepresentation>) {
        let Ok(value) = capture("wl-paste", &["--no-newline", "--type", "text/uri-list"]) else {
            return;
        };
        values.extend(parse_uri_list(&value));
    }

    /// 判断当前剪切板是否声明了除纯文本外的支持表示
    ///
    /// @return 声明并实际可读到丰富表示时返回 `true`
    #[cfg(not(target_os = "linux"))]
    fn has_other_wayland_representation() -> bool {
        ["text/html", "text/rtf", "image/png", "text/uri-list"]
            .iter()
            .any(|mime_type| {
                capture_bytes("wl-paste", &["--no-newline", "--type", mime_type])
                    .is_ok_and(|value| !value.is_empty())
            })
    }

    /// 计算所有表示的变化令牌
    ///
    /// @param representations 剪切板表示集合
    /// @return 稳定的非零变化令牌
    #[cfg(not(target_os = "linux"))]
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
        crate::native_command::write_plain_fallback(representations, |text| {
            clipboard.write_text(text)
        })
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

    /// Wayland GlobalShortcuts host app 注册不可用时的脱敏诊断码
    pub const PORTAL_DIAGNOSTIC_HOST_APP_REGISTRATION: &str =
        "hotkey_unavailable: wayland_host_app_registration_unavailable";
    /// Wayland GlobalShortcuts portal 不可用时的脱敏诊断码
    pub const PORTAL_DIAGNOSTIC_PORTAL_UNAVAILABLE: &str =
        "hotkey_unavailable: wayland_portal_unavailable";
    /// Wayland GlobalShortcuts 会话创建失败时的脱敏诊断码
    pub const PORTAL_DIAGNOSTIC_SESSION_FAILED: &str =
        "hotkey_unavailable: wayland_portal_session_failed";
    /// Wayland GlobalShortcuts 事件流不可用时的脱敏诊断码
    pub const PORTAL_DIAGNOSTIC_EVENT_STREAM_UNAVAILABLE: &str =
        "hotkey_unavailable: wayland_portal_event_stream_unavailable";
    /// Wayland GlobalShortcuts 事件流结束时的脱敏诊断码
    pub const PORTAL_DIAGNOSTIC_EVENT_STREAM_ENDED: &str =
        "hotkey_unavailable: wayland_portal_event_stream_ended";

    /// 返回指定界面语言下的 GlobalShortcuts 快捷键默认描述
    ///
    /// UI 层的规范来源是 `StringKey::OpenHistoryShortcutDescription`；本函数仅在未显式调用
    /// `with_description` 时作为默认回退使用
    ///
    /// @param locale 目标界面语言
    /// @return 不硬编码单一语言的默认快捷键描述
    pub fn portal_shortcut_description(locale: crate::settings::Locale) -> &'static str {
        match locale {
            crate::settings::Locale::ZhCn => "打开流光剪历史",
            crate::settings::Locale::EnUs => "Open Luma Clip history",
        }
    }

    /// 规范化 portal 快捷键描述，空输入回退到英文默认值
    ///
    /// @param description 调用方提供的本地化快捷键描述
    /// @return 非空的快捷键描述文本
    pub fn normalize_portal_shortcut_description(description: &str) -> String {
        let trimmed = description.trim();
        if trimmed.is_empty() {
            portal_shortcut_description(crate::settings::Locale::EnUs).to_owned()
        } else {
            trimmed.to_owned()
        }
    }

    /// 通过 XDG GlobalShortcuts portal 注册 Wayland 快捷键
    ///
    /// 该端口保留 portal 会话和 Activated 事件流，并将按下事件压入宿主轮询队列
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    pub struct WaylandPortalGlobalHotkey {
        registered: bool,
        shortcut_description: String,
    }

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    impl Default for WaylandPortalGlobalHotkey {
        fn default() -> Self {
            Self::with_locale(crate::settings::Locale::EnUs)
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    impl WaylandPortalGlobalHotkey {
        /// 使用指定界面语言的默认快捷键描述构造 Wayland portal 适配器
        pub fn with_locale(locale: crate::settings::Locale) -> Self {
            Self::with_description(portal_shortcut_description(locale))
        }

        /// 使用调用方提供的本地化快捷键描述构造 Wayland portal 适配器
        pub fn with_description(description: impl AsRef<str>) -> Self {
            Self {
                registered: false,
                shortcut_description: normalize_portal_shortcut_description(description.as_ref()),
            }
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    impl GlobalHotkeyPort for WaylandPortalGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if self.registered {
                return Ok(());
            }
            let trigger = normalize_portal_shortcut(shortcut)?;
            let description = self.shortcut_description.clone();
            let (sender, receiver) = sync_channel(1);
            thread::Builder::new()
                .name("lumaclip-wayland-portal".into())
                .spawn(move || {
                    // portal 使用 ashpd 的 async-io 运行时，与 gpui 在 Linux 上的 oo7/ashpd 特性保持一致
                    async_io::block_on(portal_event_loop(trigger, description, sender));
                })
                .map_err(|_| {
                    PortError::new(
                        "hotkey_unavailable",
                        "无法启动 Wayland GlobalShortcuts 服务",
                    )
                })?;
            match receiver.recv_timeout(Duration::from_secs(10)) {
                Ok(Ok(())) => {
                    self.registered = true;
                    Ok(())
                }
                Ok(Err(reason)) => Err(PortError::new("hotkey_unavailable", reason)),
                Err(_) => Err(PortError::new(
                    "hotkey_unavailable",
                    "Wayland GlobalShortcuts portal 注册超时",
                )),
            }
        }

        /// 拒绝在线更换 portal 快捷键
        ///
        /// 当前实现把首个快捷键绑定到常驻事件流线程，无法在不终止会话的情况下替换组合，
        /// 因此明确报告不支持，避免界面把未生效的组合显示为已注册
        ///
        /// @return 没有已注册快捷键时返回 `Ok(())`
        /// @throws PortError 已有注册快捷键时返回不支持在线更换
        fn unregister(&mut self) -> Result<(), PortError> {
            if !self.registered {
                return Ok(());
            }
            Err(PortError::new(
                "hotkey_unavailable",
                "Wayland GlobalShortcuts 会话不支持在线更换快捷键，请重启应用后重新绑定",
            ))
        }
    }

    /// 建立 portal 会话并消费 Activated 信号
    ///
    /// @param trigger XDG 规范快捷键
    /// @param shortcut_description 本地化快捷键描述
    /// @param ready 注册结果发送端
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    async fn portal_event_loop(
        trigger: String,
        shortcut_description: String,
        ready: SyncSender<Result<(), String>>,
    ) {
        if let Ok(app_id) = PORTAL_APP_ID.parse::<ashpd::AppID>() {
            if ashpd::register_host_app(app_id).await.is_err() {
                eprintln!("{PORTAL_DIAGNOSTIC_HOST_APP_REGISTRATION}");
            }
        }
        let portal = match GlobalShortcuts::new().await {
            Ok(portal) => portal,
            Err(_) => {
                eprintln!("{PORTAL_DIAGNOSTIC_PORTAL_UNAVAILABLE}");
                let _ = ready.send(Err("GlobalShortcuts portal 不可用".into()));
                return;
            }
        };
        let session = match portal.create_session(CreateSessionOptions::default()).await {
            Ok(session) => session,
            Err(_) => {
                eprintln!("{PORTAL_DIAGNOSTIC_SESSION_FAILED}");
                let _ = ready.send(Err("无法创建 GlobalShortcuts 会话".into()));
                return;
            }
        };
        let request = match portal
            .bind_shortcuts(
                &session,
                &[
                    NewShortcut::new(PORTAL_SHORTCUT_ID, shortcut_description.as_str())
                        .preferred_trigger(Some(trigger.as_str())),
                ],
                None,
                BindShortcutsOptions::default(),
            )
            .await
        {
            Ok(request) => request,
            Err(_) => {
                let _ = ready.send(Err("无法绑定 GlobalShortcuts 快捷键".into()));
                return;
            }
        };
        let bound = match request.response() {
            Ok(bound) => bound,
            Err(_) => {
                let _ = ready.send(Err("GlobalShortcuts 快捷键绑定被拒绝".into()));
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
                Err(_) => {
                    PORTAL_EVENT_STREAM_FAILURES.fetch_add(1, Ordering::AcqRel);
                    eprintln!("{PORTAL_DIAGNOSTIC_EVENT_STREAM_UNAVAILABLE}");
                    async_io::Timer::after(Duration::from_secs(1)).await;
                    continue;
                }
            };
            while let Some(event) = activated.next().await {
                if event.shortcut_id() == PORTAL_SHORTCUT_ID {
                    PORTAL_PRESSED_EVENTS.fetch_add(1, Ordering::AcqRel);
                }
            }
            PORTAL_EVENT_STREAM_FAILURES.fetch_add(1, Ordering::AcqRel);
            eprintln!("{PORTAL_DIAGNOSTIC_EVENT_STREAM_ENDED}");
            async_io::Timer::after(Duration::from_millis(250)).await;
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
    use crate::fakes::{
        FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeHistory,
    };
    use crate::StaticCapabilities;
    use std::collections::VecDeque;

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
                reason: CapabilityUnavailableReason::WaylandDataControlProtocolUnavailable,
            })
            .with_global_shortcuts_portal(CapabilityStatus::Available);

        let capabilities = WaylandCapabilities::probe(&probe);

        assert_eq!(capabilities.compositor, WaylandCompositor::Kde);
        assert_eq!(capabilities.tier, WaylandCapabilityTier::TierC);
        assert_eq!(
            capabilities.data_control,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandDataControlProtocolUnavailable,
            }
        );
        assert_eq!(capabilities.manual_copy, CapabilityStatus::Available);
        assert!(capabilities.manual_copy_reason().contains("手动复制"));
        assert_eq!(
            capabilities.platform_capabilities().clipboard,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandDataControlProtocolUnavailable,
            }
        );
    }

    /// Hyprland 缺少 GlobalShortcuts 时必须降级 Tier，同时保留 data-control 剪切板能力
    #[test]
    fn hyprland_without_portal_keeps_clipboard_but_degrades_hotkey() {
        let probe = FakeWaylandProbe::hyprland()
            .with_data_control(CapabilityStatus::Available)
            .with_global_shortcuts_portal(CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandGlobalShortcutsUnavailable,
            });

        let capabilities = WaylandCapabilities::probe(&probe);

        assert_eq!(capabilities.compositor, WaylandCompositor::Hyprland);
        assert_eq!(capabilities.tier, WaylandCapabilityTier::TierC);
        assert_eq!(capabilities.data_control, CapabilityStatus::Available);
        assert_eq!(
            capabilities.global_shortcuts_portal,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandGlobalShortcutsUnavailable,
            }
        );
        assert_eq!(
            capabilities.platform_capabilities().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandGlobalShortcutsUnavailable,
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

    /// KDE 密码管理器 Wayland 提示应映射为排除敏感状态
    #[test]
    fn wayland_password_manager_hint_is_sensitive() {
        assert_eq!(
            crate::native_command::sensitive_state_from_hint("password"),
            SensitiveState::Excluded
        );
        assert_eq!(
            crate::native_command::sensitive_state_from_hint("normal"),
            SensitiveState::Normal
        );
    }

    /// 空剪贴板只表示当前没有内容，不能把 data-control 能力永久标成不可用
    #[test]
    fn empty_clipboard_probe_keeps_data_control_available_and_allows_capture() {
        let capabilities = WaylandCapabilities::from_environment_with(
            WaylandEnvironment::gnome(),
            |program| matches!(program, "wl-paste" | "wl-copy"),
            || WaylandDataControlProbe::ClipboardEmpty,
        );

        assert_eq!(capabilities.data_control, CapabilityStatus::Available);
        assert_eq!(capabilities.tier, WaylandCapabilityTier::TierC);
        assert!(!capabilities.is_manual_copy_only());

        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            StaticCapabilities::new(capabilities.platform_capabilities()),
        );
        assert!(matches!(
            service
                .capture(ClipboardObservation::new("空剪贴板之后的新内容", None, 10))
                .as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
    }

    /// 工具缺失和协议缺失应报告不可用，且不应执行协议探测
    #[test]
    fn missing_wayland_tools_and_protocol_are_unavailable() {
        let missing_tools = WaylandCapabilities::from_environment_with(
            WaylandEnvironment::kde(),
            |program| program == "wl-paste",
            || panic!("缺少 wl-copy 时不应尝试探测 data-control"),
        );
        assert_eq!(
            missing_tools.data_control,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandWlClipboardUnavailable,
            }
        );
        assert!(missing_tools.is_manual_copy_only());

        let missing_protocol = WaylandCapabilities::from_environment_with(
            WaylandEnvironment::hyprland(),
            |program| matches!(program, "wl-paste" | "wl-copy"),
            || WaylandDataControlProbe::ProtocolUnavailable,
        );
        assert_eq!(
            missing_protocol.data_control,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandDataControlProtocolUnavailable,
            }
        );
    }

    /// 非 Wayland 会话即使存在命令也必须报告会话原因
    #[test]
    fn non_wayland_environment_reports_session_reason_without_probe() {
        let capabilities = WaylandCapabilities::from_environment_with(
            WaylandEnvironment::default(),
            |_| true,
            || panic!("非 Wayland 会话不应尝试探测 data-control"),
        );
        assert_eq!(
            capabilities.data_control,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WaylandNotWaylandSession,
            }
        );
        assert_eq!(capabilities.compositor, WaylandCompositor::Unknown);
    }

    /// portal 诊断码必须脱敏且快捷键描述支持双语资源
    #[test]
    fn portal_diagnostics_are_redacted_and_description_is_localizable() {
        for code in [
            native::PORTAL_DIAGNOSTIC_HOST_APP_REGISTRATION,
            native::PORTAL_DIAGNOSTIC_PORTAL_UNAVAILABLE,
            native::PORTAL_DIAGNOSTIC_SESSION_FAILED,
            native::PORTAL_DIAGNOSTIC_EVENT_STREAM_UNAVAILABLE,
            native::PORTAL_DIAGNOSTIC_EVENT_STREAM_ENDED,
        ] {
            assert!(code.starts_with("hotkey_unavailable: wayland_"));
            assert!(!code.contains('/'));
            assert!(!code.contains('{'));
            assert!(code.is_ascii());
        }
        assert_eq!(
            native::portal_shortcut_description(crate::settings::Locale::EnUs),
            "Open Luma Clip history"
        );
        assert_eq!(
            native::portal_shortcut_description(crate::settings::Locale::ZhCn),
            "打开流光剪历史"
        );
        assert_eq!(
            native::normalize_portal_shortcut_description("   "),
            "Open Luma Clip history"
        );
        assert_eq!(
            native::normalize_portal_shortcut_description("Open Clipboard"),
            "Open Clipboard"
        );
    }

    /// 瞬时探测失败后重新探测成功时，恢复后的新内容应能正常采集
    #[test]
    fn transient_probe_failure_recovers_and_captures_new_content() {
        let mut outcomes = [
            WaylandDataControlProbe::ConnectionFailed,
            WaylandDataControlProbe::ClipboardEmpty,
            WaylandDataControlProbe::ContentAvailable,
        ]
        .into_iter();
        let recovered = WaylandCapabilities::from_environment_with(
            WaylandEnvironment::kde(),
            |program| matches!(program, "wl-paste" | "wl-copy"),
            || outcomes.next().expect("每次探测应消费一个结果"),
        );
        assert_eq!(recovered.data_control, CapabilityStatus::Available);
        assert_eq!(
            outcomes.next(),
            Some(WaylandDataControlProbe::ContentAvailable),
            "第一次瞬时失败应在同一次能力探测中重试并恢复"
        );

        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            StaticCapabilities::new(recovered.platform_capabilities()),
        );
        assert!(matches!(
            service
                .capture(ClipboardObservation::new("恢复后的新内容", None, 20))
                .as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
    }

    /// 持续存在的连接失败应有限次重试后报告不可用，不伪造能力可用
    #[test]
    fn persistent_probe_failure_reports_unavailable_after_bounded_retries() {
        let mut attempts = 0;
        let capabilities = WaylandCapabilities::from_environment_with(
            WaylandEnvironment::kde(),
            |program| matches!(program, "wl-paste" | "wl-copy"),
            || {
                attempts += 1;
                WaylandDataControlProbe::ConnectionFailed
            },
        );

        assert!(matches!(
            capabilities.data_control,
            CapabilityStatus::Unavailable { .. }
        ));
        assert_eq!(attempts, 3);
        assert!(capabilities.is_manual_copy_only());
    }

    /// 采集循环遇到一次空剪贴板错误或空快照后不得卡死，恢复后仍可采集
    #[test]
    fn wayland_capture_recovers_after_empty_or_transient_read_failure() {
        /// 按序列返回预设结果的假 Wayland 剪切板 API
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        struct SequencedWaylandClipboard {
            results: VecDeque<Result<WaylandClipboardSnapshot, PortError>>,
        }

        impl WaylandClipboardApi for SequencedWaylandClipboard {
            fn next_change(&mut self) -> Result<WaylandClipboardSnapshot, PortError> {
                self.results
                    .pop_front()
                    .unwrap_or_else(|| Err(PortError::new("clipboard_read_failed", "没有更多结果")))
            }

            fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                Ok(())
            }
        }

        let api = SequencedWaylandClipboard {
            results: VecDeque::from([
                Err(PortError::new("clipboard_read_failed", "当前剪贴板为空")),
                Ok(WaylandClipboardSnapshot::without_text(1, 100)),
                Ok(WaylandClipboardSnapshot::text(2, "恢复后的内容", 101)),
            ]),
        };
        let mut capture = WaylandTextCapture::new(api);

        let transient = capture.next_observation();
        assert!(transient.is_err());
        assert_eq!(capture.next_observation().unwrap(), None);
        let observation = capture
            .next_observation()
            .unwrap()
            .expect("恢复后的新内容应被采集");
        assert_eq!(observation.plain_text(), "恢复后的内容");
    }

    /// 相同正文再次复制时，新的 selection 序号仍必须产生更新观察
    #[test]
    fn wayland_capture_accepts_same_content_with_new_selection_sequence() {
        /// 按序列返回预设结果的假 Wayland 剪切板 API
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        struct SequencedWaylandClipboard {
            results: VecDeque<Result<WaylandClipboardSnapshot, PortError>>,
        }

        impl WaylandClipboardApi for SequencedWaylandClipboard {
            fn next_change(&mut self) -> Result<WaylandClipboardSnapshot, PortError> {
                self.results
                    .pop_front()
                    .unwrap_or_else(|| Err(PortError::new("clipboard_read_failed", "没有更多结果")))
            }

            fn write_text(&mut self, _text: &str) -> Result<(), PortError> {
                Ok(())
            }
        }

        let api = SequencedWaylandClipboard {
            results: VecDeque::from([
                Ok(WaylandClipboardSnapshot::text(31, "相同内容", 100)),
                Ok(WaylandClipboardSnapshot::text(32, "相同内容", 200)),
                Ok(WaylandClipboardSnapshot::text(32, "相同内容", 201)),
            ]),
        };
        let mut capture = WaylandTextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardUpdated(record)] if record.created_at_ms == 200
        ));
        assert!(capture.poll(&mut service).unwrap().is_empty());
    }

    /// 超限错误应作为非致命错误返回，且后续快照仍可继续处理
    #[test]
    fn wayland_watch_size_limit_error_is_non_fatal_and_continues() {
        let mut state = native::WaylandWatchState::default();

        let first = state
            .apply_event(
                Some(native::WaylandWatchEvent::Snapshot(
                    WaylandClipboardSnapshot::text(1, "first", 100),
                )),
                100,
            )
            .expect("首个快照应成功");
        assert_eq!(first.plain_text.as_deref(), Some("first"));

        let error = state
            .apply_event(
                Some(native::WaylandWatchEvent::SizeLimitExceeded {
                    sequence: 2,
                    error: PortError::new(
                        crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                        "Wayland 剪切板对象超过大小上限",
                    ),
                }),
                200,
            )
            .expect_err("超限应作为错误返回");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);

        let idle = state
            .apply_event(None, 250)
            .expect("超限后的空轮询不应锁死监听");
        assert_eq!(idle.sequence, 2);
        assert!(idle.plain_text.is_none());

        let recovered = state
            .apply_event(
                Some(native::WaylandWatchEvent::Snapshot(
                    WaylandClipboardSnapshot::text(3, "恢复后的内容", 300),
                )),
                300,
            )
            .expect("超限后的后续快照应继续处理");
        assert_eq!(recovered.sequence, 3);
        assert_eq!(recovered.plain_text.as_deref(), Some("恢复后的内容"));
    }

    /// 致命监听错误应保持锁死，不能因后续事件伪装恢复
    #[test]
    fn wayland_watch_fatal_error_stays_fatal() {
        let mut state = native::WaylandWatchState::default();
        let fatal = state
            .apply_event(
                Some(native::WaylandWatchEvent::Fatal(PortError::new(
                    "clipboard_change_monitor_unavailable",
                    "Wayland data-control 剪切板变化监听不可用",
                ))),
                100,
            )
            .expect_err("监听器致命错误应返回");
        assert_eq!(fatal.code, "clipboard_change_monitor_unavailable");

        let still_fatal = state
            .apply_event(
                Some(native::WaylandWatchEvent::Snapshot(
                    WaylandClipboardSnapshot::text(1, "不应恢复", 200),
                )),
                200,
            )
            .expect_err("致命错误后应持续失败");
        assert_eq!(still_fatal.code, "clipboard_change_monitor_unavailable");
    }

    /// 普通不可读内容降级为空快照后仍应继续监听后续变化
    #[test]
    fn wayland_watch_empty_snapshot_keeps_listening() {
        let mut state = native::WaylandWatchState::default();
        let empty = state
            .apply_event(
                Some(native::WaylandWatchEvent::Snapshot(
                    WaylandClipboardSnapshot::without_text(1, 100),
                )),
                100,
            )
            .expect("空快照应作为正常降级结果");
        assert_eq!(empty.sequence, 1);
        assert!(empty.plain_text.is_none());

        let next = state
            .apply_event(
                Some(native::WaylandWatchEvent::Snapshot(
                    WaylandClipboardSnapshot::text(2, "后续内容", 200),
                )),
                200,
            )
            .expect("空快照后的新内容应继续处理");
        assert_eq!(next.sequence, 2);
        assert_eq!(next.plain_text.as_deref(), Some("后续内容"));
    }
}

#![forbid(unsafe_code)]

mod ui;

pub mod async_host;
pub mod resident_support;

pub use async_host::{
    AppliedSearchProjection, AsyncResidentHost, LibraryPreviewProjection,
    PendingSelectionProjection, SelectionStageProjection, ShellProjection,
};

#[cfg(feature = "native-gpui")]
mod native;

#[cfg(feature = "native-gpui")]
pub use native::{
    run_native, run_native_runtime, run_native_runtime_with_benchmark, LibraryRoot,
    NativeBenchmarkConfig, NativeBenchmarkConfigError, QuickPickerRoot, ResidentRoot, SettingsRoot,
    UiSurface,
};

#[cfg(feature = "native-tray")]
mod tray;

#[cfg(feature = "native-tray")]
pub use tray::{NativeTray, NativeTrayError};

pub use ui::{
    localized_unavailable_reason, update_error_code_key, ColorScheme, FocusTarget, KeyInput,
    LibraryActionTarget, LibraryRowMetrics, LibraryState, Locale, Localizer, MotionPolicy,
    PickerAction, PointerInput, QuickPickerState, SemanticNode, StringKey, ThemeMode, UiState,
    VisualTokens,
};

use clipboard_domain::{ClipKind, PasteMode, PinnedFilter, SearchQuery, UiCommand, UiEvent};
use lumaclip_application::settings::{Locale as SettingsLocale, ThemeMode as SettingsThemeMode};
use lumaclip_application::update::{UpdatePort, UpdateService, UpdateState};
use lumaclip_application::CapabilitiesPort;
use lumaclip_application::{
    ApplicationService, CapabilityStatus, CaptureSequence, ClipboardObservation,
    ClipboardObservationPoll, ClipboardObservationPort, ClipboardRepresentations,
    ForegroundRestoreDriver, GlobalHotkeyPort, PendingForegroundRestoreDrive,
    PendingForegroundRestoreOutcome, PlatformCapabilities, PortError, PreparedCapture,
    ThumbnailArtifact, ThumbnailCache,
};
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
#[cfg(target_os = "macos")]
use std::sync::RwLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 未配置持久化快捷键时使用的默认全局快捷键
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const DEFAULT_GLOBAL_HOTKEY: &str = "CmdOrCtrl+Shift+V";

/// 常驻运行时自动执行历史保留维护的间隔
const RETENTION_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);

/// 存在待恢复缩略图时常驻运行时的空闲推进间隔
const THUMBNAIL_RECOVERY_INTERVAL: Duration = Duration::from_millis(20);

/// 阻塞式运行循环在挂起原前台恢复期间驱动主循环与轮询的最长等待间隔
const FOREGROUND_RESTORE_DRIVE_INTERVAL: Duration = Duration::from_millis(20);

/// 宿主主线程存在平台请求服务时的最长空闲等待间隔
///
/// 主线程服务只处理已经到达的 owned 请求，不进行阻塞轮询；该间隔确保
/// 阻塞式事件循环也能及时响应平台主线程请求
const MAIN_THREAD_TICK_INTERVAL: Duration = Duration::from_millis(20);

/// 单次主线程 tick 最多消费的常驻事件数量
const MAX_DISPATCH_PENDING_EVENTS_PER_TICK: usize = 64;

/// 单次主线程 tick 最多消费的常驻事件正文载荷字节数
const MAX_DISPATCH_PENDING_BYTES_PER_TICK: usize = 4 * 1024 * 1024;

/// macOS 平台能力缓存的默认后台刷新间隔
///
/// 该间隔只限制后台探测频率，快照读取始终直接返回内存缓存
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[cfg(target_os = "macos")]
const MAC_CAPABILITIES_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// 构造指定过滤条件的检索命令
///
/// @param text 检索文本
/// @param offset 分页偏移
/// @param limit 单页上限
/// @param kind 可选内容类型筛选
/// @param pinned_filter 固定状态筛选
/// @return 检索命令
fn search_command_with_filters(
    text: impl Into<String>,
    offset: u32,
    limit: u32,
    kind: Option<ClipKind>,
    pinned_filter: PinnedFilter,
) -> UiCommand {
    UiCommand::Search(SearchQuery {
        text: text.into(),
        offset,
        limit,
        kind,
        pinned_filter,
    })
}

/// 构造包含固定条目的默认检索命令
///
/// 快速选择器与默认刷新路径共用该构造，保持类型与固定状态不过滤
///
/// @param text 检索文本
/// @param offset 分页偏移
/// @param limit 单页上限
/// @return 检索命令
fn search_command(text: impl Into<String>, offset: u32, limit: u32) -> UiCommand {
    search_command_with_filters(text, offset, limit, None, PinnedFilter::All)
}

/// 将界面主题模式转换为应用设置主题模式
///
/// @param mode 界面层主题模式
/// @return 设置持久化层主题模式
fn settings_theme_mode(mode: ThemeMode) -> SettingsThemeMode {
    match mode {
        ThemeMode::System => SettingsThemeMode::System,
        ThemeMode::Light => SettingsThemeMode::Light,
        ThemeMode::Dark => SettingsThemeMode::Dark,
    }
}

/// 将应用设置主题模式转换为界面主题模式
///
/// @param mode 设置持久化层主题模式
/// @return 界面层主题模式
fn ui_theme_mode(mode: SettingsThemeMode) -> ThemeMode {
    match mode {
        SettingsThemeMode::System => ThemeMode::System,
        SettingsThemeMode::Light => ThemeMode::Light,
        SettingsThemeMode::Dark => ThemeMode::Dark,
    }
}

/// 将界面语言转换为应用设置语言
///
/// @param locale 界面层语言
/// @return 设置持久化层语言
fn settings_locale(locale: Locale) -> SettingsLocale {
    match locale {
        Locale::ZhCn => SettingsLocale::ZhCn,
        Locale::EnUs => SettingsLocale::EnUs,
    }
}

/// 将应用设置语言转换为界面语言
///
/// @param locale 设置持久化层语言
/// @return 界面层语言
fn ui_locale(locale: SettingsLocale) -> Locale {
    match locale {
        SettingsLocale::ZhCn => Locale::ZhCn,
        SettingsLocale::EnUs => Locale::EnUs,
    }
}

/// 设置页可键盘激活的动作
///
/// 键盘激活与界面渲染共用该定义，插入或调整动作只需改这一处
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsAction {
    /// 切换自动粘贴
    AutoPaste,
    /// 暂停或恢复采集
    PauseCapture,
    /// 切换减少动效
    ReducedMotion,
    /// 使用系统主题
    ThemeSystem,
    /// 使用浅色主题
    ThemeLight,
    /// 使用深色主题
    ThemeDark,
    /// 切换到简体中文
    LocaleZhCn,
    /// 切换到英语
    LocaleEnUs,
    /// 开始录入新的全局快捷键
    Hotkey,
    /// 切换启动时自动检查在线更新
    AutoCheckUpdates,
    /// 手动检查在线更新
    CheckForUpdates,
}

/// 设置页动作的展示与键盘遍历顺序
pub const SETTINGS_ACTIONS: [SettingsAction; 11] = [
    SettingsAction::AutoPaste,
    SettingsAction::PauseCapture,
    SettingsAction::ReducedMotion,
    SettingsAction::ThemeSystem,
    SettingsAction::ThemeLight,
    SettingsAction::ThemeDark,
    SettingsAction::LocaleZhCn,
    SettingsAction::LocaleEnUs,
    SettingsAction::Hotkey,
    SettingsAction::AutoCheckUpdates,
    SettingsAction::CheckForUpdates,
];

impl SettingsAction {
    /// 返回动作在界面上使用的稳定标识
    ///
    /// @return 供元素 id 与指针事件复用的标识
    pub fn id(self) -> &'static str {
        match self {
            Self::AutoPaste => "settings-auto-paste",
            Self::PauseCapture => "settings-pause-capture",
            Self::ReducedMotion => "settings-motion",
            Self::ThemeSystem => "settings-theme-system",
            Self::ThemeLight => "settings-theme-light",
            Self::ThemeDark => "settings-theme-dark",
            Self::LocaleZhCn => "settings-locale-zh",
            Self::LocaleEnUs => "settings-locale-en",
            Self::Hotkey => "settings-hotkey",
            Self::AutoCheckUpdates => "settings-auto-check-updates",
            Self::CheckForUpdates => "settings-check-for-updates",
        }
    }

    /// 返回动作在当前界面状态下对应的托盘命令
    ///
    /// @param view 当前常驻壳视图
    /// @return 激活该动作时应派发的命令
    pub fn command(self, view: &ShellView) -> TrayCommand {
        match self {
            Self::AutoPaste => TrayCommand::SetAutoPaste {
                enabled: !view.auto_paste_enabled,
            },
            Self::PauseCapture => TrayCommand::PauseCapture,
            Self::ReducedMotion => TrayCommand::SetReducedMotion {
                enabled: !view.ui.motion.reduced,
            },
            Self::ThemeSystem => TrayCommand::SetTheme(ThemeMode::System),
            Self::ThemeLight => TrayCommand::SetTheme(ThemeMode::Light),
            Self::ThemeDark => TrayCommand::SetTheme(ThemeMode::Dark),
            Self::LocaleZhCn => TrayCommand::SetLocale(Locale::ZhCn),
            Self::LocaleEnUs => TrayCommand::SetLocale(Locale::EnUs),
            Self::Hotkey => TrayCommand::BeginHotkeyInput,
            Self::AutoCheckUpdates => TrayCommand::SetAutoCheckUpdates {
                enabled: !view.auto_check_updates,
            },
            Self::CheckForUpdates => TrayCommand::CheckForUpdates,
        }
    }
}

/// 常驻壳接收的输入事件
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellInput {
    /// 全局快捷键输入
    GlobalHotkey,
    /// 快速选择器中的 Esc 输入
    Escape,
    /// 锁定或解锁 Quick Picker
    ToggleQuickPickerLock,
    /// 原生窗口失去系统激活状态
    WindowDeactivated,
    /// 快速选择器中的键盘输入
    Key(KeyInput),
    /// 快速选择器中的鼠标输入
    Pointer(PointerInput),
    /// 搜索框一次提交的文本输入
    TextInput(String),
}

/// 托盘菜单发出的常驻操作
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    /// 打开快速选择器
    OpenHistory,
    /// 打开完整 Library 页面
    OpenLibrary,
    /// 切换暂停采集状态
    PauseCapture,
    /// 打开设置界面
    OpenSettings,
    /// 设置是否启用自动粘贴
    SetAutoPaste { enabled: bool },
    /// 设置界面主题
    SetTheme(ThemeMode),
    /// 设置界面语言
    SetLocale(Locale),
    /// 设置是否减少动效
    SetReducedMotion { enabled: bool },
    /// 进入全局快捷键录入状态
    BeginHotkeyInput,
    /// 用户明确提交新的全局快捷键
    ConfigureHotkey { shortcut: String },
    /// 进入忽略来源应用录入状态
    BeginIgnoredSourceAppInput,
    /// 设置来源应用的持久忽略状态
    SetSourceAppIgnored { process_name: String, ignored: bool },
    /// 清理普通历史并保留固定条目
    ClearHistory,
    /// 请求清空全部历史并显示确认状态
    RequestClearAll,
    /// 确认清空全部历史
    ConfirmClearAll,
    /// 取消清空全部历史
    CancelClearAll,
    /// 手动检查在线更新
    CheckForUpdates,
    /// 在发现新版本后由用户确认下载并应用更新
    DownloadAndUpdate,
    /// 设置启动时是否自动检查在线更新
    SetAutoCheckUpdates { enabled: bool },
    /// 退出常驻进程
    Quit,
}

/// GPUI 窗口层消费的常驻壳视图状态
///
/// 该状态层不直接调用平台 API，平台行为通过应用服务端口提供
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellView {
    /// 进程是否仍在常驻运行
    pub running: bool,
    /// 快速选择器是否可见
    pub quick_picker_visible: bool,
    /// 快速选择器当前是否显示空状态
    pub quick_picker_empty: bool,
    /// 设置界面是否可见
    pub settings_visible: bool,
    /// Library 页面是否可见
    pub library_visible: bool,
    /// 当前是否暂停采集
    pub capture_paused: bool,
    /// 是否在写回后尝试自动粘贴
    pub auto_paste_enabled: bool,
    /// 是否在启动时自动检查在线更新（默认关闭）
    pub auto_check_updates: bool,
    /// 当前应用版本号
    pub current_version: String,
    /// 当前在线更新状态
    pub update_state: UpdateState,
    /// 当前环境是否支持原地替换更新
    pub update_in_place_supported: bool,
    /// 当前平台能力状态
    pub capabilities: PlatformCapabilities,
    /// 视觉、焦点、语义和列表交互状态
    pub ui: UiState,
    /// Library 页面状态
    pub library: LibraryState,
}

/// 返回当前 Library 预览焦点对应的历史条目标识
///
/// 焦点停在搜索框或其他页面时返回 `None`，避免预览错配条目
///
/// @param view 常驻壳只读状态快照
/// @return 聚焦的 Library 历史条目标识
pub(crate) fn focused_library_record_id(view: &ShellView) -> Option<i64> {
    if !view.library_visible {
        return None;
    }
    match view.ui.focus() {
        FocusTarget::Result(index) => view.library.results.get(index).map(|record| record.id),
        FocusTarget::LibraryAction(action) => action
            .row_index()
            .and_then(|index| view.library.results.get(index))
            .map(|record| record.id),
        _ => None,
    }
}

/// 采集暂停门的不可变快照
///
/// 快照同时记录暂停标志与代次，常驻壳通过推进代次使跨暂停边界的旧观察值失效
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureGateSnapshot {
    paused: bool,
    generation: u64,
}

impl CaptureGateSnapshot {
    /// 返回快照对应的暂停状态
    ///
    /// @return `true` 表示暂停采集
    pub fn is_paused(self) -> bool {
        self.paused
    }

    /// 返回快照对应的暂停代次
    ///
    /// @return 每次暂停或恢复状态变化时递增的代次
    pub fn generation(self) -> u64 {
        self.generation
    }
}

/// 暂停门内部状态
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Debug)]
struct CaptureGateState {
    paused: bool,
    generation: u64,
}

/// 在常驻壳与采集线程之间共享的暂停门
///
/// 常驻壳在暂停或恢复采集时推进代次，采集线程据此在暂停期间消费并丢弃平台变化，
/// 常驻运行时据此丢弃跨过暂停边界才到达的旧代次观察值
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Debug)]
pub struct CaptureGate {
    state: Arc<Mutex<CaptureGateState>>,
    sequence: CaptureSequence,
}

impl CaptureGate {
    /// 创建初始为运行中且代次为零的暂停门
    ///
    /// @return 新的采集暂停门
    pub fn new() -> Self {
        Self::with_sequence(CaptureSequence::new())
    }

    /// 使用共享的采集事件序号创建暂停门
    ///
    /// @param sequence 与应用服务共享的单调序号
    /// @return 新的采集暂停门
    pub fn with_sequence(sequence: CaptureSequence) -> Self {
        Self {
            state: Arc::new(Mutex::new(CaptureGateState {
                paused: false,
                generation: 0,
            })),
            sequence,
        }
    }

    /// 读取当前事件入队时应携带的共享序号
    ///
    /// @return 当前共享序号
    pub fn sequence(&self) -> u64 {
        self.sequence.current()
    }

    /// 读取当前暂停状态与代次的原子快照
    ///
    /// @return 当前暂停门快照
    pub fn snapshot(&self) -> CaptureGateSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        CaptureGateSnapshot {
            paused: state.paused,
            generation: state.generation,
        }
    }

    /// 更新暂停状态，仅在状态真正变化时推进代次
    ///
    /// @param paused `true` 表示暂停采集
    /// @return 暂停状态发生变化时返回 `true`
    pub fn set_paused(&self, paused: bool) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.paused == paused {
            return false;
        }
        state.paused = paused;
        state.generation = state.generation.wrapping_add(1);
        true
    }
}

impl Default for CaptureGate {
    fn default() -> Self {
        Self::new()
    }
}

/// 常驻进程事件循环接收的外部事件
///
/// 原生 GPUI、托盘和平台监听器只负责把事件投递到这个边界，业务行为仍由壳和应用服务完成。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResidentEvent {
    /// 来自键盘或平台快捷键的输入
    Input(ShellInput),
    /// 来自系统托盘的命令
    Tray(TrayCommand),
    /// 来自后台采集线程的应用服务事件
    Service(UiEvent),
    /// 来自后台剪切板观察线程的原始变化
    Capture(ClipboardObservation),
    /// 携带采集代次的原始变化，跨过暂停边界的旧代次会被运行时丢弃
    Captured {
        /// 平台观察到的剪切板变化
        observation: ClipboardObservation,
        /// 观察值投递时对应的暂停门代次
        generation: u64,
        /// 观察值入队时读取的共享写回序号
        sequence: u64,
        /// 平台消费变化时的精确变化版本
        revision: Option<u64>,
    },
    /// 携带采集线程预计算结果的剪切板变化
    PreparedCapture {
        /// 平台观察到的剪切板变化
        observation: ClipboardObservation,
        /// 在采集线程完成的敏感扫描与摘要结果
        prepared: PreparedCapture,
        /// 观察值投递时对应的暂停门代次
        generation: u64,
        /// 观察值入队时读取的共享写回序号
        sequence: u64,
        /// 平台消费变化时的精确变化版本
        revision: Option<u64>,
    },
    /// 平台已消费一次变化但没有产生可投递观察
    CaptureDiscarded {
        /// 平台消费变化时对应的暂停门代次
        generation: u64,
        /// 平台消费变化时读取的共享写回序号
        sequence: u64,
        /// 平台消费变化时的精确变化版本
        revision: Option<u64>,
    },
    /// 周期性历史保留维护触发
    Maintenance,
}

impl ResidentEvent {
    /// 估算事件携带的正文载荷字节数
    ///
    /// 用于限制单次 UI tick 处理的数据量，固定控制结构不计入正文载荷
    ///
    /// @return 事件携带的正文载荷字节数
    fn payload_bytes(&self) -> usize {
        match self {
            ResidentEvent::Capture(observation)
            | ResidentEvent::Captured { observation, .. }
            | ResidentEvent::PreparedCapture { observation, .. } => observation.size_bytes(),
            ResidentEvent::Service(event) => match event {
                UiEvent::SearchPage(page) => page.items.iter().fold(0usize, |total, record| {
                    total.saturating_add(record_payload_bytes(record))
                }),
                UiEvent::ClipboardAdded(record)
                | UiEvent::ClipboardUpdated(record)
                | UiEvent::ClipboardRestored(record) => record_payload_bytes(record),
                UiEvent::PasteFailed { .. } | UiEvent::Error { .. } => 0,
                UiEvent::SourceAppIgnoreChanged { process_name, .. } => process_name.len(),
                UiEvent::IgnoredSourceAppsChanged { apps } => {
                    apps.iter().map(String::len).sum::<usize>()
                }
                UiEvent::ClipboardDeleted { .. }
                | UiEvent::DeleteUndoAvailable { .. }
                | UiEvent::DeleteUndoUnavailable
                | UiEvent::DeleteUndoCompleted { .. }
                | UiEvent::ClipboardWriteCompleted { .. }
                | UiEvent::ClearAllConfirmationRequired
                | UiEvent::ClearAllConfirmationCancelled
                | UiEvent::PasteCompleted { .. }
                | UiEvent::CaptureStateChanged { .. } => 0,
            },
            ResidentEvent::Input(ShellInput::TextInput(value)) => value.len(),
            ResidentEvent::Tray(TrayCommand::ConfigureHotkey { shortcut }) => shortcut.len(),
            ResidentEvent::Input(_)
            | ResidentEvent::Tray(_)
            | ResidentEvent::CaptureDiscarded { .. }
            | ResidentEvent::Maintenance => 0,
        }
    }
}

/// 估算历史记录携带的可变文本载荷字节数
///
/// @param record 历史记录
/// @return 预览、正文和来源名称占用的字节数
fn record_payload_bytes(record: &clipboard_domain::ClipRecord) -> usize {
    let source_bytes = record.source_app.as_ref().map_or(0, |source| {
        source
            .process_name
            .len()
            .saturating_add(source.display_name.as_deref().unwrap_or_default().len())
    });
    record
        .preview
        .len()
        .saturating_add(record.plain_text.as_deref().unwrap_or_default().len())
        .saturating_add(source_bytes)
}

/// 常驻事件循环的发送端
///
/// 该句柄可以安全地克隆给 GPUI、托盘和剪切板监听线程。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone)]
pub struct ResidentRuntimeHandle {
    sender: Sender<ResidentEvent>,
    capture_gate: CaptureGate,
}

impl ResidentRuntimeHandle {
    /// 返回与常驻壳共享的采集暂停门
    ///
    /// @return 可交给采集线程的暂停门句柄
    pub fn capture_gate(&self) -> CaptureGate {
        self.capture_gate.clone()
    }

    /// 投递一个常驻事件
    ///
    /// 未携带代次的原始采集事件会在投递时记录当前暂停门代次，
    /// 使暂停前入队但在恢复后才被消费的观察值能够被运行时识别并丢弃
    ///
    /// @param event 待处理事件
    /// @return 投递成功时返回 `Ok(())`，运行时已关闭时返回错误
    /// @throws ResidentRuntimeError 运行时事件通道已关闭时返回
    pub fn send(&self, event: ResidentEvent) -> Result<(), ResidentRuntimeError> {
        let event = match event {
            ResidentEvent::Capture(observation) => {
                let prepared = observation.prepare_capture();
                ResidentEvent::PreparedCapture {
                    observation,
                    prepared,
                    generation: self.capture_gate.snapshot().generation,
                    sequence: self.capture_gate.sequence(),
                    revision: None,
                }
            }
            other => other,
        };
        self.sender
            .send(event)
            .map_err(|_| ResidentRuntimeError::Closed)
    }

    /// 投递已带暂停门代次的采集观察值
    ///
    /// @param observation 平台观察到的剪切板变化
    /// @param prepared 在采集线程预先完成的敏感扫描与表示摘要
    /// @param generation 观察值所属的暂停门代次
    /// @param sequence 观察值入队时读取的共享写回序号
    /// @param revision 平台精确变化版本，平台不提供时为 `None`
    /// @return 投递成功时返回 `Ok(())`，运行时已关闭时返回错误
    /// @throws ResidentRuntimeError 运行时事件通道已关闭时返回
    fn send_captured(
        &self,
        observation: ClipboardObservation,
        prepared: PreparedCapture,
        generation: u64,
        sequence: u64,
        revision: Option<u64>,
    ) -> Result<(), ResidentRuntimeError> {
        self.sender
            .send(ResidentEvent::PreparedCapture {
                observation,
                prepared,
                generation,
                sequence,
                revision,
            })
            .map_err(|_| ResidentRuntimeError::Closed)
    }
}

/// 常驻事件循环的稳定错误
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResidentRuntimeError {
    /// 运行时接收端已经关闭
    Closed,
}

/// 常驻事件循环退出后的可观察结果
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentRuntimeReport {
    /// 运行时实际处理的事件数量
    pub processed_events: usize,
    /// 退出时的壳状态快照
    pub view: ShellView,
}

/// 常驻运行时的后端实现
///
/// 同步后端保留给现有测试与兼容入口，异步后端让历史权威状态留在后台 actor
///
/// @author LumaClip Contributors
/// @since 2026-12-28
enum ResidentRuntimeBackend {
    /// 直接驱动同步应用服务的兼容后端
    Sync(GpuiResidentShell),
    /// 驱动只读投影与后台 worker 的异步生产后端
    Async(AsyncResidentHost),
}

/// 可跨宿主更新闭包持有的顶层前台恢复驱动请求
///
/// 同步与异步后端使用不同恢复状态机，但都只需在释放界面借用后执行一次平台主循环驱动，
/// 并按代次把结果回填到原后端
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub enum RuntimeForegroundRestoreDrive {
    /// 同步应用服务提供的驱动请求
    Sync(PendingForegroundRestoreDrive),
    /// 异步宿主提供的代次与独立驱动句柄
    Async {
        /// 挂起恢复对应的代次
        generation: u64,
        /// 可在 GPUI 借用之外调用的主循环驱动器
        driver: ForegroundRestoreDriver,
    },
}

impl RuntimeForegroundRestoreDrive {
    /// 返回本次驱动请求对应的挂起恢复代次
    ///
    /// @return 挂起恢复代次
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn generation(&self) -> u64 {
        match self {
            Self::Sync(request) => request.generation(),
            Self::Async { generation, .. } => *generation,
        }
    }

    /// 在宿主事件循环顶层驱动一次平台主循环
    ///
    /// @return 驱动成功时返回 `Ok(())`
    /// @throws PortError 当前不在主线程或主循环驱动失败时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn drive(&self) -> Result<(), PortError> {
        match self {
            Self::Sync(request) => request.drive(),
            Self::Async { driver, .. } => driver.drive(),
        }
    }
}

/// GPUI、托盘与平台监听器共用的常驻事件循环
///
/// 该类型不直接依赖操作系统 API；各平台集成通过 `ResidentRuntimeHandle` 投递事件。
/// 同步后端保持既有应用服务语义，异步后端仅转发消息并按投影驱动界面
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct ResidentRuntime {
    /// 当前实际驱动的同步或异步后端
    backend: ResidentRuntimeBackend,
    /// 外部平台事件接收端；异步构造在释放句柄后允许通道关闭
    receiver: Option<Receiver<ResidentEvent>>,
    /// 因单次 tick 预算暂存的事件，必须在下一 tick 优先按原顺序处理
    deferred_event: Option<ResidentEvent>,
    last_retention_maintenance: Instant,
    host_wake_requested: bool,
    /// 异步宿主在最近一次 tick 中产生、等待原生视图取走的界面事件
    pending_ui_events: Vec<UiEvent>,
    /// 应用主线程周期驱动，仅由宿主在进程主线程调用
    main_thread_tick: Option<Box<dyn FnMut() + Send>>,
}

impl ResidentRuntime {
    /// 创建同步常驻事件循环及其发送端
    ///
    /// @param shell 已组装的同步常驻壳
    /// @return 事件循环和可克隆的发送端
    pub fn channel(shell: GpuiResidentShell) -> (Self, ResidentRuntimeHandle) {
        let capture_gate = shell.capture_gate();
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                backend: ResidentRuntimeBackend::Sync(shell),
                receiver: Some(receiver),
                deferred_event: None,
                last_retention_maintenance: Instant::now(),
                host_wake_requested: false,
                pending_ui_events: Vec::new(),
                main_thread_tick: None,
            },
            ResidentRuntimeHandle {
                sender,
                capture_gate,
            },
        )
    }

    /// 创建异步生产常驻事件循环及其发送端
    ///
    /// 异步后端的采集与写回由 `ClipboardIoWorker` 自有通道驱动，句柄中的采集门仅保持
    /// 公共 API 兼容，不参与生产者顺序判断；句柄正常转发输入、托盘、服务事件与维护触发
    ///
    /// @param host 已组装的异步常驻宿主
    /// @return 事件循环和可克隆的发送端
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn async_channel(host: AsyncResidentHost) -> (Self, ResidentRuntimeHandle) {
        let capture_gate = CaptureGate::new();
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                backend: ResidentRuntimeBackend::Async(host),
                receiver: Some(receiver),
                deferred_event: None,
                last_retention_maintenance: Instant::now(),
                host_wake_requested: false,
                pending_ui_events: Vec::new(),
                main_thread_tick: None,
            },
            ResidentRuntimeHandle {
                sender,
                capture_gate,
            },
        )
    }

    /// 创建没有外部句柄的异步常驻事件循环
    ///
    /// @param host 已组装的异步常驻宿主
    /// @return 事件循环
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn from_async_host(host: AsyncResidentHost) -> Self {
        let (runtime, _handle) = Self::async_channel(host);
        runtime
    }

    /// 注入应用主线程周期驱动
    ///
    /// 驱动会在宿主主线程事件循环中被非阻塞调用；本类型只假设调用方在进程主线程
    /// 使用该入口，平台请求本身仍由各平台边界独立校验线程身份
    ///
    /// @param tick 应用主线程周期驱动
    pub fn set_main_thread_tick<F>(&mut self, tick: F)
    where
        F: FnMut() + Send + 'static,
    {
        self.main_thread_tick = Some(Box::new(tick));
    }

    /// 在宿主主线程调用一次周期驱动
    fn run_main_thread_tick(&mut self) {
        if let Some(tick) = self.main_thread_tick.as_mut() {
            tick();
        }
    }

    /// 运行事件循环并周期性执行历史保留维护，直到收到退出托盘命令或通道关闭
    ///
    /// @return 退出时的处理统计和壳状态
    pub fn run(mut self) -> ResidentRuntimeReport {
        if self.is_projection_driven() {
            return self.run_async();
        }
        let mut processed_events = 0;
        while self.view().running {
            self.run_main_thread_tick();
            let retention_wait = RETENTION_MAINTENANCE_INTERVAL
                .saturating_sub(self.last_retention_maintenance.elapsed());
            // 挂起恢复期间缩短阻塞等待，确保主循环驱动与结果轮询按回合推进
            let mut wait = if self.has_pending_foreground_restore() {
                retention_wait.min(FOREGROUND_RESTORE_DRIVE_INTERVAL)
            } else if self.has_pending_thumbnail_recovery() {
                retention_wait.min(THUMBNAIL_RECOVERY_INTERVAL)
            } else {
                retention_wait
            };
            if self.main_thread_tick.is_some() {
                wait = wait.min(MAIN_THREAD_TICK_INTERVAL);
            }
            let received = if let Some(event) = self.deferred_event.take() {
                Some(event)
            } else if wait.is_zero() {
                let Some(receiver) = self.receiver.as_ref() else {
                    break;
                };
                match receiver.try_recv() {
                    Ok(event) => Some(event),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => break,
                }
            } else {
                let Some(receiver) = self.receiver.as_ref() else {
                    break;
                };
                match receiver.recv_timeout(wait) {
                    Ok(event) => Some(event),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            };
            if let Some(event) = received {
                processed_events += 1;
                self.dispatch(event);
                if !self.view().running {
                    break;
                }
            }
            if self.has_pending_foreground_restore() {
                if self.drive_pending_foreground_restore().is_some() {
                    processed_events += 1;
                }
                if self.poll_pending_foreground_restore().is_some() {
                    processed_events += 1;
                }
            }
            self.run_due_retention_maintenance();
            if self.advance_sync_thumbnail_recovery() {
                processed_events += 1;
            }
        }
        ResidentRuntimeReport {
            processed_events,
            view: self.view().clone(),
        }
    }

    /// 运行异步生产事件循环
    ///
    /// 后台 actor 与 worker 使用各自通道，因此阻塞式入口以短周期非阻塞轮询合并输出，
    /// 主线程始终可以继续服务平台效果请求
    ///
    /// @return 退出时的处理统计和壳状态
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    fn run_async(mut self) -> ResidentRuntimeReport {
        let mut processed_events = 0usize;
        while self.view().running {
            processed_events += self.dispatch_pending();
            if self.view().running && self.has_pending_foreground_restore() {
                if self.drive_pending_foreground_restore().is_some() {
                    processed_events += 1;
                }
                if self.poll_pending_foreground_restore().is_some() {
                    processed_events += 1;
                }
            }
            // 阻塞入口没有界面事件消费者，及时释放本轮累积事件避免常驻期间持续增长
            self.pending_ui_events.clear();
            if self.view().running {
                std::thread::sleep(FOREGROUND_RESTORE_DRIVE_INTERVAL);
            }
        }
        ResidentRuntimeReport {
            processed_events,
            view: self.view().clone(),
        }
    }

    /// 在宿主线程非阻塞地消费当前已到达的事件
    ///
    /// 原生 GPUI 宿主不能在 UI 线程阻塞等待；它通过定时任务调用此方法，
    /// 将剪切板监听、快捷键和托盘事件汇聚到所选后端，到达维护间隔时还会请求一次
    /// 历史保留清理
    ///
    /// @return 本次实际处理的事件数量
    pub fn dispatch_pending(&mut self) -> usize {
        if !self.view().running {
            return 0;
        }
        self.run_main_thread_tick();
        let mut processed_events = 0usize;
        let mut processed_bytes = 0usize;
        while processed_events < MAX_DISPATCH_PENDING_EVENTS_PER_TICK {
            let Some(event) = self.next_pending_event() else {
                break;
            };
            let event_bytes = event.payload_bytes();
            if processed_events > 0
                && processed_bytes.saturating_add(event_bytes) > MAX_DISPATCH_PENDING_BYTES_PER_TICK
            {
                // 当前 tick 预算不足时保留该事件，下一次 tick 从它继续，保持 FIFO 且不丢事件
                self.deferred_event = Some(event);
                break;
            }
            processed_bytes = processed_bytes.saturating_add(event_bytes);
            processed_events += 1;
            let events = self.dispatch(event);
            if self.is_projection_driven() {
                self.pending_ui_events.extend(events);
            }
            if !self.view().running {
                break;
            }
        }
        if self.view().running {
            // 维护可能删除条目并改变壳状态，必须计入本次变更，宿主才能重建渲染快照
            if self.run_due_retention_maintenance() {
                processed_events += 1;
            }
            processed_events += self.dispatch_backend_pending();
        }
        processed_events
    }

    /// 推进当前后端在普通事件之外的周期工作
    ///
    /// @return 本次实际推进的工作数量
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    fn dispatch_backend_pending(&mut self) -> usize {
        let (processed, events) = match &mut self.backend {
            ResidentRuntimeBackend::Sync(shell) => {
                if shell.advance_thumbnail_recovery().is_empty() {
                    (0, Vec::new())
                } else {
                    (1, Vec::new())
                }
            }
            ResidentRuntimeBackend::Async(host) => {
                let processed = host.dispatch_pending();
                (processed, host.take_ui_events())
            }
        };
        self.pending_ui_events.extend(events);
        processed
    }

    /// 推进同步后端的缩略图恢复
    ///
    /// @return 实际推进时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    fn advance_sync_thumbnail_recovery(&mut self) -> bool {
        match &mut self.backend {
            ResidentRuntimeBackend::Sync(shell) => !shell.advance_thumbnail_recovery().is_empty(),
            ResidentRuntimeBackend::Async(host) => host.dispatch_pending() > 0,
        }
    }

    /// 取出下一个待处理事件，优先返回上一 tick 因预算暂存的事件
    ///
    /// @return 有待处理事件时返回该事件，否则返回 `None`
    fn next_pending_event(&mut self) -> Option<ResidentEvent> {
        if let Some(event) = self.deferred_event.take() {
            return Some(event);
        }
        self.receiver.as_ref()?.try_recv().ok()
    }

    /// 同步处理一个事件，不等待通道
    ///
    /// @param event 待处理事件
    /// @return 由事件产生的 UI 事件
    pub fn dispatch(&mut self, event: ResidentEvent) -> Vec<UiEvent> {
        let events = match &mut self.backend {
            ResidentRuntimeBackend::Sync(shell) => dispatch_sync_runtime_event(shell, event),
            ResidentRuntimeBackend::Async(host) => dispatch_async_runtime_event(host, event),
        };
        let selection_flow = events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. }));
        self.record_host_wake(&events, selection_flow);
        events
    }

    /// 判断是否存在等待后续事件循环回合完成的原前台恢复
    ///
    /// @return 存在挂起恢复时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn has_pending_foreground_restore(&self) -> bool {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.has_pending_foreground_restore(),
            ResidentRuntimeBackend::Async(host) => host.has_pending_foreground_restore(),
        }
    }

    /// 判断是否仍有等待最终结果的选择流程
    ///
    /// 异步选择在恢复前台后还要等待独立自动粘贴线程，激活守卫据此避免过早清除失焦抑制
    ///
    /// @return 存在挂起选择时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn has_pending_selection(&self) -> bool {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.pending_selection_id().is_some(),
            ResidentRuntimeBackend::Async(host) => host.has_pending_selection(),
        }
    }

    /// 判断当前是否由异步投影后端驱动
    ///
    /// @return 异步生产后端返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn is_projection_driven(&self) -> bool {
        matches!(self.backend, ResidentRuntimeBackend::Async(_))
    }

    /// 返回挂起恢复对应的顶层主循环驱动请求
    ///
    /// 返回的请求不借用常驻运行时，宿主须在释放实体与应用借用后再调用驱动
    ///
    /// @return 存在挂起恢复且端口需要驱动主循环时返回请求，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn pending_foreground_restore_drive(&self) -> Option<RuntimeForegroundRestoreDrive> {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell
                .pending_foreground_restore_drive()
                .map(RuntimeForegroundRestoreDrive::Sync),
            ResidentRuntimeBackend::Async(host) => {
                host.foreground_restore_drive_request()
                    .map(
                        |(generation, driver)| RuntimeForegroundRestoreDrive::Async {
                            generation,
                            driver,
                        },
                    )
            }
        }
    }

    /// 记录一次顶层主循环驱动结果并处理挂起恢复失败
    ///
    /// @param generation 驱动请求对应的挂起恢复代次
    /// @param result 顶层驱动器返回的结果
    /// @return 驱动结束挂起恢复时返回本次新产生的最终事件，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn apply_foreground_restore_drive_result(
        &mut self,
        generation: u64,
        result: Result<(), PortError>,
    ) -> Option<Vec<UiEvent>> {
        if let ResidentRuntimeBackend::Sync(shell) = &mut self.backend {
            let selection_flow = shell.pending_selection_id().is_some();
            let events = shell.apply_foreground_restore_drive_result(generation, result)?;
            self.record_host_wake(&events, selection_flow);
            return Some(events);
        }
        let ResidentRuntimeBackend::Async(host) = &mut self.backend else {
            unreachable!("同步后端已在上方处理");
        };
        let had_drive_request = host.foreground_restore_drive_request().is_some();
        if !host.apply_foreground_restore_drive_result(generation, result) {
            return None;
        }
        let events = host.take_ui_events();
        // 驱动成功但平台轮询仍挂起时保持等待，只有挂起恢复真正结束才向宿主报告结果
        if had_drive_request && host.foreground_restore_drive_request().is_some() {
            return None;
        }
        Some(events)
    }

    /// 在宿主顶层驱动一次挂起恢复所需的平台主循环
    ///
    /// 阻塞式运行循环与非 GPUI 宿主使用该入口，调用时不得持有 GPUI 实体或应用借用
    ///
    /// @return 驱动结束挂起恢复时返回本次新产生的最终事件，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn drive_pending_foreground_restore(&mut self) -> Option<Vec<UiEvent>> {
        let request = self.pending_foreground_restore_drive()?;
        let generation = request.generation();
        let result = request.drive();
        self.apply_foreground_restore_drive_result(generation, result)
    }

    /// 轮询挂起的前台恢复并同步完成或失败事件
    ///
    /// @return 本轮完成挂起恢复时返回最终事件（可能为空），仍在等待或没有挂起时返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn poll_pending_foreground_restore(&mut self) -> Option<Vec<UiEvent>> {
        if let ResidentRuntimeBackend::Sync(shell) = &mut self.backend {
            let selection_flow = shell.pending_selection_id().is_some();
            let events = shell.poll_pending_foreground_restore()?;
            self.record_host_wake(&events, selection_flow);
            return Some(events);
        }
        let ResidentRuntimeBackend::Async(host) = &mut self.backend else {
            unreachable!("同步后端已在上方处理");
        };
        if !host.poll_pending_foreground_restore() {
            return None;
        }
        Some(host.take_ui_events())
    }

    /// 根据应用事件记录是否需要原生宿主重新激活窗口
    ///
    /// @param events 应用服务产生的 UI 事件
    /// @param selection_flow 事件是否属于条目选择流程
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn record_host_wake(&mut self, events: &[UiEvent], selection_flow: bool) {
        let paste_failed = events
            .iter()
            .any(|event| matches!(event, UiEvent::PasteFailed { .. }));
        let selection_restore_failed = selection_flow
            && events.iter().any(|event| {
                matches!(event, UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::ForegroundRestoreFailed)
            });
        if paste_failed || selection_restore_failed {
            self.host_wake_requested = true;
        }
    }

    /// 消费一次原生窗口显式唤醒请求
    ///
    /// 选择流程失败时原前台应用可能已抢走焦点，原生宿主需要重新激活仍保持可见的 Quick Picker
    ///
    /// @return 自上次消费以来出现过选择流程失败事件时返回 `true`
    pub fn take_host_wake_request(&mut self) -> bool {
        let backend_wake = match &mut self.backend {
            ResidentRuntimeBackend::Sync(_) => false,
            ResidentRuntimeBackend::Async(host) => host.take_host_wake_request(),
        };
        std::mem::take(&mut self.host_wake_requested) || backend_wake
    }

    /// 在到达维护间隔时触发一次历史保留清理
    ///
    /// @return 本次实际执行维护时返回 `true`
    fn run_due_retention_maintenance(&mut self) -> bool {
        if self.last_retention_maintenance.elapsed() < RETENTION_MAINTENANCE_INTERVAL {
            return false;
        }
        let events = self.dispatch(ResidentEvent::Maintenance);
        if self.is_projection_driven() {
            self.pending_ui_events.extend(events);
        }
        self.last_retention_maintenance = Instant::now();
        true
    }

    /// 读取当前壳状态
    ///
    /// @return 当前状态快照
    pub fn view(&self) -> &ShellView {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.view(),
            ResidentRuntimeBackend::Async(host) => host.view(),
        }
    }

    /// 返回当前可供界面渲染的缩略图快照
    ///
    /// 快照只包含已完成的普通图片派生数据，敏感内容不会进入缩略图缓存
    ///
    /// @return 按历史条目标识索引的缩略图快照
    pub fn thumbnail_artifacts(&self) -> HashMap<i64, ThumbnailArtifact> {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.thumbnail_artifacts(),
            ResidentRuntimeBackend::Async(host) => host.thumbnail_artifacts(),
        }
    }

    /// 返回当前 Library 预览条目可用的内容表示
    ///
    /// 同步后端仅在可见聚焦时按需读取，异步后端只返回 actor 已提交的详情投影缓存
    ///
    /// @return 聚焦条目的内容表示集合
    pub fn library_preview_representations(&mut self) -> Option<ClipboardRepresentations> {
        match &mut self.backend {
            ResidentRuntimeBackend::Sync(shell) => {
                let id = focused_library_record_id(shell.view())?;
                shell.record_representations(id)
            }
            ResidentRuntimeBackend::Async(host) => host.library_preview_representations(),
        }
    }

    /// 返回缩略图缓存的变更版本号
    ///
    /// 宿主据此判断是否需要重建渲染快照，避免空闲轮询重复克隆全部缩略图
    ///
    /// @return 每次后台写入缩略图后递增的版本号，没有缓存时返回零
    pub fn thumbnail_revision(&self) -> u64 {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.thumbnail_revision(),
            ResidentRuntimeBackend::Async(host) => host.thumbnail_revision(),
        }
    }

    /// 返回投影状态的变更修订号
    ///
    /// 异步后端用其覆盖搜索、提交、暂停与选择阶段等不改变缩略图的更新
    ///
    /// @return 投影每次可见变化递增的修订号；同步后端返回零并由事件计数驱动重绘
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn projection_revision(&self) -> u64 {
        match &self.backend {
            ResidentRuntimeBackend::Sync(_) => 0,
            ResidentRuntimeBackend::Async(host) => host.projection_revision(),
        }
    }

    /// 取走异步后端最近一次 tick 产生的界面事件
    ///
    /// @return 自上次调用以来产生的事件
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn take_ui_events(&mut self) -> Vec<UiEvent> {
        std::mem::take(&mut self.pending_ui_events)
    }

    /// 判断当前是否存在等待推进的缩略图恢复
    ///
    /// 异步后端的恢复扫描由 actor 与宿主内部自动推进，此处只保留同步查询兼容
    ///
    /// @return 同步后端仍有恢复工作待推进时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    pub fn has_pending_thumbnail_recovery(&self) -> bool {
        match &self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.has_pending_thumbnail_recovery(),
            ResidentRuntimeBackend::Async(_) => false,
        }
    }

    /// 同步宿主窗口观察到的系统明暗配色
    ///
    /// @param scheme GPUI 窗口报告的系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        match &mut self.backend {
            ResidentRuntimeBackend::Sync(shell) => shell.set_system_scheme(scheme),
            ResidentRuntimeBackend::Async(host) => host.set_system_scheme(scheme),
        }
    }
}

/// 把常驻事件同步分派给同步应用服务门面
///
/// @param shell 同步常驻壳
/// @param event 待处理事件
/// @return 应用服务产生的界面事件
fn dispatch_sync_runtime_event(
    shell: &mut GpuiResidentShell,
    event: ResidentEvent,
) -> Vec<UiEvent> {
    match event {
        ResidentEvent::Input(input) => shell.handle_input(input),
        ResidentEvent::Tray(command) => shell.handle_tray(command),
        ResidentEvent::Service(event) => {
            shell.apply_events(std::slice::from_ref(&event));
            vec![event]
        }
        ResidentEvent::Capture(observation) => {
            if shell.capture_gate().snapshot().paused {
                Vec::new()
            } else {
                shell.handle_capture(observation)
            }
        }
        ResidentEvent::Captured {
            observation,
            generation,
            sequence,
            revision,
        } => {
            let snapshot = shell.capture_gate().snapshot();
            if snapshot.paused || snapshot.generation != generation {
                Vec::new()
            } else {
                shell.handle_capture_at_with_revision(observation, sequence, revision)
            }
        }
        ResidentEvent::PreparedCapture {
            observation,
            prepared,
            generation,
            sequence,
            revision,
        } => {
            let snapshot = shell.capture_gate().snapshot();
            if snapshot.paused || snapshot.generation != generation {
                Vec::new()
            } else {
                shell.handle_capture_prepared_at_with_revision(
                    observation,
                    prepared,
                    sequence,
                    revision,
                )
            }
        }
        ResidentEvent::CaptureDiscarded {
            generation,
            sequence,
            revision,
        } => {
            let snapshot = shell.capture_gate().snapshot();
            if !snapshot.paused && snapshot.generation == generation {
                shell.invalidate_suppressed_writeback_for_event_revision(sequence, revision);
            }
            Vec::new()
        }
        ResidentEvent::Maintenance => shell.handle_maintenance(),
    }
}

/// 把常驻事件非阻塞分派给异步生产宿主
///
/// @param host 异步常驻宿主
/// @param event 待处理事件
/// @return 本次立即产生的界面事件
fn dispatch_async_runtime_event(
    host: &mut AsyncResidentHost,
    event: ResidentEvent,
) -> Vec<UiEvent> {
    match event {
        ResidentEvent::Input(input) => match host.dispatch_input(input) {
            Ok(()) => host.take_ui_events(),
            Err(error) => {
                let event = UiEvent::Error {
                    code: clipboard_domain::ErrorCode::from_code(&error.code),
                };
                host.apply_service_event(event);
                host.take_ui_events()
            }
        },
        ResidentEvent::Tray(command) => match host.dispatch_tray(command) {
            Ok(()) => host.take_ui_events(),
            Err(error) => {
                let event = UiEvent::Error {
                    code: clipboard_domain::ErrorCode::from_code(&error.code),
                };
                host.apply_service_event(event);
                host.take_ui_events()
            }
        },
        ResidentEvent::Service(event) => {
            host.apply_service_event(event);
            host.take_ui_events()
        }
        ResidentEvent::Maintenance => match host.request_maintenance() {
            Ok(()) => host.take_ui_events(),
            Err(error) => {
                let event = UiEvent::Error {
                    code: clipboard_domain::ErrorCode::from_code(&error.code),
                };
                host.apply_service_event(event);
                host.take_ui_events()
            }
        },
        // 异步生产路径的剪贴板顺序完全由串行 ClipboardIoWorker 管理，旧采集中继事件不再注入历史
        ResidentEvent::Capture(_)
        | ResidentEvent::Captured { .. }
        | ResidentEvent::PreparedCapture { .. }
        | ResidentEvent::CaptureDiscarded { .. } => Vec::new(),
    }
}

/// 采集线程单次轮询平台观察端口的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePollOutcome {
    /// 平台暂无新的剪切板变化
    Idle,
    /// 平台已消费变化但没有可投递观察，且已通知运行时清理旧写回抑制
    Discarded,
    /// 观察值因暂停或跨越暂停边界被丢弃，平台变化令牌已推进
    Dropped,
    /// 观察值已按当前未暂停代次投递到常驻运行时
    Forwarded,
    /// 常驻运行时已关闭，采集线程应退出
    Closed,
}

/// 采集线程侧的暂停门与代次对齐器
///
/// 每次轮询都会调用平台 `next_observation` 推进变化令牌；暂停期间或代次变化后的首次轮询
/// 只消费不投递，防止采集线程休眠跨过暂停恢复后把旧内容补录进历史
///
/// @author LumaClip Contributors
/// @since 2026-12-25
pub struct CaptureRelay {
    gate: CaptureGate,
    handle: ResidentRuntimeHandle,
    aligned_generation: u64,
}

impl CaptureRelay {
    /// 使用共享暂停门与常驻运行时发送端创建采集转发器
    ///
    /// @param gate 与常驻壳共享的暂停门
    /// @param handle 常驻运行时事件发送端
    /// @return 可在采集线程中持续轮询的采集转发器
    pub fn new(gate: CaptureGate, handle: ResidentRuntimeHandle) -> Self {
        let aligned_generation = gate.snapshot().generation;
        Self {
            gate,
            handle,
            aligned_generation,
        }
    }

    /// 轮询一次平台观察端口，并仅在稳定且未暂停的代次内投递观察值
    ///
    /// @param source 平台剪切板观察端口
    /// @return 本次轮询结果，平台端口失败时返回错误
    /// @throws PortError 平台观察端口轮询失败时返回
    pub fn poll_once(
        &mut self,
        source: &mut dyn ClipboardObservationPort,
    ) -> Result<CapturePollOutcome, PortError> {
        let before = self.gate.snapshot();
        let before_sequence = self.gate.sequence();
        // 暂停期间或代次变化后的首次轮询无法区分旧内容与新复制，必须保守丢弃
        let discard = before.paused || before.generation != self.aligned_generation;
        let polled = source.poll_observation();
        let after = self.gate.snapshot();
        let after_sequence = self.gate.sequence();
        let event_revision = source.last_consumed_revision();
        // 无精确平台令牌时使用轮询开始前序号，轮询期间发生选择写回时旧事件不会获得新序号
        let event_sequence = if event_revision.is_some() {
            after_sequence
        } else {
            before_sequence
        };
        self.aligned_generation = after.generation;
        let stable_generation = !discard && !after.paused && before.generation == after.generation;
        match polled {
            Ok(ClipboardObservationPoll::Idle) => Ok(CapturePollOutcome::Idle),
            Ok(ClipboardObservationPoll::Observed(observation)) => {
                if !stable_generation {
                    return Ok(CapturePollOutcome::Dropped);
                }
                // 敏感扫描与表示摘要只依赖观察本身，直接在采集线程完成，避免占用 UI 线程
                let prepared = observation.prepare_capture();
                match self.handle.send_captured(
                    observation,
                    prepared,
                    after.generation,
                    event_sequence,
                    event_revision,
                ) {
                    Ok(()) => Ok(CapturePollOutcome::Forwarded),
                    Err(_) => Ok(CapturePollOutcome::Closed),
                }
            }
            Ok(ClipboardObservationPoll::Discarded) => {
                if !stable_generation {
                    return Ok(CapturePollOutcome::Dropped);
                }
                match self.handle.send(ResidentEvent::CaptureDiscarded {
                    generation: after.generation,
                    sequence: event_sequence,
                    revision: event_revision,
                }) {
                    Ok(()) => Ok(CapturePollOutcome::Discarded),
                    Err(_) => Ok(CapturePollOutcome::Closed),
                }
            }
            Err(error) => {
                if error.change_observed && stable_generation {
                    // 失败前已经看到平台变化，必须在主线程清除可能残留的写回抑制
                    let _ = self.handle.send(ResidentEvent::CaptureDiscarded {
                        generation: after.generation,
                        sequence: event_sequence,
                        revision: event_revision,
                    });
                }
                Err(error.error)
            }
        }
    }
}

/// 全局快捷键能力状态的共享句柄
///
/// 快捷键端口在注册或替换后更新状态，能力端口读取最新值，避免两者互相直接依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Debug)]
pub struct HotkeyCapabilityHandle {
    status: Arc<Mutex<CapabilityStatus>>,
}

impl HotkeyCapabilityHandle {
    /// 使用启动阶段的能力状态创建共享句柄
    ///
    /// @param status 初始全局快捷键能力状态
    /// @return 可在快捷键端口与能力端口之间共享的状态句柄
    pub fn new(status: CapabilityStatus) -> Self {
        Self {
            status: Arc::new(Mutex::new(status)),
        }
    }

    /// 更新当前全局快捷键能力状态
    ///
    /// @param status 最新注册结果对应的能力状态
    pub fn set(&self, status: CapabilityStatus) {
        let mut current = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = status;
    }

    /// 读取当前全局快捷键能力状态
    ///
    /// @return 最近一次注册结果对应的能力状态
    pub fn current(&self) -> CapabilityStatus {
        *self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 合并静态平台能力与动态全局快捷键状态的端口
///
/// 非 macOS 平台只探测一次剪切板等基础能力，但全局快捷键注册结果会随运行变化，
/// 因此每次读取快照都必须重新合并共享句柄中的最新状态
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub struct HotkeyCapabilitiesPort {
    base: PlatformCapabilities,
    hotkey: HotkeyCapabilityHandle,
}

impl HotkeyCapabilitiesPort {
    /// 创建动态合并快捷键状态的能力端口
    ///
    /// @param base 平台基础能力快照
    /// @param hotkey 全局快捷键能力状态的共享句柄
    /// @return 每次读取时合并最新快捷键状态的平台能力端口
    pub fn new(base: PlatformCapabilities, hotkey: HotkeyCapabilityHandle) -> Self {
        Self { base, hotkey }
    }
}

impl CapabilitiesPort for HotkeyCapabilitiesPort {
    /// 读取平台基础能力并覆盖最新全局快捷键状态
    ///
    /// @return 当前平台能力快照
    fn snapshot(&self) -> PlatformCapabilities {
        let mut state = self.base.clone();
        state.global_hotkey = self.hotkey.current();
        state
    }
}

/// macOS 后台能力探测结果
///
/// 成功时发布完整能力快照，失败时由缓存层保留上一份有效结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[cfg(target_os = "macos")]
type MacCapabilitiesProbeResult =
    Result<lumaclip_application::macos::MacClipboardCapabilities, PortError>;

/// macOS 平台能力缓存
///
/// 探测在独立线程执行，同一时刻最多允许一个刷新任务
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[cfg(target_os = "macos")]
struct MacCapabilitiesCache {
    probe: Box<dyn Fn() -> MacCapabilitiesProbeResult + Send + Sync>,
    current: RwLock<Option<lumaclip_application::macos::MacClipboardCapabilities>>,
    last_attempt: Mutex<Option<Instant>>,
    refreshing: AtomicBool,
    refresh_interval: Duration,
}

#[cfg(target_os = "macos")]
impl MacCapabilitiesCache {
    /// 创建使用指定探测函数与刷新间隔的能力缓存
    ///
    /// @param probe 返回完整结果或稳定失败的后台探测函数
    /// @param refresh_interval 两次自动后台刷新之间的最短间隔
    /// @return 尚未发布任何探测结果的能力缓存
    fn new<P>(probe: P, refresh_interval: Duration) -> Self
    where
        P: Fn() -> MacCapabilitiesProbeResult + Send + Sync + 'static,
    {
        Self {
            probe: Box::new(probe),
            current: RwLock::new(None),
            last_attempt: Mutex::new(None),
            refreshing: AtomicBool::new(false),
            refresh_interval,
        }
    }

    /// 读取当前缓存，并在缓存为空或过期时请求后台刷新
    ///
    /// @return 已发布的最近有效快照，没有有效结果时返回安全初始值
    fn snapshot(self: &Arc<Self>) -> lumaclip_application::macos::MacClipboardCapabilities {
        let snapshot = self
            .current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_else(lumaclip_application::macos::MacClipboardCapabilities::pending_probe);
        self.schedule_refresh(false);
        snapshot
    }

    /// 请求一次不阻塞调用线程的后台刷新
    ///
    /// 已有探测在途时不会启动第二个任务
    fn request_refresh(self: &Arc<Self>) {
        self.schedule_refresh(true);
    }

    /// 根据刷新间隔和飞行状态安排后台探测
    ///
    /// @param force 是否忽略刷新间隔
    fn schedule_refresh(self: &Arc<Self>, force: bool) {
        if !force && !self.refresh_due() {
            return;
        }
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        *self
            .last_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());

        let cache = Arc::clone(self);
        if std::thread::Builder::new()
            .name("lumaclip-macos-capabilities".into())
            .spawn(move || cache.refresh())
            .is_err()
        {
            *self
                .last_attempt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            self.refreshing.store(false, Ordering::Release);
        }
    }

    /// 判断当前缓存是否已到下一次自动刷新时间
    ///
    /// @return 从未探测或已超过刷新间隔时返回 `true`
    fn refresh_due(&self) -> bool {
        match *self
            .last_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            Some(last_attempt) => last_attempt.elapsed() >= self.refresh_interval,
            None => true,
        }
    }

    /// 在后台执行一次探测并发布成功结果
    ///
    /// 探测失败或 panic 时保留已有缓存，并始终释放飞行标记
    fn refresh(self: Arc<Self>) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.probe)()));
        if let Ok(Ok(capabilities)) = result {
            *self
                .current
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(capabilities);
        }
        self.refreshing.store(false, Ordering::Release);
    }
}

/// macOS 动态平台能力端口
///
/// 快照只读取内存缓存并在缓存为空或过期时启动后台探测，同时合并共享的最新全局快捷键能力状态
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[cfg(target_os = "macos")]
pub struct MacCapabilitiesPort {
    hotkey: HotkeyCapabilityHandle,
    cache: Arc<MacCapabilitiesCache>,
}

#[cfg(target_os = "macos")]
impl MacCapabilitiesPort {
    /// 创建执行真实 macOS 平台探测的动态能力端口
    ///
    /// @param hotkey 全局快捷键能力状态的共享句柄
    /// @return 首次读取立即返回安全快照并在后台刷新能力的 macOS 能力端口
    pub fn new(hotkey: HotkeyCapabilityHandle) -> Self {
        Self::with_probe(hotkey, || {
            lumaclip_application::macos::native::MacCommandClipboard.capabilities()
        })
    }

    /// 使用指定探测函数创建后台刷新的动态能力端口
    ///
    /// 探测函数在后台调用，读取快照不会等待其返回
    ///
    /// @param hotkey 全局快捷键能力状态的共享句柄
    /// @param probe 返回最新 macOS 剪切板与权限状态的探测函数
    /// @return 使用后台缓存的 macOS 能力端口
    pub fn with_probe<P>(hotkey: HotkeyCapabilityHandle, probe: P) -> Self
    where
        P: Fn() -> lumaclip_application::macos::MacClipboardCapabilities + Send + Sync + 'static,
    {
        Self::with_probe_internal(hotkey, MAC_CAPABILITIES_REFRESH_INTERVAL, move || {
            Ok(probe())
        })
    }

    /// 强制请求一次不阻塞的后台能力刷新
    ///
    /// 已有探测在途时该请求会被合并，不会启动第二个线程
    pub fn request_refresh(&self) {
        self.cache.request_refresh();
    }

    /// 使用可失败的探测函数创建缓存端口
    ///
    /// @param hotkey 全局快捷键能力状态的共享句柄
    /// @param probe 返回完整结果或稳定失败的后台探测函数
    /// @return 使用默认刷新间隔的能力端口
    #[cfg(test)]
    fn with_fallible_probe<P>(hotkey: HotkeyCapabilityHandle, probe: P) -> Self
    where
        P: Fn() -> MacCapabilitiesProbeResult + Send + Sync + 'static,
    {
        Self::with_probe_internal(hotkey, MAC_CAPABILITIES_REFRESH_INTERVAL, probe)
    }

    /// 使用指定刷新间隔创建测试能力端口
    ///
    /// @param hotkey 全局快捷键能力状态的共享句柄
    /// @param refresh_interval 自动刷新间隔
    /// @param probe 返回最新 macOS 剪切板与权限状态的探测函数
    /// @return 使用指定刷新间隔的能力端口
    #[cfg(test)]
    fn with_probe_and_interval<P>(
        hotkey: HotkeyCapabilityHandle,
        refresh_interval: Duration,
        probe: P,
    ) -> Self
    where
        P: Fn() -> lumaclip_application::macos::MacClipboardCapabilities + Send + Sync + 'static,
    {
        Self::with_probe_internal(hotkey, refresh_interval, move || Ok(probe()))
    }

    /// 使用统一探测结果构造后台能力缓存
    ///
    /// @param hotkey 全局快捷键能力状态的共享句柄
    /// @param refresh_interval 自动刷新间隔
    /// @param probe 返回完整结果或稳定失败的后台探测函数
    /// @return 使用指定参数的 macOS 能力端口
    fn with_probe_internal<P>(
        hotkey: HotkeyCapabilityHandle,
        refresh_interval: Duration,
        probe: P,
    ) -> Self
    where
        P: Fn() -> MacCapabilitiesProbeResult + Send + Sync + 'static,
    {
        Self {
            hotkey,
            cache: Arc::new(MacCapabilitiesCache::new(probe, refresh_interval)),
        }
    }
}

#[cfg(target_os = "macos")]
impl CapabilitiesPort for MacCapabilitiesPort {
    /// 读取缓存能力并合并当前快捷键状态
    ///
    /// @return 不等待 Automation 探测的最新平台能力视图
    fn snapshot(&self) -> PlatformCapabilities {
        self.cache
            .snapshot()
            .platform_capabilities_with_hotkey(self.hotkey.current())
    }
}

/// GPUI 常驻壳的状态边界
///
/// 它负责托盘、全局快捷键、选择器可见性和服务事件同步，具体窗口绘制由 GPUI 适配层负责
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub struct GpuiResidentShell {
    /// 接收 UI 命令的应用服务
    service: ApplicationService,
    view: ShellView,
    capture_gate: CaptureGate,
    hotkey_registered: bool,
    thumbnail_cache: Option<ThumbnailCache>,
    thumbnail_keys: HashMap<i64, String>,
    update_service: UpdateService,
}

impl GpuiResidentShell {
    /// 使用应用服务创建常驻壳
    ///
    /// @param service 接收 UI 命令的应用服务
    /// @return 初始为常驻、选择器隐藏的壳
    pub fn new(service: ApplicationService) -> Self {
        let capabilities = service.capabilities();
        let registered_hotkey = service.registered_hotkey().map(str::to_owned);
        let hotkey_registered = registered_hotkey.is_some();
        let settings = service.settings().clone();
        let mut ui = UiState::default();
        ui.set_theme_mode(ui_theme_mode(settings.theme));
        ui.set_locale(ui_locale(settings.locale));
        ui.set_reduced_motion(settings.reduced_motion);
        ui.registered_hotkey = registered_hotkey.unwrap_or_default();
        ui.set_ignored_source_apps(service.ignored_source_apps());
        if let Some(degradation) = service.settings_degradation() {
            ui.apply_event(&UiEvent::Error {
                code: clipboard_domain::ErrorCode::from_code(&degradation.code),
            });
        }
        let capture_paused = service.capture_paused();
        let auto_paste_enabled = service.auto_paste_enabled();
        let auto_check_updates = settings.auto_check_updates;
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        let update_service = UpdateService::disabled(current_version.clone());
        let update_in_place_supported = update_service.supports_in_place_update();
        let capture_gate = CaptureGate::with_sequence(service.capture_sequence());
        capture_gate.set_paused(capture_paused);
        Self {
            service,
            view: ShellView {
                running: true,
                quick_picker_visible: false,
                quick_picker_empty: true,
                settings_visible: false,
                library_visible: false,
                capture_paused,
                auto_paste_enabled,
                auto_check_updates,
                current_version,
                update_state: UpdateState::Idle,
                update_in_place_supported,
                capabilities,
                ui,
                library: LibraryState::default(),
            },
            capture_gate,
            hotkey_registered,
            thumbnail_cache: None,
            thumbnail_keys: HashMap::new(),
            update_service,
        }
    }

    /// 注入在线更新端口（测试或原生入口替换默认禁用端口）
    pub fn with_update_port<U>(mut self, port: U) -> Self
    where
        U: UpdatePort + 'static,
    {
        self.update_service =
            UpdateService::current_platform(self.view.current_version.clone(), port);
        self.view.update_in_place_supported = self.update_service.supports_in_place_update();
        self.view.update_state = self.update_service.state().clone();
        self
    }

    /// 返回当前在线更新状态
    pub fn update_state(&self) -> &UpdateState {
        &self.view.update_state
    }

    /// 仅当 `auto_check_updates` 已开启时执行启动期更新检查
    pub fn maybe_check_updates_on_startup(&mut self) {
        if self
            .update_service
            .run_startup_check_if_enabled(self.view.auto_check_updates)
            .is_some()
        {
            self.sync_update_state();
        }
    }

    /// 设置是否在启动时自动检查更新并持久化
    pub fn set_auto_check_updates(&mut self, enabled: bool) -> Vec<UiEvent> {
        let events = self.service.set_auto_check_updates(enabled);
        self.view.auto_check_updates = enabled;
        self.apply_events(&events);
        events
    }

    /// 同步在线更新状态与本地化状态提示
    fn sync_update_state(&mut self) {
        self.view.update_state = self.update_service.state().clone();
        self.view.update_in_place_supported = self.update_service.supports_in_place_update();
        self.view.ui.status_message = Some(
            Localizer::new(self.view.ui.locale)
                .update_status_text(&self.view.update_state, self.view.update_in_place_supported),
        );
    }

    /// 注入异步缩略图缓存并返回更新后的常驻壳
    ///
    /// 缓存只保存已经通过应用服务敏感内容检查的内存派生数据，不写入历史文件
    ///
    /// @param cache 与缩略图后台 worker 共享的缓存
    /// @return 使用指定缩略图缓存的常驻壳
    pub fn with_thumbnail_cache(mut self, cache: ThumbnailCache) -> Self {
        self.thumbnail_cache = Some(cache);
        self
    }

    /// 恢复启动时已调度的历史缩略图缓存键
    ///
    /// @param keys 历史条目标识及其缩略图缓存键
    /// @return 使用指定缓存键的常驻壳
    pub fn with_thumbnail_keys<I>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = (i64, String)>,
    {
        self.thumbnail_keys = keys.into_iter().collect();
        self
    }

    /// 推进一轮有界缩略图恢复并同步新增缓存键
    ///
    /// 队列预算不足时静默返回空批次，待后续空闲 tick 或页面加载继续推进
    ///
    /// @return 本轮已调度条目的标识与缓存键
    pub fn advance_thumbnail_recovery(&mut self) -> Vec<(i64, String)> {
        if !self.view.running {
            return Vec::new();
        }
        let resumed = self.service.advance_thumbnail_recovery();
        for (id, key) in &resumed {
            self.thumbnail_keys.insert(*id, key.clone());
        }
        resumed
    }

    /// 判断应用服务是否仍有待推进的缩略图恢复工作
    ///
    /// @return 存在待恢复标识或仍在分页扫描时返回 `true`
    pub fn has_pending_thumbnail_recovery(&self) -> bool {
        self.service.has_pending_thumbnail_recovery()
    }

    /// 注入系统全局快捷键端口并返回更新后的常驻壳
    ///
    /// 端口在宿主线程创建后再注入，确保需要消息循环的平台注册管理器与 UI 线程一致
    ///
    /// @param hotkey 原生或测试快捷键端口
    /// @return 使用指定快捷键端口的常驻壳
    pub fn with_hotkey<H>(mut self, hotkey: H) -> Self
    where
        H: GlobalHotkeyPort + 'static,
    {
        self.service.set_hotkey(hotkey);
        self
    }

    /// 读取当前壳视图状态
    ///
    /// @return 面向 GPUI 视图层的状态快照
    pub fn view(&self) -> &ShellView {
        &self.view
    }

    /// 返回与采集线程共享的暂停门
    ///
    /// @return 可克隆到采集线程的暂停门句柄
    pub fn capture_gate(&self) -> CaptureGate {
        self.capture_gate.clone()
    }

    /// 读取指定历史条目的全部内容表示
    ///
    /// 读取失败时返回 `None`，避免原始存储错误或路径进入界面
    ///
    /// @param id 历史条目标识
    /// @return 条目存在且可读取时返回表示集合
    pub fn record_representations(&mut self, id: i64) -> Option<ClipboardRepresentations> {
        self.service
            .history_service()
            .representations(id)
            .ok()
            .flatten()
    }

    /// 读取视觉与交互状态
    ///
    /// @return 快速选择器及主题无障碍状态
    pub fn ui_state(&self) -> &UiState {
        &self.view.ui
    }

    /// 设置主题模式并立即持久化到应用设置
    ///
    /// @param mode 用户选择的主题模式
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_theme_mode(&mut self, mode: ThemeMode) -> Vec<UiEvent> {
        let events = self.service.set_theme_mode(settings_theme_mode(mode));
        self.view.ui.set_theme_mode(mode);
        self.apply_events(&events);
        events
    }

    /// 设置界面语言并立即持久化到应用设置
    ///
    /// @param locale 用户选择的界面语言
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_locale(&mut self, locale: Locale) -> Vec<UiEvent> {
        let events = self.service.set_locale(settings_locale(locale));
        self.view.ui.set_locale(locale);
        self.apply_events(&events);
        events
    }

    /// 设置是否减少动效并立即持久化到应用设置
    ///
    /// @param enabled `true` 表示关闭非必要过渡
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_reduced_motion(&mut self, enabled: bool) -> Vec<UiEvent> {
        let events = self.service.set_reduced_motion(enabled);
        self.view.ui.set_reduced_motion(enabled);
        self.apply_events(&events);
        events
    }

    /// 设置系统当前采用的明暗配色
    ///
    /// @param scheme 宿主窗口报告的系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        self.view.ui.set_system_scheme(scheme);
    }

    /// 设置写回后是否尝试自动粘贴并立即持久化到应用设置
    ///
    /// @param enabled `true` 表示启用自动粘贴
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_auto_paste_enabled(&mut self, enabled: bool) -> Vec<UiEvent> {
        let events = self.service.set_auto_paste_enabled(enabled);
        self.view.auto_paste_enabled = self.service.auto_paste_enabled();
        self.apply_events(&events);
        events
    }

    /// 执行一次历史保留维护并同步壳视图状态
    ///
    /// 清理产生的逐条删除事件会同步到 Picker、Library 及缩略图映射
    ///
    /// @return 应用服务产生的删除事件或脱敏错误事件
    pub fn handle_maintenance(&mut self) -> Vec<UiEvent> {
        let events = self.service.run_retention_maintenance();
        self.apply_events(&events);
        if events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. }))
        {
            self.refresh_current_search();
        }
        events
    }

    /// 处理后台剪切板观察结果并同步服务事件
    ///
    /// @param observation 平台观察线程投递的剪切板变化
    /// @return 应用服务产生的 UI 事件
    pub fn handle_capture(&mut self, observation: ClipboardObservation) -> Vec<UiEvent> {
        let events = self.service.capture(observation);
        self.finish_capture_events(events)
    }

    /// 处理带事件序号的系统剪切板观察结果并同步服务事件
    ///
    /// @param observation 平台观察线程投递的剪切板变化
    /// @param sequence 事件入队时读取的共享写回序号
    /// @return 应用服务产生的 UI 事件
    pub fn handle_capture_at(
        &mut self,
        observation: ClipboardObservation,
        sequence: u64,
    ) -> Vec<UiEvent> {
        self.handle_capture_at_with_revision(observation, sequence, None)
    }

    /// 处理带共享序号与平台精确版本的剪切板观察结果
    ///
    /// @param observation 平台观察线程投递的剪切板变化
    /// @param sequence 事件入队时读取的共享写回序号
    /// @param revision 平台消费变化时的精确变化版本
    /// @return 应用服务产生的 UI 事件
    pub fn handle_capture_at_with_revision(
        &mut self,
        observation: ClipboardObservation,
        sequence: u64,
        revision: Option<u64>,
    ) -> Vec<UiEvent> {
        let events = self
            .service
            .capture_at_with_revision(observation, sequence, revision);
        self.finish_capture_events(events)
    }

    /// 处理携带采集线程预计算结果的剪切板观察
    ///
    /// @param observation 平台观察线程投递的剪切板变化
    /// @param prepared 在采集线程完成的敏感扫描与摘要结果
    /// @param sequence 事件入队时读取的共享写回序号
    /// @param revision 平台消费变化时的精确变化版本
    /// @return 应用服务产生的 UI 事件
    pub fn handle_capture_prepared_at_with_revision(
        &mut self,
        observation: ClipboardObservation,
        prepared: PreparedCapture,
        sequence: u64,
        revision: Option<u64>,
    ) -> Vec<UiEvent> {
        let events = self.service.capture_prepared_at_with_revision(
            observation,
            prepared,
            sequence,
            revision,
        );
        self.finish_capture_events(events)
    }

    /// 同步一次采集产生的 UI 事件并刷新受影响的当前搜索页
    ///
    /// @param events 应用服务产生的 UI 事件
    /// @return 原样返回的 UI 事件
    fn finish_capture_events(&mut self, events: Vec<UiEvent>) -> Vec<UiEvent> {
        self.apply_events(&events);
        if events.iter().any(|event| {
            matches!(
                event,
                UiEvent::ClipboardAdded(_)
                    | UiEvent::ClipboardUpdated(_)
                    | UiEvent::ClipboardDeleted { .. }
            )
        }) {
            self.refresh_current_search();
        }
        events
    }

    /// 清除平台已消费变化但未产生观察时残留的自身写回抑制
    pub fn invalidate_suppressed_writeback(&mut self) {
        self.service.invalidate_suppressed_writeback();
    }

    /// 仅当平台事件不早于当前写回抑制时清除抑制
    ///
    /// @param sequence 平台消费变化时读取的共享写回序号
    pub fn invalidate_suppressed_writeback_for_event(&mut self, sequence: u64) {
        self.service
            .invalidate_suppressed_writeback_for_event(sequence);
    }

    /// 按共享序号与平台精确版本失效自身写回抑制
    ///
    /// @param sequence 平台消费变化时读取的共享序号
    /// @param revision 平台消费变化时的精确变化版本
    pub fn invalidate_suppressed_writeback_for_event_revision(
        &mut self,
        sequence: u64,
        revision: Option<u64>,
    ) {
        self.service
            .invalidate_suppressed_writeback_for_event_revision(sequence, revision);
    }

    /// 构造当前 Library 搜索与筛选条件的检索命令
    fn library_search_command(&self) -> UiCommand {
        search_command_with_filters(
            self.view.library.search_text.clone(),
            0,
            u32::MAX,
            self.view.library.kind_filter,
            self.view.library.pinned_filter,
        )
    }

    /// 在采集或保留清理改变历史后刷新当前页面，避免界面残留已删除的旧条目
    fn refresh_current_search(&mut self) {
        let command = if self.view.library_visible {
            self.library_search_command()
        } else {
            // 保留选择器已加载的窗口大小，避免后台采集把已翻过的结果页缩回首页
            let loaded = self.view.ui.picker.results.len().max(100) as u32;
            search_command(self.view.ui.picker.search_text.clone(), 0, loaded)
        };
        let events = self.service.handle(command);
        self.apply_events(&events);
    }

    /// 重新读取平台能力并同步到当前壳视图
    ///
    /// 只在用户明确打开界面或操作快捷键时调用，避免空闲轮询反复执行昂贵的平台探测
    fn refresh_capabilities(&mut self) {
        self.view.capabilities = self.service.capabilities();
    }

    /// 执行一次显式 Quick Picker 唤起并记录当前前台目标
    ///
    /// 即使选择器逻辑上已经可见，也会重置搜索焦点并重新捕获目标，避免窗口激活后沿用旧目标
    ///
    /// @return 前台捕获与搜索刷新产生的事件
    fn open_quick_picker_explicitly(&mut self) -> Vec<UiEvent> {
        // 已锁定的可见选择器保持当前搜索内容与原前台目标，避免重复打开改写目标
        if self.view.quick_picker_visible
            && !self.view.library_visible
            && !self.view.settings_visible
            && self.view.ui.picker.is_locked()
        {
            return Vec::new();
        }
        let mut events = self.cancel_clear_all_confirmation();
        self.view.quick_picker_visible = true;
        self.view.settings_visible = false;
        self.view.library_visible = false;
        self.view.ui.open_picker();
        events.extend(self.service.open_picker());
        events.extend(self.service.handle(search_command(String::new(), 0, 100)));
        self.apply_events(&events);
        self.refresh_capabilities();
        events
    }

    /// 返回已经生成且仍对应历史条目的缩略图
    ///
    /// @return 按历史条目标识索引的缩略图派生数据
    pub fn thumbnail_artifacts(&self) -> HashMap<i64, ThumbnailArtifact> {
        let Some(cache) = &self.thumbnail_cache else {
            return HashMap::new();
        };
        self.thumbnail_keys
            .iter()
            .filter_map(|(id, key)| cache.get(key).map(|artifact| (*id, artifact)))
            .collect()
    }

    /// 返回缩略图缓存的变更版本号
    ///
    /// @return 每次后台写入缩略图后递增的版本号，没有缓存时返回零
    pub fn thumbnail_revision(&self) -> u64 {
        self.thumbnail_cache
            .as_ref()
            .map(ThumbnailCache::revision)
            .unwrap_or(0)
    }

    /// 处理全局快捷键或选择器键盘输入
    ///
    /// @param input 壳输入事件
    /// @return 应用服务产生的 UI 事件
    pub fn handle_input(&mut self, input: ShellInput) -> Vec<UiEvent> {
        if !self.view.running {
            return Vec::new();
        }
        match input {
            ShellInput::GlobalHotkey => {
                if !self.hotkey_registered {
                    let shortcut = resident_support::preferred_startup_hotkey(
                        self.service.startup_hotkey(),
                        DEFAULT_GLOBAL_HOTKEY,
                    );
                    let registration = self.service.register_global_hotkey(&shortcut);
                    self.apply_events(&registration);
                    let Some(registered) = self.service.registered_hotkey().map(str::to_owned)
                    else {
                        return registration;
                    };
                    self.hotkey_registered = true;
                    self.view.ui.registered_hotkey = registered;
                    let mut events = registration;
                    events.extend(self.open_quick_picker_explicitly());
                    return events;
                }
                self.open_quick_picker_explicitly()
            }
            ShellInput::Escape => {
                if self.view.ui.hotkey_input_active {
                    self.view.ui.cancel_hotkey_input();
                    return Vec::new();
                }
                if self.view.ui.ignored_source_app_input_active {
                    self.view.ui.cancel_ignored_source_app_input();
                    return Vec::new();
                }
                if self.view.settings_visible {
                    let events = self.cancel_clear_all_confirmation();
                    self.service.cancel_pending_foreground_restore();
                    self.view.settings_visible = false;
                    return events;
                }
                if self.view.library_visible {
                    if self.view.library.clear_all_confirmation_pending
                        || self.service.clear_all_confirmation_pending()
                    {
                        return self.cancel_clear_all_confirmation();
                    }
                    // 关闭 Library 不恢复原前台，但必须取消挂起选择避免迟到粘贴
                    self.service.cancel_pending_foreground_restore();
                    self.view.library_visible = false;
                    self.view.library.clear_selection();
                    return Vec::new();
                }
                if !self.view.quick_picker_visible {
                    return Vec::new();
                }
                self.close_quick_picker()
            }
            ShellInput::ToggleQuickPickerLock => {
                if !self.view.quick_picker_visible
                    || self.view.library_visible
                    || self.view.settings_visible
                {
                    return Vec::new();
                }
                let action = self.view.ui.handle_key(KeyInput::ToggleLock);
                self.apply_picker_action(action)
            }
            ShellInput::WindowDeactivated => {
                if !self.view.quick_picker_visible
                    || self.view.library_visible
                    || self.view.settings_visible
                {
                    return Vec::new();
                }
                if self.view.ui.picker.is_locked() {
                    return Vec::new();
                }
                self.close_quick_picker()
            }
            ShellInput::Key(key) => self.handle_picker_key(key),
            ShellInput::Pointer(pointer) => self.handle_picker_pointer(pointer),
            ShellInput::TextInput(text) => {
                if self.view.ui.hotkey_input_active {
                    self.view.ui.hotkey_draft = text;
                    return Vec::new();
                }
                if self.view.ui.ignored_source_app_input_active {
                    self.view.ui.ignored_source_app_draft = text;
                    return Vec::new();
                }
                self.view.ui.set_search_text(text.clone());
                self.view.library.set_search_text(text.clone());
                let command = if self.view.library_visible {
                    self.library_search_command()
                } else {
                    search_command(text, 0, 100)
                };
                let events = self.service.handle(command);
                self.apply_events(&events);
                events
            }
        }
    }

    /// 关闭快速选择器并走统一的原前台恢复路径
    ///
    /// 无论恢复是否成功都先隐藏选择器并清空锁与预览状态，恢复失败只产生稳定错误事件
    ///
    /// @return 应用服务返回的关闭与恢复事件
    fn close_quick_picker(&mut self) -> Vec<UiEvent> {
        if !self.view.quick_picker_visible {
            return Vec::new();
        }
        let mut events = self.cancel_clear_all_confirmation();
        self.view.quick_picker_visible = false;
        self.view.ui.close_picker();
        events.extend(self.service.handle(UiCommand::ClosePicker));
        self.apply_events(&events);
        events
    }

    /// 处理快速选择器键盘输入并映射到应用服务命令
    ///
    /// @param key 键盘输入
    /// @return 应用服务产生的 UI 事件
    fn handle_picker_key(&mut self, key: KeyInput) -> Vec<UiEvent> {
        if self.view.settings_visible {
            return self.handle_settings_key(key);
        }
        if self.view.library_visible {
            if let Some(events) = self.handle_library_key(key) {
                return events;
            }
        }
        let action = self.view.ui.handle_key(key);
        self.apply_picker_action(action)
    }

    /// 处理设置页的键盘导航和激活
    ///
    /// @param key 键盘输入
    /// @return 设置命令产生的事件
    fn handle_settings_key(&mut self, key: KeyInput) -> Vec<UiEvent> {
        if self.view.ui.hotkey_input_active {
            return match key {
                KeyInput::Escape => {
                    self.view.ui.cancel_hotkey_input();
                    Vec::new()
                }
                KeyInput::Enter => self.handle_tray(TrayCommand::ConfigureHotkey {
                    shortcut: self.view.ui.hotkey_draft.clone(),
                }),
                _ => Vec::new(),
            };
        }
        if self.view.ui.ignored_source_app_input_active {
            return match key {
                KeyInput::Escape => {
                    self.view.ui.cancel_ignored_source_app_input();
                    Vec::new()
                }
                KeyInput::Enter => self.handle_tray(TrayCommand::SetSourceAppIgnored {
                    process_name: self.view.ui.ignored_source_app_draft.clone(),
                    ignored: true,
                }),
                _ => Vec::new(),
            };
        }
        match key {
            KeyInput::ArrowDown | KeyInput::Tab => {
                self.view.ui.cycle_settings_focus(1, SETTINGS_ACTIONS.len());
                Vec::new()
            }
            KeyInput::ArrowUp | KeyInput::ShiftTab => {
                self.view
                    .ui
                    .cycle_settings_focus(-1, SETTINGS_ACTIONS.len());
                Vec::new()
            }
            KeyInput::Enter | KeyInput::Space => {
                let index = self
                    .view
                    .ui
                    .settings_focus_index
                    .min(SETTINGS_ACTIONS.len() - 1);
                let command = SETTINGS_ACTIONS[index].command(&self.view);
                self.handle_tray(command)
            }
            KeyInput::Escape => self.handle_input(ShellInput::Escape),
            _ => Vec::new(),
        }
    }

    /// 处理 Library 页面专属的键盘维护和选择动作
    ///
    /// @param key 键盘输入
    /// @return 已由 Library 消费时返回事件，否则返回 `None`
    fn handle_library_key(&mut self, key: KeyInput) -> Option<Vec<UiEvent>> {
        let current_focus = self.view.ui.focus();
        let focused_index = match current_focus {
            FocusTarget::Result(index) => Some(index),
            FocusTarget::LibraryAction(action) => action.row_index(),
            _ => None,
        };
        let focused_id = focused_index
            .and_then(|index| self.view.library.results.get(index))
            .map(|record| record.id);
        match key {
            KeyInput::Enter | KeyInput::ShiftEnter => {
                if let FocusTarget::LibraryAction(action) = current_focus {
                    return Some(self.activate_library_action(action));
                }
                let id = focused_id?;
                let mode = if matches!(key, KeyInput::ShiftEnter) {
                    PasteMode::PlainText
                } else {
                    PasteMode::Default
                };
                let events = self.service.handle(UiCommand::Select { id, mode });
                Some(self.finish_selection_response(events, id))
            }
            KeyInput::TogglePinned => {
                let id = focused_id?;
                let events = self.service.handle(UiCommand::TogglePinned { id });
                self.apply_events(&events);
                Some(events)
            }
            KeyInput::Delete => {
                let events = if self.view.library.selected_ids.is_empty() {
                    let id = focused_id?;
                    self.service.handle(UiCommand::Delete { id })
                } else {
                    self.service.handle(UiCommand::DeleteMany {
                        ids: self.view.library.selected_ids.clone(),
                    })
                };
                self.apply_events(&events);
                Some(events)
            }
            KeyInput::ArrowUp | KeyInput::ArrowDown
                if matches!(current_focus, FocusTarget::LibraryAction(_)) =>
            {
                let delta = if matches!(key, KeyInput::ArrowDown) {
                    1
                } else {
                    -1
                };
                self.view
                    .ui
                    .move_library_row_action(delta, self.view.library.results.len());
                Some(Vec::new())
            }
            KeyInput::UndoDelete => {
                let action = self.view.ui.handle_key(KeyInput::UndoDelete);
                if matches!(action, PickerAction::UndoDelete) {
                    Some(self.undo_delete())
                } else {
                    Some(Vec::new())
                }
            }
            KeyInput::Space | KeyInput::ShiftSpace => {
                if let FocusTarget::LibraryAction(action) = current_focus {
                    return Some(self.activate_library_action(action));
                }
                let id = focused_id?;
                self.view.library.toggle_selected(id);
                Some(Vec::new())
            }
            KeyInput::Tab => {
                self.reconcile_library_focus();
                let result_count = self.view.library.results.len();
                let undo_available = self.view.ui.picker.delete_undo_available;
                let confirmation_pending = self.view.library.clear_all_confirmation_pending;
                self.view.ui.cycle_library_focus(
                    1,
                    result_count,
                    undo_available,
                    confirmation_pending,
                );
                Some(Vec::new())
            }
            KeyInput::ShiftTab => {
                self.reconcile_library_focus();
                let result_count = self.view.library.results.len();
                let undo_available = self.view.ui.picker.delete_undo_available;
                let confirmation_pending = self.view.library.clear_all_confirmation_pending;
                self.view.ui.cycle_library_focus(
                    -1,
                    result_count,
                    undo_available,
                    confirmation_pending,
                );
                Some(Vec::new())
            }
            KeyInput::ToggleLock => Some(Vec::new()),
            KeyInput::Escape => Some(self.handle_input(ShellInput::Escape)),
            _ => None,
        }
    }

    /// 激活当前获得焦点的 Library 维护动作并校正随后失效的焦点
    ///
    /// 行级与撤销动作复用鼠标维护路径，工具栏与确认层动作复用托盘命令路径
    ///
    /// @param action 需要激活的维护动作
    /// @return 应用服务产生的事件
    fn activate_library_action(&mut self, action: LibraryActionTarget) -> Vec<UiEvent> {
        let events = match action {
            LibraryActionTarget::ToggleSelection { index } => {
                self.handle_picker_pointer(PointerInput::ToggleSelection { index })
            }
            LibraryActionTarget::TogglePinned { index } => {
                self.handle_picker_pointer(PointerInput::TogglePinned { index })
            }
            LibraryActionTarget::DeleteResult { index } => {
                self.handle_picker_pointer(PointerInput::DeleteResult { index })
            }
            LibraryActionTarget::IgnoreSource { index } => {
                self.handle_picker_pointer(PointerInput::IgnoreSource { index })
            }
            LibraryActionTarget::DeleteSelected => {
                self.handle_picker_pointer(PointerInput::DeleteSelected)
            }
            LibraryActionTarget::UndoDelete => self.handle_picker_pointer(PointerInput::UndoDelete),
            LibraryActionTarget::ClearHistory => self.handle_tray(TrayCommand::ClearHistory),
            LibraryActionTarget::ClearAll => self.handle_tray(TrayCommand::RequestClearAll),
            LibraryActionTarget::ConfirmClearAll => self.handle_tray(TrayCommand::ConfirmClearAll),
            LibraryActionTarget::CancelClearAll => self.handle_tray(TrayCommand::CancelClearAll),
            LibraryActionTarget::Close => self.handle_picker_pointer(PointerInput::CloseClicked),
        };
        self.reconcile_library_focus();
        events
    }

    /// 将越界结果、已删除行或已消失的维护按钮焦点迁移到有效目标
    fn reconcile_library_focus(&mut self) {
        if !self.view.library_visible {
            return;
        }
        let result_count = self.view.library.results.len();
        let active_row = self.view.ui.library_focus_row();
        let undo_available = self.view.ui.picker.delete_undo_available;
        let confirmation_pending = self.view.library.clear_all_confirmation_pending;
        let current = self.view.ui.focus();
        let fallback_result = |preferred: usize| {
            if result_count == 0 {
                FocusTarget::Search
            } else {
                FocusTarget::Result(preferred.min(result_count - 1))
            }
        };
        let next = match current {
            FocusTarget::Result(index) if index >= result_count => fallback_result(index),
            FocusTarget::LibraryAction(action) => match action {
                LibraryActionTarget::UndoDelete if !undo_available => fallback_result(active_row),
                LibraryActionTarget::ConfirmClearAll | LibraryActionTarget::CancelClearAll
                    if !confirmation_pending =>
                {
                    fallback_result(active_row)
                }
                _ => match action.row_index() {
                    Some(index) if index >= result_count => {
                        if result_count == 0 {
                            FocusTarget::Search
                        } else {
                            let clamped = index.min(result_count - 1);
                            FocusTarget::LibraryAction(
                                action
                                    .at_row(clamped)
                                    .expect("行级维护动作应可迁移到有效结果"),
                            )
                        }
                    }
                    _ => current,
                },
            },
            _ => current,
        };
        if next != current {
            self.view.ui.set_library_focus(next);
        }
    }

    /// 处理快速选择器鼠标输入并映射到应用服务命令
    ///
    /// @param pointer 鼠标输入
    /// @return 应用服务产生的 UI 事件
    fn handle_picker_pointer(&mut self, pointer: PointerInput) -> Vec<UiEvent> {
        if self.view.library_visible {
            match pointer {
                PointerInput::SelectResult { index } => {
                    let Some(record) = self.view.library.results.get(index) else {
                        return Vec::new();
                    };
                    let id = record.id;
                    let events = self.service.handle(UiCommand::Select {
                        id,
                        mode: PasteMode::Default,
                    });
                    return self.finish_selection_response(events, id);
                }
                PointerInput::TogglePinned { index } => {
                    let Some(record) = self.view.library.results.get(index) else {
                        return Vec::new();
                    };
                    let events = self
                        .service
                        .handle(UiCommand::TogglePinned { id: record.id });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::DeleteResult { index } => {
                    let Some(record) = self.view.library.results.get(index) else {
                        return Vec::new();
                    };
                    let events = self.service.handle(UiCommand::Delete { id: record.id });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::ToggleSelection { index } => {
                    if let Some(record) = self.view.library.results.get(index) {
                        self.view.library.toggle_selected(record.id);
                    }
                    return Vec::new();
                }
                PointerInput::DeleteSelected => {
                    let ids = self.view.library.selected_ids.clone();
                    if ids.is_empty() {
                        return Vec::new();
                    }
                    let events = self.service.handle(UiCommand::DeleteMany { ids });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::UndoDelete => {
                    if !self.view.ui.picker.delete_undo_available {
                        return Vec::new();
                    }
                    return self.undo_delete();
                }
                PointerInput::IgnoreSource { index } => {
                    let process_name = self
                        .view
                        .library
                        .results
                        .get(index)
                        .and_then(|record| record.source_app.as_ref())
                        .map(|source| source.process_name.clone());
                    let Some(process_name) = process_name else {
                        return Vec::new();
                    };
                    let events = self.service.handle(UiCommand::SetSourceAppIgnored {
                        process_name,
                        ignored: true,
                    });
                    self.apply_events(&events);
                    return events;
                }
                PointerInput::SetLibraryKindFilter(kind) => {
                    self.view.library.set_kind_filter(kind);
                    let events = self.service.handle(self.library_search_command());
                    self.apply_events(&events);
                    self.reconcile_library_focus();
                    return events;
                }
                PointerInput::SetLibraryPinnedFilter(filter) => {
                    self.view.library.set_pinned_filter(filter);
                    let events = self.service.handle(self.library_search_command());
                    self.apply_events(&events);
                    self.reconcile_library_focus();
                    return events;
                }
                PointerInput::ResetLibraryFilters => {
                    self.view.library.reset_filters();
                    self.view.ui.set_search_text(String::new());
                    let events = self.service.handle(self.library_search_command());
                    self.apply_events(&events);
                    self.reconcile_library_focus();
                    return events;
                }
                PointerInput::CloseClicked => {
                    let events = self.cancel_clear_all_confirmation();
                    self.service.cancel_pending_foreground_restore();
                    self.view.library_visible = false;
                    self.view.library.clear_selection();
                    return events;
                }
                PointerInput::ToggleLock => return Vec::new(),
                _ => {}
            }
        }
        let action = self.view.ui.handle_pointer(pointer);
        self.apply_picker_action(action)
    }

    /// 执行交互状态层产生的动作
    ///
    /// @param action 键盘或鼠标产生的动作
    /// @return 应用服务产生的 UI 事件
    fn apply_picker_action(&mut self, action: PickerAction) -> Vec<UiEvent> {
        match action {
            PickerAction::Noop | PickerAction::FocusChanged(_) => Vec::new(),
            PickerAction::ToggleLock { .. } => Vec::new(),
            PickerAction::LoadMore { offset } => {
                // 按服务层给出的偏移只取一页，避免每页都从零重复检索已加载结果
                let events = self.service.handle(search_command(
                    self.view.ui.picker.search_text.clone(),
                    offset,
                    100,
                ));
                for event in &events {
                    match event {
                        UiEvent::SearchPage(page) => self.view.ui.picker.append_search_page(page),
                        // 非分页事件仍走统一路径，错误提示与状态同步保持原行为
                        other => self.apply_events(std::slice::from_ref(other)),
                    }
                }
                self.view.quick_picker_empty = self.view.ui.picker.results.is_empty();
                if events
                    .iter()
                    .any(|event| matches!(event, UiEvent::SearchPage(_)))
                {
                    let _ = self.advance_thumbnail_recovery();
                }
                events
            }
            PickerAction::Close => self.handle_input(ShellInput::Escape),
            PickerAction::Select { id, mode } => {
                let events = self.service.handle(UiCommand::Select { id, mode });
                self.finish_selection_response(events, id)
            }
            PickerAction::TogglePinned { id } => {
                let events = self.service.handle(UiCommand::TogglePinned { id });
                self.apply_events(&events);
                events
            }
            PickerAction::Delete { id } => {
                let events = self.service.handle(UiCommand::Delete { id });
                self.apply_events(&events);
                events
            }
            PickerAction::UndoDelete => self.undo_delete(),
        }
    }

    /// 执行最近一次删除撤销并同步界面
    ///
    /// @return 应用服务产生的恢复与状态事件
    fn undo_delete(&mut self) -> Vec<UiEvent> {
        let events = self.service.handle(UiCommand::UndoDelete);
        self.apply_events(&events);
        events
    }

    /// 取消等待确认的清空全部历史并同步界面与核心状态
    ///
    /// @return 取消清空确认产生的事件，未处于确认态时返回空列表
    fn cancel_clear_all_confirmation(&mut self) -> Vec<UiEvent> {
        let confirmation_pending = self.view.library.clear_all_confirmation_pending
            || self.service.clear_all_confirmation_pending();
        self.view.library.clear_all_confirmation_pending = false;
        if !confirmation_pending {
            return Vec::new();
        }
        let events = self.service.handle(UiCommand::CancelClearAll);
        self.apply_events(&events);
        events
    }

    /// 判断是否存在等待后续回合完成的原前台恢复
    ///
    /// @return 存在挂起恢复时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn has_pending_foreground_restore(&self) -> bool {
        self.service.has_pending_foreground_restore()
    }

    /// 返回正在等待恢复完成的已选择条目标识
    ///
    /// @return 挂起的是条目选择时返回条目标识，关闭流程返回 `None`
    fn pending_selection_id(&self) -> Option<i64> {
        self.service.pending_selection_id()
    }

    /// 返回挂起恢复对应的顶层主循环驱动请求
    ///
    /// @return 存在挂起恢复且端口需要驱动主循环时返回请求，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn pending_foreground_restore_drive(&self) -> Option<PendingForegroundRestoreDrive> {
        self.service.pending_foreground_restore_drive()
    }

    /// 记录顶层主循环驱动结果并同步最终错误事件
    ///
    /// @param generation 驱动请求对应的挂起恢复代次
    /// @param result 顶层驱动器返回的结果
    /// @return 驱动失败结束挂起恢复时返回最终事件，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn apply_foreground_restore_drive_result(
        &mut self,
        generation: u64,
        result: Result<(), PortError>,
    ) -> Option<Vec<UiEvent>> {
        let pending_id = self.service.pending_selection_id();
        let mut events = self
            .service
            .apply_foreground_restore_drive_result(generation, result)?;
        self.apply_events(&events);
        if let Some(id) = pending_id {
            // 挂起选择只会登记在写回完成之后，因此驱动失败收尾仍具备写回确认
            let cancel_events = self.finish_picker_selection(&events, id, true);
            events.extend(cancel_events);
        }
        Some(events)
    }

    /// 轮询挂起的前台恢复并同步完成或失败事件
    ///
    /// @return 本轮完成挂起恢复时返回最终事件（可能为空），仍在等待或没有挂起时返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn poll_pending_foreground_restore(&mut self) -> Option<Vec<UiEvent>> {
        match self.service.poll_pending_foreground_restore() {
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id,
                events,
            }) => {
                let mut events = events;
                self.apply_events(&events);
                if let Some(id) = selected_id {
                    // 只有写回成功的选择才会登记挂起恢复，完成或失败收尾均沿用该确认
                    let cancel_events = self.finish_picker_selection(&events, id, true);
                    events.extend(cancel_events);
                }
                Some(events)
            }
            Some(PendingForegroundRestoreOutcome::Pending) | None => None,
        }
    }

    /// 统一处理一次条目选择响应并在恢复挂起时延后界面收尾
    ///
    /// 挂起恢复完成后由轮询结果决定隐藏选择器或保留失败提示，避免等待期间提前收尾
    ///
    /// @param events 应用服务返回的选择事件
    /// @param id 用户选择的条目标识
    /// @return 原样返回选择事件
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn finish_selection_response(&mut self, mut events: Vec<UiEvent>, id: i64) -> Vec<UiEvent> {
        self.apply_events(&events);
        if !self.service.has_pending_foreground_restore() {
            let writeback_confirmed = events.iter().any(|event| {
                matches!(
                    event,
                    UiEvent::ClipboardWriteCompleted { id: completed_id } if *completed_id == id
                )
            });
            let cancel_events = self.finish_picker_selection(&events, id, writeback_confirmed);
            events.extend(cancel_events);
        }
        events
    }

    /// 完成一次条目选择后的壳界面收尾
    ///
    /// 写回未确认时保留发起选择的原表面与界面状态；
    /// 写回成功但前台恢复或自动粘贴失败时保留或重新显示快速选择器，让失败提示和焦点可见；
    /// 写回成功且没有选择失败事件时保持原有行为，隐藏选择器与 Library
    ///
    /// @param events 本次选择产生的应用服务事件
    /// @param selected_id 用户选择的条目标识
    /// @param writeback_confirmed 是否已获得该条目的剪切板写回成功确认
    /// @return 收尾时取消未完成清空确认产生的附加事件
    fn finish_picker_selection(
        &mut self,
        events: &[UiEvent],
        selected_id: i64,
        writeback_confirmed: bool,
    ) -> Vec<UiEvent> {
        if !writeback_confirmed {
            return Vec::new();
        }
        let selection_failed = events.iter().any(|event| {
            matches!(event, UiEvent::PasteFailed { id, .. } if *id == selected_id)
                || matches!(
                    event,
                    UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::ForegroundRestoreFailed
                )
        });
        let cancel_events = self.cancel_clear_all_confirmation();
        let picker_locked = self.view.ui.picker.is_locked();
        if !selection_failed {
            self.view.quick_picker_visible = false;
            self.view.library_visible = false;
            self.view.ui.close_picker();
            return cancel_events;
        }

        self.view.library_visible = false;
        self.view.quick_picker_visible = true;
        self.view.ui.close_picker();
        self.view.ui.set_picker_locked(picker_locked);
        // 选择流程失败时原前台应用可能已抢走焦点，刷新当前页让最近使用排序与状态立即可见
        self.refresh_current_search();
        self.view.quick_picker_empty = self.view.ui.picker.results.is_empty();

        // 关闭预览状态后重新校正焦点，避免停留在不可见的预览区或已越界的结果索引
        let results = &self.view.ui.picker.results;
        let selected_index = results.iter().position(|record| record.id == selected_id);
        let focused = match self.view.ui.picker.focused {
            FocusTarget::Search => FocusTarget::Search,
            FocusTarget::Lock => FocusTarget::Lock,
            FocusTarget::Result(_) if results.is_empty() => FocusTarget::Search,
            FocusTarget::Result(index) => {
                FocusTarget::Result(selected_index.unwrap_or(index.min(results.len() - 1)))
            }
            FocusTarget::Preview | FocusTarget::LibraryAction(_) => selected_index
                .or_else(|| (!results.is_empty()).then_some(0))
                .map(FocusTarget::Result)
                .unwrap_or(FocusTarget::Search),
        };
        self.view.ui.picker.focused = focused;
        self.view.ui.picker.focus_visible = true;
        cancel_events
    }

    /// 处理托盘菜单命令
    ///
    /// @param command 托盘命令
    /// @return 应用服务产生的 UI 事件
    pub fn handle_tray(&mut self, command: TrayCommand) -> Vec<UiEvent> {
        match command {
            TrayCommand::OpenHistory => self.open_quick_picker_explicitly(),
            TrayCommand::OpenLibrary => {
                let mut events = self.cancel_clear_all_confirmation();
                events.extend(self.service.open_picker());
                self.view.library_visible = true;
                self.view.quick_picker_visible = false;
                self.view.settings_visible = false;
                self.view.ui.set_picker_locked(false);
                self.view.ui.reset_library_focus();
                self.view.library.clear_selection();
                events.extend(self.service.handle(self.library_search_command()));
                self.apply_events(&events);
                self.refresh_capabilities();
                events
            }
            TrayCommand::PauseCapture => {
                let events = self.service.handle(UiCommand::PauseCapture {
                    paused: !self.view.capture_paused,
                });
                self.apply_events(&events);
                events
            }
            TrayCommand::OpenSettings => {
                let events = self.cancel_clear_all_confirmation();
                self.service.cancel_pending_foreground_restore();
                self.view.settings_visible = true;
                self.view.quick_picker_visible = false;
                self.view.library_visible = false;
                self.view.ui.set_picker_locked(false);
                if matches!(self.view.ui.focus(), FocusTarget::Lock) {
                    self.view.ui.picker.focused = FocusTarget::Search;
                }
                self.view.ui.settings_focus_index = 0;
                self.refresh_capabilities();
                events
            }
            TrayCommand::SetAutoPaste { enabled } => self.set_auto_paste_enabled(enabled),
            TrayCommand::SetTheme(mode) => self.set_theme_mode(mode),
            TrayCommand::SetLocale(locale) => self.set_locale(locale),
            TrayCommand::SetReducedMotion { enabled } => self.set_reduced_motion(enabled),
            TrayCommand::BeginHotkeyInput => {
                let current = self
                    .service
                    .registered_hotkey()
                    .unwrap_or_default()
                    .to_owned();
                self.view.settings_visible = true;
                self.view.ui.begin_hotkey_input(current);
                Vec::new()
            }
            TrayCommand::ConfigureHotkey { shortcut } => {
                let requested = shortcut.trim();
                let events = self.service.replace_global_hotkey(requested);
                self.apply_events(&events);
                self.refresh_capabilities();
                let registered_hotkey = self.service.registered_hotkey().map(str::to_owned);
                if registered_hotkey.as_deref() != Some(requested) {
                    self.hotkey_registered = registered_hotkey.is_some();
                    self.view.ui.registered_hotkey = registered_hotkey.unwrap_or_default();
                    return events;
                }
                self.hotkey_registered = true;
                if events
                    .iter()
                    .any(|event| matches!(event, UiEvent::Error { .. }))
                {
                    // 注册已成功但持久化失败时结束录入并保留脱敏错误提示
                    self.view.ui.registered_hotkey = requested.to_owned();
                    self.view.ui.hotkey_input_active = false;
                    self.view.ui.hotkey_draft.clear();
                    return events;
                }
                self.view.ui.finish_hotkey_input(requested);
                events
            }
            TrayCommand::BeginIgnoredSourceAppInput => {
                self.view.settings_visible = true;
                self.view.ui.begin_ignored_source_app_input();
                Vec::new()
            }
            TrayCommand::SetSourceAppIgnored {
                process_name,
                ignored,
            } => {
                let events = self.service.handle(UiCommand::SetSourceAppIgnored {
                    process_name,
                    ignored,
                });
                self.apply_events(&events);
                let has_error = events
                    .iter()
                    .any(|event| matches!(event, UiEvent::Error { .. }));
                if ignored && !has_error {
                    self.view.ui.finish_ignored_source_app_input();
                }
                events
            }
            TrayCommand::ClearHistory => {
                let events = self.service.handle(UiCommand::ClearHistory);
                self.apply_events(&events);
                events
            }
            TrayCommand::RequestClearAll => {
                let events = self.service.handle(UiCommand::ClearAll);
                self.apply_events(&events);
                events
            }
            TrayCommand::ConfirmClearAll => {
                let events = self.service.handle(UiCommand::ConfirmClearAll);
                self.apply_events(&events);
                if !events
                    .iter()
                    .any(|event| matches!(event, UiEvent::Error { .. }))
                {
                    self.view.library.clear_all_confirmation_pending = false;
                }
                events
            }
            TrayCommand::CancelClearAll => {
                let events = self.service.handle(UiCommand::CancelClearAll);
                self.apply_events(&events);
                events
            }
            TrayCommand::CheckForUpdates => {
                let events = self.handle_tray(TrayCommand::OpenSettings);
                self.update_service.check_for_updates();
                self.sync_update_state();
                events
            }
            TrayCommand::DownloadAndUpdate => {
                self.update_service.download_and_apply();
                self.sync_update_state();
                if matches!(self.update_service.state(), UpdateState::Applying { .. }) {
                    return self.begin_graceful_exit();
                }
                Vec::new()
            }
            TrayCommand::SetAutoCheckUpdates { enabled } => self.set_auto_check_updates(enabled),
            TrayCommand::Quit => self.begin_graceful_exit(),
        }
    }

    /// 清理瞬态会话状态并标记壳准备优雅退出
    fn begin_graceful_exit(&mut self) -> Vec<UiEvent> {
        let mut events = self.cancel_clear_all_confirmation();
        self.service.cancel_pending_foreground_restore();
        self.view.running = false;
        self.view.quick_picker_visible = false;
        self.view.settings_visible = false;
        self.view.library_visible = false;
        self.view.ui.set_picker_locked(false);
        if self.service.discard_delete_undo() {
            events.push(UiEvent::DeleteUndoUnavailable);
        }
        self.apply_events(&events);
        events
    }

    /// 将应用服务事件同步到壳视图状态
    ///
    /// @param events 应用服务产生的事件
    fn apply_events(&mut self, events: &[UiEvent]) {
        let refresh_after_undo = events
            .iter()
            .any(|event| matches!(event, UiEvent::DeleteUndoCompleted { .. }));
        let has_search_page = events
            .iter()
            .any(|event| matches!(event, UiEvent::SearchPage(_)));
        for event in events {
            if let UiEvent::ClipboardDeleted { id } = event {
                self.remove_thumbnail_key(*id);
            }
            if let UiEvent::ClipboardAdded(record)
            | UiEvent::ClipboardUpdated(record)
            | UiEvent::ClipboardRestored(record) = event
            {
                self.sync_thumbnail_key_from_service(record.id);
            }
            if let UiEvent::CaptureStateChanged { paused } = event {
                self.view.capture_paused = *paused;
                self.capture_gate.set_paused(*paused);
            }
            if let UiEvent::SearchPage(page) = event {
                self.view.quick_picker_empty = page.items.is_empty();
                // 无过滤且结果页已覆盖全部历史时，可以安全移除已清理条目的缩略图映射
                let unfiltered = if self.view.library_visible {
                    self.view.library.search_text.is_empty()
                        && !self.view.library.has_active_filters()
                } else {
                    self.view.ui.picker.search_text.is_empty()
                };
                if unfiltered && page.total as usize <= page.items.len() {
                    let live_ids = page
                        .items
                        .iter()
                        .map(|record| record.id)
                        .collect::<HashSet<_>>();
                    let mut removed_keys = HashSet::new();
                    self.thumbnail_keys.retain(|id, key| {
                        let keep = live_ids.contains(id);
                        if !keep {
                            removed_keys.insert(key.clone());
                        }
                        keep
                    });
                    if let Some(cache) = &self.thumbnail_cache {
                        for key in removed_keys {
                            if !self
                                .thumbnail_keys
                                .values()
                                .any(|retained| retained == &key)
                            {
                                cache.remove(&key);
                            }
                        }
                    }
                }
            }
            self.view.ui.apply_event(event);
            self.view.library.apply_event(event);
        }
        if refresh_after_undo {
            self.refresh_current_search();
        }
        if self.view.library_visible {
            self.reconcile_library_focus();
        }
        if has_search_page && !refresh_after_undo {
            let _ = self.advance_thumbnail_recovery();
        }
    }

    /// 从应用服务读取指定条目的当前缩略图缓存键并同步到壳映射
    ///
    /// @param id 历史条目标识
    fn sync_thumbnail_key_from_service(&mut self, id: i64) {
        let key = self.service.thumbnail_key(id).map(str::to_owned);
        let Some(key) = key else {
            self.remove_thumbnail_key(id);
            return;
        };
        let Some(previous) = self.thumbnail_keys.insert(id, key.clone()) else {
            return;
        };
        if previous == key
            || self
                .thumbnail_keys
                .values()
                .any(|retained| retained == &previous)
        {
            return;
        }
        if let Some(cache) = &self.thumbnail_cache {
            cache.remove(&previous);
        }
    }

    /// 移除壳层条目映射，并在没有其他条目复用缓存键时失效对应缩略图
    ///
    /// @param id 已删除、恢复为无缩略图或从当前历史消失的条目标识
    fn remove_thumbnail_key(&mut self, id: i64) {
        let Some(key) = self.thumbnail_keys.remove(&id) else {
            return;
        };
        if self
            .thumbnail_keys
            .values()
            .any(|retained| retained == &key)
        {
            return;
        }
        if let Some(cache) = &self.thumbnail_cache {
            cache.remove(&key);
        }
    }
}

/// 常驻壳的简短别名，方便集成层使用
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub type ResidentShell = GpuiResidentShell;

/// GPUI 壳的简短别名，便于桌面集成层迁移
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub type GpuiShell = GpuiResidentShell;

#[cfg(test)]
mod tests {
    use super::*;
    use clipboard_domain::{ClipKind, ClipRecord, SearchPage, SensitiveState, SourceApp};
    use lumaclip_application::capture_actor::{CaptureStorageActor, CaptureStorageCore};
    use lumaclip_application::clipboard_worker::{ClipboardIoWorker, ClipboardPauseGate};
    use lumaclip_application::fakes::{
        FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDeferredForeground, FakeForeground,
        FakeGlobalHotkey, FakeHistory,
    };
    use lumaclip_application::{
        AsyncThumbnailStore, ClipboardRepresentation, ThumbnailPort, ThumbnailScheduleOutcome,
    };

    /// 永远返回空闲的剪贴板观察端口
    ///
    /// 供异步运行时后端测试驱动真实 worker 线程，不访问系统剪贴板
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct IdleRuntimeObserver;

    impl ClipboardObservationPort for IdleRuntimeObserver {
        /// 返回没有新剪贴板观察的结果
        ///
        /// @return 始终返回 `None`
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            Ok(None)
        }
    }

    /// 可延迟完成的前台恢复端口，用于验证驱动成功但轮询仍挂起时不会提前报告完成
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    struct DelayedRuntimeForeground {
        /// 是否允许下一次轮询报告恢复完成
        complete: Arc<std::sync::atomic::AtomicBool>,
    }

    impl lumaclip_application::ForegroundWindowPort for DelayedRuntimeForeground {
        fn restore_previous(&mut self) -> Result<(), PortError> {
            Ok(())
        }

        fn begin_restore_previous(
            &mut self,
        ) -> Result<lumaclip_application::ForegroundRestoreProgress, PortError> {
            Ok(lumaclip_application::ForegroundRestoreProgress::Pending)
        }

        fn poll_restore_previous(
            &mut self,
        ) -> Result<lumaclip_application::ForegroundRestoreProgress, PortError> {
            if self.complete.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(lumaclip_application::ForegroundRestoreProgress::Completed)
            } else {
                Ok(lumaclip_application::ForegroundRestoreProgress::Pending)
            }
        }

        fn restore_driver(&self) -> Option<ForegroundRestoreDriver> {
            Some(ForegroundRestoreDriver::new(|| Ok(())))
        }

        fn cancel_restore_previous(&mut self) {}
    }

    /// 构造使用 fake 端口与真实后台线程的异步常驻运行时测试夹具
    ///
    /// @param foreground 测试使用的前台窗口端口
    /// @return 异步运行时与外部事件发送端
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    fn async_runtime_fixture(
        foreground: impl lumaclip_application::ForegroundWindowPort + 'static,
    ) -> (ResidentRuntime, ResidentRuntimeHandle) {
        let pause_gate = ClipboardPauseGate::new();
        let clipboard_worker = ClipboardIoWorker::spawn(
            IdleRuntimeObserver,
            FakeClipboard::default(),
            pause_gate.clone(),
        )
        .expect("测试剪贴板 worker 应可启动");
        let core = CaptureStorageCore::new(FakeHistory::default()).with_pause_gate(pause_gate);
        let actor = CaptureStorageActor::spawn(core).expect("测试 actor 应可启动");
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let view = GpuiResidentShell::new(service).view().clone();
        let host = AsyncResidentHost::new(
            actor,
            clipboard_worker,
            None,
            Box::new(foreground),
            ThumbnailCache::new(),
            ShellProjection::new(view),
        );
        ResidentRuntime::async_channel(host)
    }

    /// 验证全局快捷键在没有历史条目时打开 Quick Picker 并保留能力状态
    #[test]
    fn global_hotkey_opens_empty_quick_picker_with_capability_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_input(ShellInput::GlobalHotkey);

        assert!(shell.view().quick_picker_visible);
        assert!(shell.view().quick_picker_empty);
        assert_eq!(shell.view().capabilities, PlatformCapabilities::available());
    }

    /// 快速选择器焦点越过已加载结果末尾时应继续取下一页，而不是停在首屏
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn quick_picker_loads_next_page_when_focus_passes_loaded_results() {
        let service = ApplicationService::new(
            FakeHistory::with_records(clipboard_domain::fixtures::generate_records(150)),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_input(ShellInput::GlobalHotkey);
        assert_eq!(shell.view().ui.picker.results.len(), 100);
        assert!(shell.view().ui.picker.next_offset().is_some());

        for _ in 0..100 {
            shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        }
        assert_eq!(shell.view().ui.focus(), FocusTarget::Result(99));

        // 越界前先补齐下一页，焦点不丢失且可以继续向下移动
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(shell.view().ui.picker.results.len(), 150);
        assert!(shell.view().ui.picker.next_offset().is_none());
        assert_eq!(shell.view().ui.focus(), FocusTarget::Result(99));

        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(shell.view().ui.focus(), FocusTarget::Result(100));
    }

    /// 快捷键冲突后可以从设置页重新配置并恢复打开选择器
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn hotkey_conflict_can_be_reconfigured_from_settings() {
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([Err(
            lumaclip_application::PortError::new("hotkey_conflict", "快捷键已被占用"),
        )]);
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(hotkey);
        let mut shell = GpuiResidentShell::new(service);

        let failed = shell.handle_input(ShellInput::GlobalHotkey);
        assert!(failed.iter().any(
            |event| matches!(event, UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::HotkeyConflict)
        ));
        assert!(!shell.view().quick_picker_visible);

        shell.handle_tray(TrayCommand::OpenSettings);
        let hotkey_index = SETTINGS_ACTIONS
            .iter()
            .position(|action| *action == SettingsAction::Hotkey)
            .expect("SETTINGS_ACTIONS 应包含 Hotkey");
        for _ in 0..hotkey_index {
            shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        }
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(shell.ui_state().hotkey_input_active);

        shell.handle_input(ShellInput::TextInput("Ctrl+Alt+L".into()));
        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

        assert!(events.is_empty());
        assert!(!shell.ui_state().hotkey_input_active);
        assert_eq!(shell.ui_state().registered_hotkey, "Ctrl+Alt+L");

        shell.handle_input(ShellInput::GlobalHotkey);
        assert!(shell.view().quick_picker_visible);
    }

    /// 新快捷键注册与旧快捷键恢复都失败时必须清除同步壳的实际注册投影
    #[test]
    fn hotkey_replacement_and_restore_failure_clears_registered_projection() {
        let old = "Ctrl+Shift+V";
        let new = "Ctrl+Alt+L";
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(lumaclip_application::PortError::new(
                "hotkey_conflict",
                "快捷键已被占用",
            )),
            Err(lumaclip_application::PortError::new(
                "hotkey_registration_failed",
                "无法恢复原快捷键",
            )),
        ]);
        let registrations = Arc::clone(&hotkey.registrations);
        let unregisters = Arc::clone(&hotkey.unregisters);
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_registered_hotkey(old)
        .with_hotkey(hotkey);
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::BeginHotkeyInput);
        shell.handle_input(ShellInput::TextInput(new.into()));
        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

        assert_eq!(*unregisters.lock().expect("注销记录锁不应失败"), 1);
        assert_eq!(
            registrations.lock().expect("注册记录锁不应失败").as_slice(),
            &[new.to_owned(), old.to_owned()]
        );
        assert_eq!(shell.service.registered_hotkey(), None);
        assert!(!shell.hotkey_registered);
        assert_eq!(shell.ui_state().registered_hotkey, "");
        assert!(shell.ui_state().hotkey_input_active);
        assert_eq!(shell.ui_state().hotkey_draft, new);
        assert!(events.iter().any(
            |event| matches!(event, UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::HotkeyConflict)
        ));
    }

    /// 录入快捷键期间 Esc 只取消录入，不关闭设置页
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn escape_cancels_hotkey_input_without_closing_settings() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenSettings);
        let hotkey_index = SETTINGS_ACTIONS
            .iter()
            .position(|action| *action == SettingsAction::Hotkey)
            .expect("SETTINGS_ACTIONS 应包含 Hotkey");
        for _ in 0..hotkey_index {
            shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        }
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        shell.handle_input(ShellInput::TextInput("Ctrl+Alt+L".into()));

        let events = shell.handle_input(ShellInput::Escape);

        assert!(events.is_empty());
        assert!(shell.view().settings_visible);
        assert!(!shell.ui_state().hotkey_input_active);
    }

    /// 验证 Esc 隐藏 Quick Picker 并经应用服务恢复原前台窗口
    #[test]
    fn escape_hides_picker_and_restores_previous_window_through_service() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);

        let events = shell.handle_input(ShellInput::Escape);

        assert!(events.is_empty());
        assert!(!shell.view().quick_picker_visible);
        assert!(shell.view().running);
    }

    /// 验证托盘暂停与退出命令更新常驻状态
    #[test]
    fn tray_pause_and_quit_update_resident_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        let events = shell.handle_tray(TrayCommand::PauseCapture);
        assert_eq!(events, vec![UiEvent::CaptureStateChanged { paused: true }]);
        assert!(shell.view().capture_paused);

        shell.handle_tray(TrayCommand::Quit);
        assert!(!shell.view().running);
    }

    /// 验证托盘打开设置页不会直接调用平台 API
    #[test]
    fn tray_open_settings_does_not_call_platform_api_directly() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenSettings);

        assert!(shell.view().settings_visible);
        assert!(!shell.view().quick_picker_visible);
    }

    /// 验证关闭设置中的自动粘贴不会禁用剪切板写回
    #[test]
    fn settings_can_disable_automatic_paste_without_disabling_writeback() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::SetAutoPaste { enabled: false });

        assert!(!shell.view().auto_paste_enabled);
    }

    /// 验证设置命令同步更新主题、语言与减少动效状态
    #[test]
    fn settings_commands_update_theme_locale_and_motion_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::SetTheme(ThemeMode::Dark));
        shell.handle_tray(TrayCommand::SetLocale(Locale::EnUs));
        shell.handle_tray(TrayCommand::SetReducedMotion { enabled: true });

        assert_eq!(shell.ui_state().theme_mode, ThemeMode::Dark);
        assert_eq!(shell.ui_state().locale, Locale::EnUs);
        assert!(shell.ui_state().motion.reduced);
    }

    /// 验证设置页可以完全通过键盘导航、激活并关闭
    #[test]
    fn settings_keyboard_navigation_updates_preferences_and_closes() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenSettings);

        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(shell.view().capture_paused);

        shell.handle_input(ShellInput::Key(KeyInput::Tab));
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(shell.ui_state().motion.reduced);

        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert_eq!(shell.ui_state().theme_mode, ThemeMode::Dark);

        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Space));
        assert_eq!(shell.ui_state().locale, Locale::EnUs);

        shell.handle_input(ShellInput::Escape);
        assert!(!shell.view().settings_visible);
    }

    /// 验证预览保留来源条目并允许从预览区直接选择
    #[test]
    fn preview_tracks_selected_record_and_supports_keyboard_selection() {
        let record = test_ui_record(30, "preview target");
        let service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Space));

        assert!(shell.ui_state().picker.preview_visible);
        assert_eq!(
            shell
                .ui_state()
                .picker
                .preview_record()
                .map(|preview| preview.id),
            Some(record.id)
        );
        assert!(shell
            .ui_state()
            .semantic_nodes()
            .iter()
            .any(|node| node.name == "剪切板预览"));
        let events = shell.handle_input(ShellInput::Key(KeyInput::ShiftEnter));
        assert!(events.iter().any(
            |event| matches!(event, UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
        ));
    }

    /// 验证新增采集在已有搜索条件下仍会刷新当前列表
    #[test]
    fn active_search_refreshes_after_capture() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::TextInput("needle".into()));

        shell.handle_capture(ClipboardObservation::new("needle result", None, 100));

        assert_eq!(shell.view().library.results.len(), 1);
        assert_eq!(shell.view().library.results[0].preview, "needle result");
    }

    /// 验证保留清理删除旧条目后界面不会继续显示它
    #[test]
    fn retention_cleanup_refreshes_visible_history() {
        use lumaclip_application::history::RetentionPolicy;

        let history = FakeHistory::default()
            .with_retention_policy(RetentionPolicy::new(1, 30 * 24 * 60 * 60 * 1_000));
        let service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_capture(ClipboardObservation::new("older", None, 100));
        shell.handle_capture(ClipboardObservation::new("newer", None, 200));

        assert_eq!(shell.view().library.results.len(), 1);
        assert_eq!(shell.view().library.results[0].preview, "newer");
    }

    /// 新捕获被自身保留策略立即淘汰时只刷新当前搜索且不残留缩略图状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn immediate_self_eviction_refreshes_search_and_clears_thumbnail_state() {
        use lumaclip_application::history::RetentionPolicy;

        let (thumbnail, cache, scheduled) = ImmediateThumbnail::new();
        let history = FakeHistory::with_record(test_ui_record(1, "old"))
            .with_retention_policy(RetentionPolicy::new(0, 30_000));
        let service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail);
        let mut shell = GpuiResidentShell::new(service).with_thumbnail_cache(cache.clone());
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(shell.view().library.results.len(), 1);
        assert!(!shell.view().quick_picker_empty);

        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![88, 1],
            }]),
            None,
            200,
        );
        let key = ThumbnailCache::key(&observation).unwrap();

        let events = shell.handle_capture(observation);

        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::ClipboardDeleted { id: 2 },
            ]
        );
        assert!(scheduled.lock().unwrap().is_empty());
        assert!(cache.is_empty());
        assert!(cache.get(&key).is_none());
        assert!(shell.thumbnail_keys.is_empty());
        assert!(shell.thumbnail_artifacts().is_empty());
        assert!(!shell.has_pending_thumbnail_recovery());
        assert!(shell.view().library.results.is_empty());
        assert!(
            shell.view().quick_picker_empty,
            "只产生 ClipboardDeleted 时也必须刷新当前搜索页"
        );
    }

    /// 验证维护触发会同步清理 Picker、Library 和缩略图映射
    #[test]
    fn maintenance_cleanup_syncs_picker_library_and_thumbnail_keys() {
        use lumaclip_application::history::RetentionPolicy;

        let history = FakeHistory::default()
            .with_retention_policy(RetentionPolicy::new(100, 500))
            .with_retention_now(1_000);
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        service.capture(ClipboardObservation::new("fresh", None, 900));
        service.capture(ClipboardObservation::new("expired", None, 100));
        service.capture(ClipboardObservation::new("pinned", None, 110));
        service.handle(UiCommand::TogglePinned { id: 3 });
        let mut shell = GpuiResidentShell::new(service).with_thumbnail_keys([
            (1, "fresh-thumbnail".into()),
            (2, "expired-thumbnail".into()),
            (3, "pinned-thumbnail".into()),
        ]);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.refresh_current_search();
        assert_eq!(shell.view().library.results.len(), 3);
        assert_eq!(shell.ui_state().picker.results.len(), 3);

        let events = shell.handle_maintenance();

        assert_eq!(events, vec![UiEvent::ClipboardDeleted { id: 2 }]);
        assert_eq!(
            shell
                .view()
                .library
                .results
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(
            shell
                .ui_state()
                .picker
                .results
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        assert!(shell.thumbnail_keys.contains_key(&1));
        assert!(!shell.thumbnail_keys.contains_key(&2));
        assert!(shell.thumbnail_keys.contains_key(&3));
        assert!(!shell.view().quick_picker_empty);
    }

    /// 验证 Library 搜索输入同步更新共享结果与搜索文本
    #[test]
    fn library_search_input_updates_shared_results_and_text() {
        let record = test_ui_record(4, "editor result");
        let service = ApplicationService::new(
            FakeHistory::with_page(SearchPage {
                total: 1,
                items: vec![record.clone()],
                next_offset: None,
            }),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::TextInput("editor".into()));

        assert!(shell.view().library_visible);
        assert_eq!(shell.view().library.search_text, "editor");
        assert_eq!(shell.ui_state().picker.search_text, "editor");
        assert_eq!(shell.view().library.results, vec![record]);
    }

    /// 验证 Library 可以删除当前批量选中的历史条目
    #[test]
    fn library_selection_can_delete_selected_history() {
        let record = test_ui_record(5, "selected result");
        let service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection {
            index: 0,
        }));
        assert_eq!(shell.view().library.selected_ids, vec![record.id]);

        let events = shell.handle_input(ShellInput::Pointer(PointerInput::DeleteSelected));

        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardDeleted { id: record.id },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(shell.view().library.selected_ids.is_empty());
        assert!(shell.view().library.results.is_empty());
    }

    /// 验证 Library 维护按钮按 Library 结果标识执行固定和删除
    #[test]
    fn library_maintenance_buttons_use_library_result_ids() {
        let first = test_ui_record(7, "first library item");
        let second = test_ui_record(8, "second library item");
        let service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second.clone()]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        let pinned =
            shell.handle_input(ShellInput::Pointer(PointerInput::TogglePinned { index: 1 }));
        assert_eq!(
            pinned,
            vec![UiEvent::ClipboardUpdated(ClipRecord {
                pinned: true,
                ..second.clone()
            })]
        );
        let deleted =
            shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 1 }));
        assert_eq!(
            deleted,
            vec![
                UiEvent::ClipboardDeleted { id: first.id },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(
            shell.view().library.results,
            vec![ClipRecord {
                pinned: true,
                ..second
            }]
        );
    }

    /// 验证 Escape 可以关闭 Library 并清除批量选择状态
    #[test]
    fn escape_closes_library_and_clears_selection() {
        let record = test_ui_record(9, "close library item");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection {
            index: 0,
        }));
        shell.handle_input(ShellInput::Escape);

        assert!(!shell.view().library_visible);
        assert!(shell.view().library.selected_ids.is_empty());
    }

    /// 验证 Library 的键盘选择完成后会隐藏页面
    #[test]
    fn library_keyboard_selection_hides_library() {
        let record = test_ui_record(10, "keyboard library item");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. })));
        assert!(!shell.view().library_visible);
    }

    /// 验证新增和更新事件同时同步 Quick Picker、Library 及操作状态
    #[test]
    fn capture_events_keep_shared_recent_order_and_status() {
        let first = test_ui_record(1, "first");
        let second = test_ui_record(2, "second");
        let service = ApplicationService::new(
            FakeHistory::with_records([first, second]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenHistory);
        shell.handle_tray(TrayCommand::OpenLibrary);
        let events = shell.handle_capture(ClipboardObservation::new("new item", None, 20));
        let added = match events.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.clone(),
            other => panic!("预期新增事件，实际为 {other:?}"),
        };

        assert_eq!(shell.view().library.results.first(), Some(&added));
        assert_eq!(shell.ui_state().picker.results.first(), Some(&added));

        shell.apply_events(&[UiEvent::PasteFailed {
            id: added.id,
            reason: clipboard_domain::PasteFailureReason::PermissionDenied,
        }]);
        assert_eq!(
            shell.ui_state().status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：权限不足")
        );
    }

    /// 固定旧条目只更新固定状态，不应跳到默认历史列表顶部
    #[test]
    fn ui_state_keeps_older_item_position_when_pinning() {
        let newer = ClipRecord {
            id: 2,
            created_at_ms: 200,
            ..test_ui_record(2, "newer")
        };
        let older = ClipRecord {
            id: 1,
            created_at_ms: 100,
            ..test_ui_record(1, "older")
        };
        let pinned_older = ClipRecord {
            pinned: true,
            ..older.clone()
        };
        let mut ui = UiState::default();
        ui.picker.results = vec![newer.clone(), older];

        ui.apply_event(&UiEvent::ClipboardUpdated(pinned_older.clone()));

        assert_eq!(ui.picker.results, vec![newer, pinned_older]);
    }

    /// LibraryState 在固定旧条目后应与默认最近排序保持一致
    #[test]
    fn library_state_keeps_older_item_position_when_pinning() {
        let newer = ClipRecord {
            id: 2,
            created_at_ms: 200,
            ..test_ui_record(2, "newer")
        };
        let older = ClipRecord {
            id: 1,
            created_at_ms: 100,
            ..test_ui_record(1, "older")
        };
        let pinned_older = ClipRecord {
            pinned: true,
            ..older.clone()
        };
        let mut library = LibraryState {
            results: vec![newer.clone(), older],
            ..LibraryState::default()
        };

        library.apply_event(&UiEvent::ClipboardUpdated(pinned_older.clone()));

        assert_eq!(library.results, vec![newer, pinned_older]);
    }

    /// 验证 Library 忽略来源操作通过应用服务命令执行
    #[test]
    fn library_ignore_source_pointer_uses_application_service_command() {
        let record = test_ui_record(6, "sensitive source");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        shell.handle_tray(TrayCommand::OpenLibrary);
        let events =
            shell.handle_input(ShellInput::Pointer(PointerInput::IgnoreSource { index: 0 }));

        assert_eq!(
            events,
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "editor".into(),
                    ignored: true,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec!["editor".into()],
                },
            ]
        );
    }

    /// 验证 Library 清空全部历史前必须经过显式确认
    #[test]
    fn clear_all_requires_explicit_confirmation_in_library() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);

        assert_eq!(
            shell.handle_tray(TrayCommand::RequestClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        assert!(shell.view().library.clear_all_confirmation_pending);

        assert_eq!(
            shell.handle_tray(TrayCommand::CancelClearAll),
            vec![UiEvent::ClearAllConfirmationCancelled]
        );
        assert!(!shell.view().library.clear_all_confirmation_pending);

        shell.handle_tray(TrayCommand::RequestClearAll);
        shell.handle_tray(TrayCommand::ConfirmClearAll);
        assert!(!shell.view().library.clear_all_confirmation_pending);
    }

    /// Escape 在清空确认态应先取消确认并保留 Library 与历史数据
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn escape_cancels_clear_all_confirmation_before_closing_library() {
        let service = ApplicationService::new(
            FakeHistory::with_record(test_ui_record(1, "keep")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(ui_record_ids(&shell.view().library.results), [1]);
        shell.handle_tray(TrayCommand::RequestClearAll);
        assert!(shell.view().library.clear_all_confirmation_pending);
        assert!(shell.service.clear_all_confirmation_pending());

        let events = shell.handle_input(ShellInput::Escape);

        assert_eq!(events, vec![UiEvent::ClearAllConfirmationCancelled]);
        assert!(shell.view().library_visible);
        assert!(!shell.view().library.clear_all_confirmation_pending);
        assert!(!shell.service.clear_all_confirmation_pending());
        assert_eq!(ui_record_ids(&shell.view().library.results), [1]);

        let events = shell.handle_tray(TrayCommand::ConfirmClearAll);
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::ClearAllConfirmationRequired
        )));
        assert_eq!(ui_record_ids(&shell.view().library.results), [1]);
    }

    /// 关闭或切换 Library 时应清理清空确认状态，防止迟到确认清空历史
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn closing_or_switching_library_cancels_clear_all_confirmation() {
        let service = ApplicationService::new(
            FakeHistory::with_record(test_ui_record(1, "keep")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_tray(TrayCommand::RequestClearAll);
        assert!(shell.view().library.clear_all_confirmation_pending);

        let events = shell.handle_input(ShellInput::Pointer(PointerInput::CloseClicked));
        assert!(!shell.view().library_visible);
        assert!(!shell.view().library.clear_all_confirmation_pending);
        assert!(!shell.service.clear_all_confirmation_pending());
        assert!(events.contains(&UiEvent::ClearAllConfirmationCancelled));
        let events = shell.handle_tray(TrayCommand::ConfirmClearAll);
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::ClearAllConfirmationRequired
        )));
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(ui_record_ids(&shell.view().library.results), [1]);

        shell.handle_tray(TrayCommand::RequestClearAll);
        let events = shell.handle_tray(TrayCommand::OpenHistory);
        assert!(shell.view().quick_picker_visible);
        assert!(!shell.view().library_visible);
        assert!(!shell.view().library.clear_all_confirmation_pending);
        assert!(!shell.service.clear_all_confirmation_pending());
        assert!(events.contains(&UiEvent::ClearAllConfirmationCancelled));
        let events = shell.handle_tray(TrayCommand::ConfirmClearAll);
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::ClearAllConfirmationRequired
        )));

        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_tray(TrayCommand::RequestClearAll);
        let events = shell.handle_tray(TrayCommand::OpenLibrary);
        assert!(!shell.view().library.clear_all_confirmation_pending);
        assert!(!shell.service.clear_all_confirmation_pending());
        assert!(events.contains(&UiEvent::ClearAllConfirmationCancelled));

        shell.handle_tray(TrayCommand::RequestClearAll);
        let events = shell.handle_tray(TrayCommand::OpenSettings);
        assert!(!shell.view().library.clear_all_confirmation_pending);
        assert!(!shell.service.clear_all_confirmation_pending());
        assert!(events.contains(&UiEvent::ClearAllConfirmationCancelled));
        let events = shell.handle_tray(TrayCommand::ConfirmClearAll);
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::ClearAllConfirmationRequired
        )));
    }

    /// 验证常驻运行时会持续处理托盘与输入事件直到退出
    #[test]
    fn resident_runtime_processes_tray_and_input_events_until_quit() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (runtime, handle) = ResidentRuntime::channel(shell);
        handle
            .send(ResidentEvent::Tray(TrayCommand::OpenLibrary))
            .unwrap();
        handle
            .send(ResidentEvent::Input(ShellInput::TextInput("foo".into())))
            .unwrap();
        handle.send(ResidentEvent::Tray(TrayCommand::Quit)).unwrap();

        let report = runtime.run();

        assert_eq!(report.processed_events, 3);
        assert!(!report.view.running);
        assert!(!report.view.library_visible);
    }

    /// 验证常驻运行时非阻塞派发待处理事件并返回实际处理数量
    #[test]
    fn resident_runtime_dispatch_pending_is_non_blocking_and_counts_events() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);
        handle
            .send(ResidentEvent::Tray(TrayCommand::OpenSettings))
            .unwrap();

        assert_eq!(runtime.dispatch_pending(), 1);
        assert!(runtime.view().settings_visible);
        assert_eq!(runtime.dispatch_pending(), 0);
    }

    /// 异步后端应通过外部句柄接收服务与输入事件并暴露投影修订
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_resident_runtime_routes_handle_events_and_updates_projection_revision() {
        let (mut runtime, handle) = async_runtime_fixture(FakeForeground::default());
        assert!(runtime.is_projection_driven());
        handle
            .send(ResidentEvent::Service(UiEvent::Error {
                code: clipboard_domain::ErrorCode::StartupDegraded,
            }))
            .expect("异步运行时通道应可接收服务事件");

        assert!(runtime.dispatch_pending() >= 1);
        assert!(runtime.projection_revision() > 0);
        let events = runtime.take_ui_events();
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == clipboard_domain::ErrorCode::StartupDegraded
        )));
        assert!(runtime.take_ui_events().is_empty());

        runtime.dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
        assert!(runtime.view().quick_picker_visible);
        let revision_before_theme = runtime.projection_revision();
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetTheme(ThemeMode::Dark)));
        assert_eq!(runtime.view().ui.theme_mode, ThemeMode::Dark);
        assert!(runtime.projection_revision() > revision_before_theme);
        runtime.dispatch(ResidentEvent::Maintenance);
    }

    /// 异步后端的 dispatch_pending 必须非阻塞消费句柄事件并保持可重复调用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_resident_runtime_dispatch_pending_drains_input_without_blocking() {
        let (mut runtime, handle) = async_runtime_fixture(FakeForeground::default());
        handle
            .send(ResidentEvent::Input(ShellInput::GlobalHotkey))
            .expect("异步运行时通道应可接收快捷键事件");

        let first_tick = runtime.dispatch_pending();
        assert!(first_tick >= 1);
        assert!(runtime.view().quick_picker_visible);
        let second_tick = runtime.dispatch_pending();
        assert!(second_tick < MAX_DISPATCH_PENDING_EVENTS_PER_TICK + 1);
    }

    /// 异步关闭 Quick Picker 应暴露顶层前台恢复驱动并忽略晚到代次
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_resident_runtime_routes_close_picker_foreground_drive() {
        let foreground = FakeDeferredForeground::new("editor");
        let (mut runtime, _handle) = async_runtime_fixture(foreground);
        runtime.dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
        runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));
        assert!(runtime.has_pending_foreground_restore());

        let request = runtime
            .pending_foreground_restore_drive()
            .expect("关闭选择器应提供顶层恢复驱动请求");
        let generation = request.generation();
        assert_eq!(request.drive(), Ok(()));
        assert!(runtime
            .apply_foreground_restore_drive_result(generation, Ok(()))
            .is_some());
        assert!(!runtime.has_pending_foreground_restore());

        runtime.dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
        runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));
        let request = runtime
            .pending_foreground_restore_drive()
            .expect("第二次关闭应再次提供驱动请求");
        assert!(runtime
            .apply_foreground_restore_drive_result(request.generation().wrapping_add(1), Ok(()))
            .is_none());
        assert!(runtime.has_pending_foreground_restore());
        runtime.dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
        assert!(!runtime.has_pending_foreground_restore());
    }

    /// 驱动成功但平台轮询仍挂起时不得提前报告恢复结束或重复计数
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_resident_runtime_waits_for_foreground_poll_after_drive() {
        let complete = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut runtime, _handle) = async_runtime_fixture(DelayedRuntimeForeground {
            complete: complete.clone(),
        });
        runtime.dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
        runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));
        assert!(runtime.has_pending_foreground_restore());

        let request = runtime
            .pending_foreground_restore_drive()
            .expect("关闭选择器应提供顶层恢复驱动请求");
        let generation = request.generation();
        assert_eq!(request.drive(), Ok(()));
        assert!(runtime
            .apply_foreground_restore_drive_result(generation, Ok(()))
            .is_none());
        assert!(runtime.has_pending_foreground_restore());
        assert!(runtime.poll_pending_foreground_restore().is_none());

        complete.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(runtime.poll_pending_foreground_restore().is_some());
        assert!(!runtime.has_pending_foreground_restore());
    }

    /// 阻塞式异步入口应消费排队事件并在收到退出命令后结束
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn async_resident_runtime_run_consumes_events_until_quit() {
        let (runtime, handle) = async_runtime_fixture(FakeForeground::default());
        handle
            .send(ResidentEvent::Tray(TrayCommand::OpenHistory))
            .expect("异步运行时通道应可接收打开选择器事件");
        handle
            .send(ResidentEvent::Tray(TrayCommand::Quit))
            .expect("异步运行时通道应可接收退出事件");

        let report = runtime.run();

        assert_eq!(report.processed_events, 2);
        assert!(!report.view.running);
        assert!(!report.view.quick_picker_visible);
    }

    /// 同步运行时保持非投影驱动标记与原有构造语义
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn sync_resident_runtime_remains_non_projection_driven() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let (runtime, _handle) = ResidentRuntime::channel(GpuiResidentShell::new(service));
        assert!(!runtime.is_projection_driven());
        assert_eq!(runtime.projection_revision(), 0);
    }

    /// 单次主线程 tick 必须限制事件数量，并在后续 tick 按顺序处理剩余事件
    #[test]
    fn resident_runtime_dispatch_pending_bounds_events_per_tick_without_loss() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
        let total = 90usize;
        for index in 0..total {
            handle
                .send(ResidentEvent::Capture(ClipboardObservation::new(
                    format!("burst-{index:03}"),
                    None,
                    1_700_000_000_000 + index as i64,
                )))
                .expect("常驻运行时通道应可接收突发观察");
        }

        let first = runtime.dispatch_pending();
        assert!(
            first > 0 && first < total,
            "单次 tick 不得一次排空全部事件：{first}/{total}"
        );
        let second = runtime.dispatch_pending();
        assert_eq!(first + second, total, "预算外的剩余事件必须全部保留");
        assert_eq!(runtime.dispatch_pending(), 0);
        assert_eq!(
            runtime.view().ui.picker.results.len(),
            total,
            "分 tick 处理不得丢失任何观察"
        );
        let expected = (0..total)
            .rev()
            .map(|index| format!("burst-{index:03}"))
            .collect::<Vec<_>>();
        let previews = runtime
            .view()
            .ui
            .picker
            .results
            .iter()
            .map(|record| record.preview.clone())
            .collect::<Vec<_>>();
        assert_eq!(previews, expected);
    }

    /// 跨 tick 拆分事件时必须保持 FIFO 顺序，后续事件不得越过被保留的事件
    #[test]
    fn resident_runtime_dispatch_pending_preserves_fifo_order_across_ticks() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
        let total = 70usize;
        for index in 0..total {
            handle
                .send(ResidentEvent::Input(ShellInput::TextInput(format!(
                    "item-{index:03}"
                ))))
                .expect("常驻运行时通道应可接收输入事件");
        }

        let first = runtime.dispatch_pending();
        assert!(first > 0 && first < total);
        assert_eq!(
            runtime.view().ui.picker.search_text,
            format!("item-{:03}", first - 1),
            "第一次 tick 必须按 FIFO 处理前一批事件"
        );
        let second = runtime.dispatch_pending();
        assert_eq!(first + second, total);
        assert_eq!(
            runtime.view().ui.picker.search_text,
            format!("item-{:03}", total - 1),
            "后续 tick 必须从被保留事件继续按 FIFO 处理"
        );
        assert_eq!(runtime.dispatch_pending(), 0);
    }

    /// 单次 tick 的正文载荷预算超限时应暂存当前事件并在下一 tick 继续
    #[test]
    fn resident_runtime_dispatch_pending_bounds_payload_bytes_per_tick() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);
        let payload = "x".repeat(3 * 1024 * 1024);
        let first_record = ClipRecord {
            plain_text: None,
            ..test_ui_record(1, &payload)
        };
        let second_record = ClipRecord {
            plain_text: None,
            ..test_ui_record(2, &payload)
        };
        handle
            .send(ResidentEvent::Service(UiEvent::ClipboardAdded(
                first_record,
            )))
            .expect("常驻运行时通道应可接收服务事件");
        handle
            .send(ResidentEvent::Service(UiEvent::ClipboardAdded(
                second_record,
            )))
            .expect("常驻运行时通道应可接收服务事件");

        assert_eq!(
            runtime.dispatch_pending(),
            1,
            "单次 tick 不得连续处理超过正文载荷预算的事件"
        );
        assert_eq!(
            runtime.view().ui.picker.results.len(),
            1,
            "超预算事件必须留到下一 tick"
        );
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(runtime.view().ui.picker.results.len(), 2);
        assert_eq!(runtime.dispatch_pending(), 0);
    }

    /// 所有携带正文的服务事件都必须计入单次 tick 载荷预算
    #[test]
    fn resident_runtime_counts_restored_and_search_payloads_per_tick() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);
        let payload = "r".repeat(3 * 1024 * 1024);
        let first = ClipRecord {
            plain_text: None,
            ..test_ui_record(1, &payload)
        };
        let second = ClipRecord {
            plain_text: None,
            ..test_ui_record(2, &payload)
        };
        handle
            .send(ResidentEvent::Service(UiEvent::ClipboardRestored(first)))
            .expect("恢复事件应可入队");
        handle
            .send(ResidentEvent::Service(UiEvent::ClipboardRestored(second)))
            .expect("第二条恢复事件应可入队");
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(runtime.dispatch_pending(), 0);

        let page_record = ClipRecord {
            plain_text: None,
            ..test_ui_record(3, &payload)
        };
        let added_record = ClipRecord {
            plain_text: None,
            ..test_ui_record(4, &payload)
        };
        handle
            .send(ResidentEvent::Service(UiEvent::SearchPage(SearchPage {
                items: vec![page_record],
                total: 1,
                next_offset: None,
            })))
            .expect("搜索页应可入队");
        handle
            .send(ResidentEvent::Service(UiEvent::ClipboardAdded(
                added_record,
            )))
            .expect("后续正文事件应可入队");
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(runtime.dispatch_pending(), 0);
    }

    /// 验证常驻运行时通过应用服务处理剪切板观察
    #[test]
    fn resident_runtime_routes_clipboard_observation_through_application_service() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, _) = ResidentRuntime::channel(shell);

        let events = runtime.dispatch(ResidentEvent::Capture(ClipboardObservation::new(
            "captured from observer",
            None,
            1_700_000_000_000,
        )));

        assert!(matches!(events.as_slice(), [UiEvent::ClipboardAdded(_)]));
    }

    /// 验证界面视觉令牌会解析系统亮色与暗色主题
    #[test]
    fn luma_clip_tokens_resolve_system_light_and_dark_themes() {
        let light = VisualTokens::for_theme(ThemeMode::Light);
        let dark = VisualTokens::for_theme(ThemeMode::Dark);

        assert_eq!(light.page_background, "#F4F5F7");
        assert_eq!(light.panel_background, "#FFFFFF");
        assert_eq!(dark.page_background, "#17181B");
        assert_eq!(dark.panel_background, "#222428");
        assert_ne!(light.focus_ring, dark.focus_ring);
        assert_eq!(
            ThemeMode::System.resolve(ColorScheme::Dark),
            ColorScheme::Dark
        );
        assert_eq!(
            ThemeMode::System.resolve(ColorScheme::Light),
            ColorScheme::Light
        );
    }

    /// 验证减少动效会移除非必要过渡但保留焦点反馈
    #[test]
    fn reduced_motion_removes_nonessential_transition_but_keeps_focus_feedback() {
        let standard = MotionPolicy::new(false);
        let reduced = MotionPolicy::new(true);

        assert_eq!(standard.transition_ms(), 160);
        assert_eq!(reduced.transition_ms(), 0);
        assert!(standard.focus_feedback_visible());
        assert!(reduced.focus_feedback_visible());
    }

    /// 验证本地化层提供简体中文与英文语义字符串
    #[test]
    fn localization_exposes_simplified_chinese_and_english_semantic_strings() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);

        assert_eq!(zh.text(StringKey::SearchPlaceholder), "搜索剪切板历史");
        assert_eq!(
            en.text(StringKey::SearchPlaceholder),
            "Search clipboard history"
        );
        assert_eq!(zh.text(StringKey::QuickPicker), "快速选择器");
        assert_eq!(en.text(StringKey::QuickPicker), "Quick Picker");
        assert_eq!(zh.text(StringKey::AppName), "流光剪");
        assert_eq!(en.text(StringKey::AppName), "Luma Clip");
    }

    /// 验证英文界面不会直接展示平台返回的中文错误原因
    #[test]
    fn english_ui_localizes_stable_error_codes() {
        let mut ui = crate::UiState::default();
        ui.set_locale(Locale::EnUs);
        ui.apply_event(&UiEvent::Error {
            code: clipboard_domain::ErrorCode::HotkeyConflict,
        });

        let message = ui.status_message.clone().unwrap_or_default();
        assert!(message.contains("shortcut"), "实际提示：{message}");
        assert!(!message.contains("快捷键"));

        // 未识别的稳定错误码在领域边界收敛为 Unknown，仅显示通用失败提示
        ui.apply_event(&UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code("unmapped_code"),
        });
        assert_eq!(ui.status_message.as_deref(), Some("Operation failed"));
    }

    /// 验证未知错误码不会把原始说明中的路径或剪切板正文展示到界面
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn unknown_error_codes_hide_raw_paths_and_clipboard_content() {
        let mut zh = UiState::default();
        zh.apply_event(&UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code("dependency_failure"),
        });
        let zh_message = zh.status_message.as_deref().unwrap_or_default();
        assert_eq!(zh_message, "操作失败");
        assert!(!zh_message.contains("/Users/secret"));
        assert!(!zh_message.contains("clipboard-secret-body"));

        let mut en = UiState::default();
        en.set_locale(Locale::EnUs);
        en.apply_event(&UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code("dependency_failure"),
        });
        let en_message = en.status_message.as_deref().unwrap_or_default();
        assert_eq!(en_message, "Operation failed");
        assert!(!en_message.contains("/Users/secret"));
        assert!(!en_message.contains("clipboard-secret-body"));

        let untrusted_code = "/Users/private/secret/clip.txt clipboard-secret-body";
        let mut untrusted_zh = UiState::default();
        untrusted_zh.apply_event(&UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code(untrusted_code),
        });
        assert_eq!(untrusted_zh.status_message.as_deref(), Some("操作失败"));

        let mut untrusted_en = UiState::default();
        untrusted_en.set_locale(Locale::EnUs);
        untrusted_en.apply_event(&UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code(untrusted_code),
        });
        assert_eq!(
            untrusted_en.status_message.as_deref(),
            Some("Operation failed")
        );
    }

    /// 验证设置持久化的稳定错误码在中文与英文界面都有固定可读文案
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn settings_error_codes_localize_without_exposing_raw_messages() {
        let cases = [
            (
                "settings_read_failed",
                "设置文件无法读取",
                "unable to read the settings",
            ),
            (
                "settings_corrupt",
                "设置文件损坏",
                "settings file is corrupted",
            ),
            (
                "settings_version_unsupported",
                "设置文件版本不受支持",
                "settings version is not supported",
            ),
            (
                "settings_write_failed",
                "设置文件无法保存",
                "unable to save settings",
            ),
        ];
        for (code, chinese_fragment, english_fragment) in cases {
            let mut zh = UiState::default();
            zh.apply_event(&UiEvent::Error {
                code: clipboard_domain::ErrorCode::from_code(code),
            });
            let zh_message = zh.status_message.as_deref().unwrap_or_default();
            assert!(
                zh_message.contains(code),
                "中文提示缺少错误码：{zh_message}"
            );
            assert!(
                zh_message.contains(chinese_fragment),
                "中文提示缺少本地化文案：{zh_message}"
            );
            assert!(
                !zh_message.contains("操作失败（错误码"),
                "已知设置错误码不应落入通用失败文案：{zh_message}"
            );
            assert!(!zh_message.contains("/Users/private"));
            assert!(!zh_message.contains("clipboard-secret-body"));

            let mut en = UiState::default();
            en.set_locale(Locale::EnUs);
            en.apply_event(&UiEvent::Error {
                code: clipboard_domain::ErrorCode::from_code(code),
            });
            let en_message = en.status_message.as_deref().unwrap_or_default();
            assert!(
                en_message.contains(code),
                "英文提示缺少错误码：{en_message}"
            );
            assert!(
                en_message.to_ascii_lowercase().contains(english_fragment),
                "英文提示缺少本地化文案：{en_message}"
            );
            assert!(
                !en_message.contains("Operation failed (error code"),
                "已知设置错误码不应落入通用失败文案：{en_message}"
            );
            assert!(!en_message.contains("/Users/private"));
            assert!(!en_message.contains("clipboard-secret-body"));
            assert!(!contains_cjk_for_test(en_message), "实际提示：{en_message}");
        }
    }

    /// 验证键盘导航保持焦点可见并选择纯文本条目
    #[test]
    fn keyboard_navigation_keeps_visible_focus_and_selects_plain_text() {
        let records = vec![test_ui_record(1, "first"), test_ui_record(2, "second")];
        let page = SearchPage {
            total: records.len() as u32,
            items: records,
            next_offset: None,
        };
        let service = ApplicationService::new(
            FakeHistory::with_page(page),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));

        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(1));
        assert!(shell.ui_state().focus_is_visible());
        let _events = shell.handle_input(ShellInput::Key(KeyInput::ShiftEnter));
    }

    /// 验证指针选择与语义名称覆盖核心鼠标及屏幕阅读器流程
    #[test]
    fn pointer_selection_and_semantic_name_cover_core_mouse_and_screen_reader_flow() {
        let record = test_ui_record(9, "来自编辑器的内容");
        let page = SearchPage {
            total: 1,
            items: vec![record.clone()],
            next_offset: None,
        };
        let service = ApplicationService::new(
            FakeHistory::with_page(page),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Pointer(PointerInput::SelectResult { index: 0 }));

        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));
        let semantic = shell.ui_state().semantic_name_for_result(0).unwrap();
        assert!(semantic.name.contains("来自编辑器的内容"));
        assert!(semantic.name.contains("文本"));
        assert!(semantic.description.contains("文本"));
        assert!(semantic.description.contains("来源: 编辑器"));
        assert!(semantic
            .description
            .contains("复制时间: 1970-01-01 00:00:00 UTC"));
    }

    /// 重启恢复的缩略图键应能解析后台 worker 生成的缩略图
    #[test]
    fn restored_thumbnail_keys_resolve_background_worker_artifact() {
        use lumaclip_application::{
            AsyncThumbnailStore, ClipboardObservation, ClipboardRepresentation,
            ClipboardRepresentations, ThumbnailPort,
        };

        // 真实 PNG 字节用于验证重启恢复键能命中后台 worker 的缩略图产物
        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![
                    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49,
                    0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04,
                    0x00, 0x00, 0x00, 0xb5, 0x1c, 0x0c, 0x02, 0x00, 0x00, 0x00, 0x0b, 0x49, 0x44,
                    0x41, 0x54, 0x78, 0xda, 0x63, 0x64, 0xf8, 0x0f, 0x00, 0x01, 0x05, 0x01, 0x01,
                    0x27, 0x18, 0xe3, 0x66, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
                    0x42, 0x60, 0x82,
                ],
            }]),
            None,
            1,
        );
        let key = ThumbnailCache::key(&observation).unwrap();
        let mut store = AsyncThumbnailStore::new(1);
        let cache = store.cache();
        store.schedule(&observation).unwrap();
        assert!(cache.wait_for_keys(std::slice::from_ref(&key), Duration::from_secs(5)));

        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service)
            .with_thumbnail_cache(cache)
            .with_thumbnail_keys([(42, key)]);

        assert!(shell.thumbnail_artifacts().contains_key(&42));
    }

    /// 验证删除结果会同步失效壳持有的缩略图缓存，而不只是清理映射
    #[test]
    fn deleting_history_entry_invalidates_shell_thumbnail_cache() {
        use lumaclip_application::{
            AsyncThumbnailStore, ClipboardRepresentation, ClipboardRepresentations, ThumbnailPort,
        };

        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3, 4],
            }]),
            None,
            1,
        );
        let key = ThumbnailCache::key(&observation).unwrap();
        let mut store = AsyncThumbnailStore::new_with_generator(1, |observation| {
            let key = ThumbnailCache::key(observation)?;
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 8,
                height: 8,
            })
        });
        let cache = store.cache();
        store.schedule(&observation).unwrap();
        assert!(cache.wait_for_keys(std::slice::from_ref(&key), Duration::from_secs(5)));

        let service = ApplicationService::new(
            FakeHistory::with_record(test_ui_record(1, "thumbnail owner")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service)
            .with_thumbnail_cache(cache.clone())
            .with_thumbnail_keys([(1, key.clone())]);
        assert!(shell.thumbnail_artifacts().contains_key(&1));

        let events = shell.handle_tray(TrayCommand::ClearHistory);

        assert_eq!(events, vec![UiEvent::ClipboardDeleted { id: 1 }]);
        assert!(!shell.thumbnail_keys.contains_key(&1));
        assert!(shell.thumbnail_artifacts().is_empty());
        assert!(cache.get(&key).is_none());
    }

    /// 图片单删与批删撤销后应即时同步壳映射，并由后台 worker 重新产出缩略图
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn undo_delete_syncs_thumbnail_keys_and_artifacts_without_restart() {
        use lumaclip_application::{
            AsyncThumbnailStore, ClipboardRepresentation, ClipboardRepresentations,
            MAX_THUMBNAIL_RECOVERY_BATCH_BYTES,
        };

        let store = AsyncThumbnailStore::new_with_generator(8, |observation| {
            let key = ThumbnailCache::key(observation)?;
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 8,
                height: 8,
            })
        });
        let cache = store.cache();
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(4, MAX_THUMBNAIL_RECOVERY_BATCH_BYTES);
        let mut shell = GpuiResidentShell::new(service).with_thumbnail_cache(cache.clone());
        shell.handle_tray(TrayCommand::OpenLibrary);

        let observations = [
            ClipboardObservation::with_representations(
                ClipboardRepresentations::new([ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![51, 1],
                }]),
                None,
                1,
            ),
            ClipboardObservation::with_representations(
                ClipboardRepresentations::new([ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![51, 2],
                }]),
                None,
                2,
            ),
        ];
        let keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let mut ids = Vec::new();
        for observation in &observations {
            let events = shell.handle_capture(observation.clone());
            let id = match events.as_slice() {
                [UiEvent::ClipboardAdded(record)] => record.id,
                other => panic!("应产生新增事件，实际为 {other:?}"),
            };
            ids.push(id);
        }
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));
        assert!(shell.thumbnail_artifacts().contains_key(&ids[0]));
        assert!(shell.thumbnail_artifacts().contains_key(&ids[1]));

        let single_index = shell
            .view()
            .library
            .results
            .iter()
            .position(|record| record.id == ids[0])
            .expect("单删目标应位于 Library 结果中");
        let deleted = shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult {
            index: single_index,
        }));
        assert_eq!(
            deleted,
            vec![
                UiEvent::ClipboardDeleted { id: ids[0] },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(!shell.thumbnail_keys.contains_key(&ids[0]));
        assert!(cache.get(&keys[0]).is_none());

        let undo = shell.handle_input(ShellInput::Pointer(PointerInput::UndoDelete));
        assert!(undo.iter().any(
            |event| matches!(event, UiEvent::ClipboardRestored(record) if record.id == ids[0])
        ));
        assert!(
            shell.thumbnail_keys.contains_key(&ids[0]),
            "ClipboardRestored 后壳层应立即重建缩略图映射"
        );
        let _ = shell.advance_thumbnail_recovery();
        assert!(cache.wait_for_keys(std::slice::from_ref(&keys[0]), Duration::from_secs(5)));
        assert!(shell.thumbnail_artifacts().contains_key(&ids[0]));

        for id in &ids {
            let index = shell
                .view()
                .library
                .results
                .iter()
                .position(|record| record.id == *id)
                .expect("批删目标应位于 Library 结果中");
            let _ =
                shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection { index }));
        }
        let batch_deleted = shell.handle_input(ShellInput::Pointer(PointerInput::DeleteSelected));
        assert_eq!(
            batch_deleted
                .iter()
                .filter(|event| matches!(event, UiEvent::ClipboardDeleted { .. }))
                .count(),
            2
        );
        assert!(batch_deleted.contains(&UiEvent::DeleteUndoAvailable { count: 2 }));
        assert!(shell.thumbnail_artifacts().is_empty());

        let batch_undo = shell.handle_input(ShellInput::Pointer(PointerInput::UndoDelete));
        assert_eq!(
            batch_undo
                .iter()
                .filter(|event| matches!(event, UiEvent::DeleteUndoCompleted { .. }))
                .count(),
            1
        );
        for id in &ids {
            assert!(
                shell.thumbnail_keys.contains_key(id),
                "批量撤销后每个恢复条目都应立即拥有缓存键"
            );
        }
        let _ = shell.advance_thumbnail_recovery();
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));
        for id in &ids {
            assert!(shell.thumbnail_artifacts().contains_key(id));
        }
    }

    /// 宿主的空闲 tick 应逐批推进启动恢复，并把新键同步到壳层
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn resident_runtime_idle_ticks_advance_bounded_thumbnail_recovery() {
        const IMAGE_COUNT: usize = 12;
        let (entries, keys) = thumbnail_image_fixture(IMAGE_COUNT);
        let observation_bytes =
            ClipboardObservation::with_representations(entries[0].1.clone(), None, 0).size_bytes();
        let (thumbnail, cache, scheduled) = ImmediateThumbnail::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail)
        .with_thumbnail_recovery_budget(2, observation_bytes.saturating_mul(2));
        let first = service.resume_thumbnail_generation();
        assert_eq!(first.len(), 2);
        let shell = GpuiResidentShell::new(service)
            .with_thumbnail_cache(cache)
            .with_thumbnail_keys(first);
        let (mut runtime, _handle) = ResidentRuntime::channel(shell);
        assert_eq!(runtime.thumbnail_artifacts().len(), 2);

        let mut ticks = 0usize;
        while runtime.thumbnail_artifacts().len() < IMAGE_COUNT {
            let before = scheduled.lock().unwrap().len();
            runtime.dispatch_pending();
            let after = scheduled.lock().unwrap().len();
            assert!(
                after.saturating_sub(before) <= 2,
                "单次空闲 tick 只应推进一个恢复批次"
            );
            ticks += 1;
            assert!(ticks < 20, "空闲 tick 应在有限次数内覆盖全部启动图片");
        }
        runtime.dispatch_pending();
        assert_eq!(runtime.thumbnail_artifacts().len(), IMAGE_COUNT);
        assert_eq!(scheduled.lock().unwrap().len(), IMAGE_COUNT);
        let artifact_keys = runtime
            .thumbnail_artifacts()
            .into_values()
            .map(|artifact| String::from_utf8(artifact.data).unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(artifact_keys, keys.into_iter().collect::<HashSet<_>>());
    }

    /// 快速选择器加载下一页结果时也应继续推进启动缩略图恢复
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn quick_picker_load_more_advances_thumbnail_recovery() {
        let (entries, keys) = thumbnail_image_fixture(110);
        let observation_bytes =
            ClipboardObservation::with_representations(entries[0].1.clone(), None, 0).size_bytes();
        let (thumbnail, cache, scheduled) = ImmediateThumbnail::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default())
        .with_thumbnail(thumbnail)
        .with_thumbnail_recovery_budget(2, observation_bytes.saturating_mul(2));
        let first = service.resume_thumbnail_generation();
        assert_eq!(first.len(), 2);
        let mut shell = GpuiResidentShell::new(service)
            .with_thumbnail_cache(cache)
            .with_thumbnail_keys(first);

        shell.handle_input(ShellInput::GlobalHotkey);
        assert_eq!(shell.view().ui.picker.results.len(), 100);
        for _ in 0..100 {
            shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        }
        assert_eq!(shell.view().ui.focus(), FocusTarget::Result(99));
        let before_load_more = scheduled.lock().unwrap().len();
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(shell.view().ui.picker.results.len(), 110);
        assert_eq!(
            scheduled.lock().unwrap().len(),
            before_load_more + 2,
            "加载下一页应推进下一批缩略图恢复"
        );
        let artifact_keys = shell
            .thumbnail_artifacts()
            .into_values()
            .map(|artifact| String::from_utf8(artifact.data).unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(artifact_keys.len(), 6);
        assert!(artifact_keys.iter().all(|key| keys.contains(key)));
    }

    /// 验证删除结果后焦点越界会夹紧到最后有效结果，空列表回到搜索框
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn ui_state_clamps_focus_after_deleting_results_until_search() {
        let mut ui = UiState::default();
        ui.picker.results = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        ui.picker.focused = FocusTarget::Result(2);

        ui.apply_event(&UiEvent::ClipboardDeleted { id: 1 });
        assert_eq!(ui_record_ids(&ui.picker.results), [2, 3]);
        assert_eq!(ui.focus(), FocusTarget::Result(1));

        ui.apply_event(&UiEvent::ClipboardDeleted { id: 2 });
        assert_eq!(ui_record_ids(&ui.picker.results), [3]);
        assert_eq!(ui.focus(), FocusTarget::Result(0));

        ui.apply_event(&UiEvent::ClipboardDeleted { id: 3 });
        assert!(ui.picker.results.is_empty());
        assert_eq!(ui.focus(), FocusTarget::Search);
    }

    /// 验证删除预览中的条目会清除预览并聚焦相邻有效结果或搜索框
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn ui_state_deleting_previewed_record_clears_preview_and_selects_neighbor() {
        let mut ui = UiState::default();
        ui.picker.results = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        ui.picker.focused = FocusTarget::Result(1);
        assert_eq!(ui.handle_key(KeyInput::Space), PickerAction::Noop);
        assert!(ui.picker.preview_visible);
        assert!(!ui.picker.plain_text_preview);
        assert_eq!(ui.focus(), FocusTarget::Preview);
        assert_eq!(ui.picker.preview_record().map(|record| record.id), Some(2));

        ui.apply_event(&UiEvent::ClipboardDeleted { id: 2 });
        assert_eq!(ui_record_ids(&ui.picker.results), [1, 3]);
        assert!(!ui.picker.preview_visible);
        assert!(!ui.picker.plain_text_preview);
        assert!(ui.picker.preview_record().is_none());
        assert_eq!(ui.focus(), FocusTarget::Result(1));
        assert!(ui.focus_is_visible());

        // 纯文本预览中删除最后一条，焦点回退到前一条相邻结果
        let mut tail = UiState::default();
        tail.picker.results = vec![test_ui_record(1, "one"), test_ui_record(2, "two")];
        tail.picker.focused = FocusTarget::Result(1);
        tail.handle_key(KeyInput::ShiftSpace);
        assert!(tail.picker.plain_text_preview);
        tail.apply_event(&UiEvent::ClipboardDeleted { id: 2 });
        assert_eq!(ui_record_ids(&tail.picker.results), [1]);
        assert!(!tail.picker.preview_visible);
        assert!(!tail.picker.plain_text_preview);
        assert_eq!(tail.focus(), FocusTarget::Result(0));

        // 即使焦点已离开预览区，删除预览条目仍清除预览并聚焦相邻结果
        let mut detached = UiState::default();
        detached.picker.results = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        detached.picker.focused = FocusTarget::Result(1);
        detached.handle_key(KeyInput::Space);
        detached.picker.focused = FocusTarget::Result(0);
        detached.apply_event(&UiEvent::ClipboardDeleted { id: 2 });
        assert!(!detached.picker.preview_visible);
        assert!(detached.picker.preview_record().is_none());
        assert_eq!(detached.focus(), FocusTarget::Result(1));

        // 删除非预览条目时保留仍有效的预览状态
        let mut kept = UiState::default();
        kept.picker.results = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        kept.picker.focused = FocusTarget::Result(1);
        kept.handle_key(KeyInput::Space);
        kept.apply_event(&UiEvent::ClipboardDeleted { id: 1 });
        assert!(kept.picker.preview_visible);
        assert_eq!(
            kept.picker.preview_record().map(|record| record.id),
            Some(2)
        );
        assert_eq!(kept.focus(), FocusTarget::Preview);

        // 唯一的预览条目被删后回到搜索框
        let mut single = UiState::default();
        single.picker.results = vec![test_ui_record(7, "solo")];
        single.picker.focused = FocusTarget::Result(0);
        single.handle_key(KeyInput::Space);
        single.apply_event(&UiEvent::ClipboardDeleted { id: 7 });
        assert!(single.picker.results.is_empty());
        assert!(!single.picker.preview_visible);
        assert_eq!(single.focus(), FocusTarget::Search);
    }

    /// 验证批量删除事件序列保持 Library 选择集与 Quick Picker 焦点一致
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn library_and_ui_state_sync_selected_ids_and_focus_across_batch_deletions() {
        let mut ui = UiState::default();
        let mut library = LibraryState::default();
        ui.picker.results = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        ui.picker.focused = FocusTarget::Result(2);
        library.results = ui.picker.results.clone();
        library.selected_ids = vec![1, 2, 3];

        let single = UiEvent::ClipboardDeleted { id: 1 };
        ui.apply_event(&single);
        library.apply_event(&single);
        assert_eq!(ui_record_ids(&ui.picker.results), [2, 3]);
        assert_eq!(ui_record_ids(&library.results), [2, 3]);
        assert_eq!(ui.focus(), FocusTarget::Result(1));
        assert_eq!(library.selected_ids, vec![2, 3]);
        assert!(!library.is_selected(1));

        let first_batch = UiEvent::ClipboardDeleted { id: 2 };
        ui.apply_event(&first_batch);
        library.apply_event(&first_batch);
        assert_eq!(ui_record_ids(&ui.picker.results), [3]);
        assert_eq!(ui.focus(), FocusTarget::Result(0));
        assert_eq!(library.selected_ids, vec![3]);

        let second_batch = UiEvent::ClipboardDeleted { id: 3 };
        ui.apply_event(&second_batch);
        library.apply_event(&second_batch);
        assert!(ui.picker.results.is_empty());
        assert!(library.results.is_empty());
        assert!(library.selected_ids.is_empty());
        assert_eq!(ui.focus(), FocusTarget::Search);
    }

    /// 验证 Tab 与 Shift+Tab 在搜索框、结果、预览和锁定按钮之间完整循环
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn quick_picker_cycle_focus_wraps_through_search_results_preview_and_lock() {
        let mut picker = QuickPickerState::default();
        picker.results = vec![
            test_ui_record(1, "first"),
            test_ui_record(2, "second"),
            test_ui_record(3, "third"),
        ];
        picker.preview_visible = true;

        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(0))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(1))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(2))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Preview)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Lock)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Search)
        );

        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Lock)
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Preview)
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Result(2))
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Result(1))
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Result(0))
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Search)
        );
        assert!(picker.focus_is_visible());

        // 从最后一条结果打开预览后，Shift+Tab 必须能离开预览区
        let mut from_preview = QuickPickerState::default();
        from_preview.results = vec![
            test_ui_record(1, "first"),
            test_ui_record(2, "second"),
            test_ui_record(3, "third"),
        ];
        from_preview.focused = FocusTarget::Result(2);
        assert_eq!(from_preview.handle_key(KeyInput::Space), PickerAction::Noop);
        assert_eq!(from_preview.focus(), FocusTarget::Preview);
        assert_eq!(
            from_preview.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Result(2))
        );

        // 无预览时焦点仍在搜索框、结果和锁定按钮之间循环
        picker.preview_visible = false;
        picker.focused = FocusTarget::Search;
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Lock)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Search)
        );
    }

    /// 验证快速选择器锁默认解锁，键盘与指针都能切换并保持状态
    #[test]
    fn quick_picker_lock_toggles_from_keyboard_and_pointer() {
        let mut ui = UiState::default();

        assert!(!ui.picker.is_locked());
        assert_eq!(
            ui.handle_key(KeyInput::ToggleLock),
            PickerAction::ToggleLock { locked: true }
        );
        assert!(ui.picker.is_locked());
        assert_eq!(
            ui.handle_pointer(PointerInput::ToggleLock),
            PickerAction::ToggleLock { locked: false }
        );
        assert!(!ui.picker.is_locked());
        assert_eq!(ui.focus(), FocusTarget::Lock);
        assert!(ui.focus_is_visible());
    }

    /// 验证锁按钮可通过 Tab 到达并可由 Enter 或 Space 切换
    #[test]
    fn quick_picker_cycle_reaches_lock_button_and_activates_by_keyboard() {
        let mut picker = QuickPickerState::default();
        picker.results = vec![test_ui_record(1, "first"), test_ui_record(2, "second")];

        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(0))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(1))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Lock)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Search)
        );

        picker.focused = FocusTarget::Lock;
        assert_eq!(
            picker.handle_key(KeyInput::Enter),
            PickerAction::ToggleLock { locked: true }
        );
        assert!(picker.is_locked());
        assert_eq!(
            picker.handle_key(KeyInput::Space),
            PickerAction::ToggleLock { locked: false }
        );
        assert!(!picker.is_locked());
    }

    /// 验证显式打开新选择器会重置持久锁状态并恢复搜索焦点
    #[test]
    fn quick_picker_explicit_open_resets_lock_state() {
        let mut picker = QuickPickerState::default();
        picker.set_locked(true);
        picker.focused = FocusTarget::Lock;

        assert_eq!(
            picker.open(),
            PickerAction::FocusChanged(FocusTarget::Search)
        );
        assert!(!picker.is_locked());
        assert_eq!(picker.focus(), FocusTarget::Search);
    }

    /// 验证锁定按钮在中文和英文界面均有可读动作名与状态说明
    #[test]
    fn quick_picker_lock_semantics_are_localized() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);
        let mut ui = UiState::default();

        assert_eq!(zh.text(StringKey::LockPicker), "锁定快速选择器");
        assert_eq!(zh.text(StringKey::UnlockPicker), "解锁快速选择器");
        assert_eq!(zh.text(StringKey::PickerLocked), "快速选择器已锁定");
        assert_eq!(zh.text(StringKey::PickerUnlocked), "快速选择器未锁定");
        assert_eq!(en.text(StringKey::LockPicker), "Lock Quick Picker");
        assert_eq!(en.text(StringKey::UnlockPicker), "Unlock Quick Picker");
        assert_eq!(en.text(StringKey::PickerLocked), "Quick Picker locked");
        assert_eq!(en.text(StringKey::PickerUnlocked), "Quick Picker unlocked");

        ui.set_locale(Locale::EnUs);
        ui.picker.set_locked(true);
        let locked = ui.semantic_nodes();
        assert!(locked.iter().any(|node| {
            node.name == "Unlock Quick Picker" && node.description == "Quick Picker locked"
        }));

        ui.picker.set_locked(false);
        let unlocked = ui.semantic_nodes();
        assert!(unlocked.iter().any(|node| {
            node.name == "Lock Quick Picker" && node.description == "Quick Picker unlocked"
        }));
    }

    /// 验证快速选择器通过服务删除条目时焦点夹紧并在空列表回到搜索框
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn quick_picker_delete_events_clamp_focus_and_return_to_search() {
        let records = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [1, 2, 3]);

        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(2));

        let deleted = shell.handle_input(ShellInput::Key(KeyInput::Delete));
        assert_eq!(
            deleted,
            vec![
                UiEvent::ClipboardDeleted { id: 3 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [1, 2]);
        assert_eq!(ui_record_ids(&shell.view().library.results), [1, 2]);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(1));

        shell.handle_input(ShellInput::Key(KeyInput::Delete));
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [1]);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));

        shell.handle_input(ShellInput::Key(KeyInput::Delete));
        assert!(shell.ui_state().picker.results.is_empty());
        assert_eq!(shell.ui_state().focus(), FocusTarget::Search);
    }

    /// 验证预览中按删除键会通过服务事件清除预览并聚焦相邻条目
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn quick_picker_deleting_previewed_item_clears_preview_and_moves_focus() {
        let records = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Space));
        assert_eq!(shell.ui_state().focus(), FocusTarget::Preview);
        assert!(shell.ui_state().picker.preview_visible);

        let events = shell.handle_input(ShellInput::Key(KeyInput::Delete));
        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [1, 3]);
        assert_eq!(ui_record_ids(&shell.view().library.results), [1, 3]);
        assert!(!shell.ui_state().picker.preview_visible);
        assert!(!shell.ui_state().picker.plain_text_preview);
        assert!(shell.ui_state().picker.preview_record().is_none());
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(1));
        assert!(shell.ui_state().focus_is_visible());
    }

    /// 验证 Library 单条删除和批量删除同步选择集、结果与焦点
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn library_delete_and_batch_delete_keep_selection_and_picker_in_sync() {
        let records = vec![
            test_ui_record(1, "one"),
            test_ui_record(2, "two"),
            test_ui_record(3, "three"),
        ];
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection {
            index: 0,
        }));
        shell.handle_input(ShellInput::Pointer(PointerInput::ToggleSelection {
            index: 2,
        }));
        assert_eq!(shell.view().library.selected_ids, vec![1, 3]);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(2));

        let events =
            shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 1 }));
        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&shell.view().library.results), [1, 3]);
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [1, 3]);
        assert_eq!(shell.view().library.selected_ids, vec![1, 3]);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(1));

        let events =
            shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&shell.view().library.results), [3]);
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [3]);
        assert_eq!(shell.view().library.selected_ids, vec![3]);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));

        let events = shell.handle_input(ShellInput::Pointer(PointerInput::DeleteSelected));
        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardDeleted { id: 3 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(shell.view().library.results.is_empty());
        assert!(shell.ui_state().picker.results.is_empty());
        assert!(shell.view().library.selected_ids.is_empty());
        assert_eq!(shell.ui_state().focus(), FocusTarget::Search);
    }

    /// 删除撤销可用性应驱动按钮状态、语义名称、动作与中英文状态文案
    #[test]
    fn delete_undo_state_controls_visibility_semantics_actions_and_localization() {
        let mut ui = UiState::default();
        assert!(!ui.picker.delete_undo_available);
        assert_eq!(ui.handle_key(KeyInput::UndoDelete), PickerAction::Noop);
        assert_eq!(
            ui.handle_pointer(PointerInput::UndoDelete),
            PickerAction::Noop
        );

        ui.apply_event(&UiEvent::DeleteUndoAvailable { count: 2 });
        assert!(ui.picker.delete_undo_available);
        assert_eq!(ui.picker.delete_undo_count, 2);
        assert_eq!(
            ui.handle_key(KeyInput::UndoDelete),
            PickerAction::UndoDelete
        );
        assert_eq!(
            ui.handle_pointer(PointerInput::UndoDelete),
            PickerAction::UndoDelete
        );
        assert_eq!(ui.status_message.as_deref(), Some("2 项已删除，可撤销"));
        let zh_nodes = ui.semantic_nodes();
        assert!(zh_nodes.iter().any(|node| {
            node.name == "撤销删除" && node.description == "2 项已删除，可撤销"
        }));

        ui.set_locale(Locale::EnUs);
        let en_nodes = ui.semantic_nodes();
        assert!(en_nodes.iter().any(|node| {
            node.name == "Undo delete" && node.description == "2 deleted, undo available"
        }));
        assert!(en_nodes.iter().all(|node| {
            !contains_cjk_for_test(&node.name) && !contains_cjk_for_test(&node.description)
        }));

        ui.apply_event(&UiEvent::DeleteUndoCompleted { count: 2 });
        assert!(!ui.picker.delete_undo_available);
        assert_eq!(ui.picker.delete_undo_count, 0);
        assert_eq!(ui.status_message.as_deref(), Some("Restored 2 items"));
        assert_eq!(ui.handle_key(KeyInput::UndoDelete), PickerAction::Noop);
        assert!(!ui
            .semantic_nodes()
            .iter()
            .any(|node| node.name == "Undo delete"));

        ui.apply_event(&UiEvent::DeleteUndoAvailable { count: 1 });
        ui.apply_event(&UiEvent::DeleteUndoUnavailable);
        assert!(!ui.picker.delete_undo_available);
        assert_eq!(ui.status_message.as_deref(), Some("No deletion to undo"));
        assert_eq!(
            Localizer::new(Locale::ZhCn).text(StringKey::UndoDelete),
            "撤销删除"
        );
        assert_eq!(
            Localizer::new(Locale::EnUs).format_count(StringKey::DeleteUndoCompletedStatus, 3),
            "Restored 3 items"
        );
    }

    /// Quick Picker 与 Library 的键盘和指针入口都应恢复最近删除条目
    #[test]
    fn quick_picker_and_library_keyboard_pointer_can_undo_delete() {
        let first = test_ui_record(1, "undo one");
        let second = test_ui_record(2, "undo two");

        let service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second.clone()]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut picker = GpuiResidentShell::new(service);
        picker.handle_input(ShellInput::GlobalHotkey);
        picker.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(
            picker.handle_input(ShellInput::Key(KeyInput::Delete)),
            vec![
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(picker.ui_state().picker.delete_undo_available);
        assert_eq!(
            picker.handle_input(ShellInput::Key(KeyInput::UndoDelete)),
            vec![
                UiEvent::ClipboardRestored(first.clone()),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&picker.ui_state().picker.results), [1, 2]);
        assert!(!picker.ui_state().picker.delete_undo_available);

        picker.handle_input(ShellInput::Key(KeyInput::Delete));
        let pointer_events = picker.handle_input(ShellInput::Pointer(PointerInput::UndoDelete));
        assert_eq!(
            pointer_events,
            vec![
                UiEvent::ClipboardRestored(first.clone()),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&picker.ui_state().picker.results), [1, 2]);

        let service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second.clone()]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut library = GpuiResidentShell::new(service);
        library.handle_tray(TrayCommand::OpenLibrary);
        library.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert_eq!(
            library.handle_input(ShellInput::Pointer(PointerInput::UndoDelete)),
            vec![
                UiEvent::ClipboardRestored(first.clone()),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&library.view().library.results), [1, 2]);

        library.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert_eq!(
            library.handle_input(ShellInput::Key(KeyInput::UndoDelete)),
            vec![
                UiEvent::ClipboardRestored(first),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&library.view().library.results), [1, 2]);
        assert!(library
            .handle_input(ShellInput::Pointer(PointerInput::UndoDelete))
            .is_empty());
    }

    /// 快速选择器的撤销按钮必须进入 Tab 顺序并可通过 Enter 激活恢复
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn quick_picker_tab_focuses_undo_delete_and_enter_restores_deleted_record() {
        let first = test_ui_record(1, "undo one");
        let second = test_ui_record(2, "undo two");
        let service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second.clone()]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenHistory);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Delete));
        assert!(shell.ui_state().picker.delete_undo_available);

        shell.handle_input(ShellInput::Key(KeyInput::ShiftTab));
        assert_eq!(
            shell.ui_state().focus(),
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
        );
        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardRestored(first),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [1, 2]);
        assert!(!shell.ui_state().picker.delete_undo_available);
    }

    /// 清空历史与退出后删除撤销入口必须消失且不再恢复旧条目
    #[test]
    fn clear_history_and_quit_invalidate_shell_delete_undo() {
        let service = ApplicationService::new(
            FakeHistory::with_records([test_ui_record(1, "one"), test_ui_record(2, "two")]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert!(shell.ui_state().picker.delete_undo_available);

        let cleared = shell.handle_tray(TrayCommand::ClearHistory);
        assert_eq!(
            cleared,
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoUnavailable,
            ]
        );
        assert!(!shell.ui_state().picker.delete_undo_available);
        assert!(shell.view().library.results.is_empty());
        assert!(shell
            .handle_input(ShellInput::Key(KeyInput::UndoDelete))
            .is_empty());
        assert!(shell.view().library.results.is_empty());

        let service = ApplicationService::new(
            FakeHistory::with_record(test_ui_record(5, "quit item")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut quitting = GpuiResidentShell::new(service);
        quitting.handle_tray(TrayCommand::OpenLibrary);
        quitting.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert!(quitting.ui_state().picker.delete_undo_available);
        quitting.handle_tray(TrayCommand::Quit);
        assert!(!quitting.ui_state().picker.delete_undo_available);
        assert!(quitting
            .handle_input(ShellInput::Key(KeyInput::UndoDelete))
            .is_empty());
        assert!(quitting.view().library.results.is_empty());
    }

    /// 验证自动粘贴失败会保留快速选择器提示，写回已完成且 Esc 可关闭
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn quick_picker_paste_failure_keeps_picker_visible_until_escape() {
        let record = test_ui_record(1, "paste target");
        let service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::failing("auto_paste_failed", "权限不足"),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [record.id]);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));

        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(
            matches!(
                events.as_slice(),
                [
                    UiEvent::ClipboardWriteCompleted { id: write_id },
                    UiEvent::PasteFailed {
                        id: failed_id,
                        reason,
                    }
                ] if *write_id == record.id
                    && *failed_id == record.id
                    && *reason == clipboard_domain::PasteFailureReason::PermissionDenied
            ),
            "实际事件：{events:?}"
        );
        assert!(shell.view().quick_picker_visible);
        assert!(!shell.view().library_visible);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));
        assert!(shell.ui_state().focus_is_visible());
        assert_eq!(
            shell.ui_state().status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：权限不足")
        );

        let close_events = shell.handle_input(ShellInput::Escape);
        assert!(close_events.is_empty());
        assert!(!shell.view().quick_picker_visible);
        assert!(shell.view().running);
    }

    /// 验证英文界面的自动粘贴失败提示使用本地化原因且不泄漏中文
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn english_quick_picker_paste_failure_shows_localized_reason() {
        let record = test_ui_record(2, "paste target");
        let service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded(
                "auto_paste",
                lumaclip_application::CapabilityUnavailableReason::AutoPastePermissionUnavailable,
            ),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::SetLocale(Locale::EnUs));
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));

        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. })));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
        assert!(shell.view().quick_picker_visible);
        let message = shell.ui_state().status_message.clone().unwrap_or_default();
        assert_eq!(
            message,
            "Clipboard updated; automatic paste failed: The automatic paste backend is unavailable on this platform"
        );
        assert!(!contains_cjk_for_test(&message), "实际提示：{message}");
    }

    /// 验证从预览区选择失败后会清除预览并把焦点恢复到有效结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn selecting_from_preview_paste_failure_restores_result_focus() {
        let records = vec![test_ui_record(1, "first"), test_ui_record(2, "second")];
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::failing("auto_paste_failed", "权限不足"),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        shell.handle_input(ShellInput::Key(KeyInput::Space));
        assert_eq!(shell.ui_state().focus(), FocusTarget::Preview);
        assert!(shell.ui_state().picker.preview_visible);

        let events = shell.handle_input(ShellInput::Key(KeyInput::ShiftEnter));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::PasteFailed { id, .. } if *id == 2)));
        assert!(shell.view().quick_picker_visible);
        assert!(!shell.ui_state().picker.preview_visible);
        assert!(!shell.ui_state().picker.plain_text_preview);
        // 自动粘贴失败后当前页刷新，最近使用的选中条目移到顶部并保持焦点
        assert_eq!(ui_record_ids(&shell.ui_state().picker.results), [2, 1]);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));
        assert!(shell.ui_state().focus_is_visible());
    }

    /// 验证 Library 键盘与鼠标选择失败时都会呈现可见的快速选择器提示
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn library_selection_paste_failure_opens_quick_picker_with_status() {
        let record = test_ui_record(4, "library target");
        let build_service = || {
            ApplicationService::new(
                FakeHistory::with_record(record.clone()),
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::failing("auto_paste_failed", "权限不足"),
                FakeCapabilities::available(),
            )
            .with_hotkey(FakeGlobalHotkey::default())
        };

        let mut shell = GpuiResidentShell::new(build_service());
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. })));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
        assert!(!shell.view().library_visible);
        assert!(shell.view().quick_picker_visible);
        assert_eq!(shell.ui_state().focus(), FocusTarget::Result(0));
        assert!(shell.ui_state().focus_is_visible());
        assert_eq!(
            shell.ui_state().status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：权限不足")
        );
        assert!(shell.handle_input(ShellInput::Escape).is_empty());
        assert!(!shell.view().quick_picker_visible);

        let mut pointer_shell = GpuiResidentShell::new(build_service());
        pointer_shell.handle_tray(TrayCommand::OpenLibrary);
        let events = pointer_shell
            .handle_input(ShellInput::Pointer(PointerInput::SelectResult { index: 0 }));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
        assert!(!pointer_shell.view().library_visible);
        assert!(pointer_shell.view().quick_picker_visible);
        assert!(pointer_shell.ui_state().focus_is_visible());
        assert!(matches!(
            pointer_shell.ui_state().focus(),
            FocusTarget::Result(0) | FocusTarget::Search
        ));
        assert_eq!(
            pointer_shell.ui_state().status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：权限不足")
        );
    }

    /// 验证没有自动粘贴失败时选择条目仍按原行为隐藏界面
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn selection_without_paste_failure_still_hides_picker() {
        let record = test_ui_record(5, "success target");
        let service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_input(ShellInput::GlobalHotkey);
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));

        let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::PasteCompleted { .. })));
        assert!(!shell.view().quick_picker_visible);
        assert!(!shell.view().library_visible);
    }

    /// 验证三个新增稳定错误码在中文与英文界面都有本地化提示
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn english_ui_localizes_clipboard_and_platform_error_codes() {
        let cases = [
            (
                "clipboard_write_failed",
                "Failed to write to the clipboard",
                "剪切板写入失败",
            ),
            (
                "platform_command_failed",
                "A platform command failed",
                "平台命令执行失败",
            ),
            (
                "native_clipboard_unavailable",
                "The native clipboard is unavailable in the current desktop session",
                "原生剪切板在当前桌面会话不可用",
            ),
        ];
        for (code, english, chinese) in cases {
            let mut en = UiState::default();
            en.set_locale(Locale::EnUs);
            en.apply_event(&UiEvent::Error {
                code: clipboard_domain::ErrorCode::from_code(code),
            });
            assert_eq!(en.status_message.as_deref(), Some(english), "code={code}");
            assert!(!contains_cjk_for_test(english));

            let mut zh = UiState::default();
            zh.apply_event(&UiEvent::Error {
                code: clipboard_domain::ErrorCode::from_code(code),
            });
            assert_eq!(zh.status_message.as_deref(), Some(chinese), "code={code}");
        }
    }

    /// 验证自动粘贴失败原因在英文界面映射强类型枚举并约束未知后备
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn english_ui_localizes_paste_failed_reason_without_leaking_chinese() {
        let mut en = UiState::default();
        en.set_locale(Locale::EnUs);
        en.apply_event(&UiEvent::PasteFailed {
            id: 1,
            reason: clipboard_domain::PasteFailureReason::AccessibilityRequired,
        });
        let message = en.status_message.clone().unwrap_or_default();
        assert!(message.contains("Clipboard updated"));
        assert!(message.contains("automatic paste failed"));
        assert!(
            message.contains("Accessibility permission is required"),
            "实际提示：{message}"
        );
        assert!(!contains_cjk_for_test(&message), "实际提示：{message}");

        en.apply_event(&UiEvent::PasteFailed {
            id: 2,
            reason: clipboard_domain::PasteFailureReason::PermissionDenied,
        });
        let message = en.status_message.clone().unwrap_or_default();
        assert!(
            message.contains("Permission is insufficient"),
            "实际提示：{message}"
        );
        assert!(!contains_cjk_for_test(&message));

        en.apply_event(&UiEvent::PasteFailed {
            id: 3,
            reason: clipboard_domain::PasteFailureReason::Unknown,
        });
        assert_eq!(
            en.status_message.as_deref(),
            Some("Clipboard updated; automatic paste failed: reason unavailable")
        );

        en.apply_event(&UiEvent::PasteFailed {
            id: 4,
            reason: clipboard_domain::PasteFailureReason::from_code(
                "Target application rejected paste",
            ),
        });
        assert_eq!(
            en.status_message.as_deref(),
            Some("Clipboard updated; automatic paste failed: reason unavailable")
        );

        let mut zh = UiState::default();
        zh.apply_event(&UiEvent::PasteFailed {
            id: 6,
            reason: clipboard_domain::PasteFailureReason::PermissionDenied,
        });
        assert_eq!(
            zh.status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：权限不足")
        );

        zh.apply_event(&UiEvent::PasteFailed {
            id: 7,
            reason: clipboard_domain::PasteFailureReason::Unknown,
        });
        assert_eq!(
            zh.status_message.as_deref(),
            Some("剪切板已写回，自动粘贴失败：原因不可用")
        );

        zh.apply_event(&UiEvent::PasteFailed {
            id: 8,
            reason: clipboard_domain::PasteFailureReason::from_code(
                "Unknown /Users/private/secret clipboard-secret-body",
            ),
        });
        let message = zh.status_message.clone().unwrap_or_default();
        assert_eq!(message, "剪切板已写回，自动粘贴失败：原因不可用");
        assert!(!message.contains("/Users/private"));
        assert!(!message.contains("clipboard-secret-body"));
    }

    /// 验证可复用的不可用原因本地化辅助函数覆盖已知原因和未知后备
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn localized_unavailable_reason_maps_typed_reasons_in_both_locales() {
        use lumaclip_application::CapabilityUnavailableReason;

        assert_eq!(
            localized_unavailable_reason(
                Locale::EnUs,
                CapabilityUnavailableReason::MacosAccessibilityRequired
            ),
            "Accessibility permission is required"
        );
        assert_eq!(
            localized_unavailable_reason(
                Locale::EnUs,
                CapabilityUnavailableReason::WaylandAutoPasteUnsupported
            ),
            "The Wayland compositor does not guarantee automatic paste. Paste manually"
        );
        assert_eq!(
            localized_unavailable_reason(
                Locale::ZhCn,
                CapabilityUnavailableReason::MacosAccessibilityRequired
            ),
            "未获得 macOS Accessibility 辅助功能权限"
        );
        assert_eq!(
            localized_unavailable_reason(Locale::EnUs, CapabilityUnavailableReason::Unknown),
            "reason unavailable"
        );
        assert_eq!(
            localized_unavailable_reason(Locale::ZhCn, CapabilityUnavailableReason::Unknown),
            "原因不可用"
        );
        assert_eq!(
            localized_unavailable_reason(
                Locale::EnUs,
                CapabilityUnavailableReason::MacosPasteboardFallbackPlainTextOnly
            ),
            "AppKit NSPasteboard is unavailable; clipboard sensitivity markers cannot be read safely and pbpaste/pbcopy only support plain-text writeback"
        );
        assert_eq!(
            localized_unavailable_reason(
                Locale::EnUs,
                CapabilityUnavailableReason::MacosHotkeyLoopNotConnected
            ),
            "The macOS global shortcut service is not connected"
        );
        assert_eq!(
            localized_unavailable_reason(
                Locale::EnUs,
                CapabilityUnavailableReason::GlobalHotkeyBoundaryNotConnected
            ),
            "The global shortcut interface is not connected on this platform"
        );
    }

    /// 验证 Library 内容类型与固定筛选在会话内跨切页与开关窗保留，重启重置且不影响 Quick Picker
    #[test]
    fn library_filters_combine_with_search_persist_in_session_and_reset_on_restart() {
        let mut text_item = test_ui_record(1, "alpha text");
        text_item.kind = ClipKind::Text;
        let mut html_pinned = test_ui_record(2, "alpha html");
        html_pinned.kind = ClipKind::Html;
        html_pinned.pinned = true;
        let mut html_unpinned = test_ui_record(3, "beta html");
        html_unpinned.kind = ClipKind::Html;
        let mut image_pinned = test_ui_record(4, "image");
        image_pinned.kind = ClipKind::Image;
        image_pinned.pinned = true;

        let service = ApplicationService::new(
            FakeHistory::with_records([
                text_item.clone(),
                html_pinned.clone(),
                html_unpinned.clone(),
                image_pinned.clone(),
            ]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(shell.view().library.results.len(), 4);

        shell.handle_input(ShellInput::Pointer(PointerInput::SetLibraryKindFilter(
            Some(ClipKind::Html),
        )));
        shell.handle_input(ShellInput::Pointer(PointerInput::SetLibraryPinnedFilter(
            PinnedFilter::PinnedOnly,
        )));
        assert_eq!(shell.view().library.kind_filter, Some(ClipKind::Html));
        assert_eq!(shell.view().library.pinned_filter, PinnedFilter::PinnedOnly);
        assert_eq!(ui_record_ids(&shell.view().library.results), vec![2]);

        shell.handle_input(ShellInput::TextInput("alpha".into()));
        assert_eq!(shell.view().library.search_text, "alpha");

        // 切换到 Settings 与 Quick Picker 不得影响 Quick Picker 查询，也不得清空 Library 筛选
        shell.handle_tray(TrayCommand::OpenSettings);
        shell.handle_tray(TrayCommand::OpenHistory);
        assert_eq!(shell.ui_state().picker.results.len(), 4);
        assert_eq!(shell.view().library.kind_filter, Some(ClipKind::Html));
        assert_eq!(shell.view().library.pinned_filter, PinnedFilter::PinnedOnly);
        assert_eq!(shell.view().library.search_text, "alpha");

        // 关闭并重开 Library 后会话内筛选与搜索词仍保留
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::CloseClicked));
        assert!(!shell.view().library_visible);
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(shell.view().library.kind_filter, Some(ClipKind::Html));
        assert_eq!(shell.view().library.pinned_filter, PinnedFilter::PinnedOnly);
        assert_eq!(shell.view().library.search_text, "alpha");
        assert_eq!(ui_record_ids(&shell.view().library.results), vec![2]);

        // 一键重置清空搜索文本与全部筛选并恢复全量结果
        shell.handle_input(ShellInput::Pointer(PointerInput::ResetLibraryFilters));
        assert_eq!(shell.view().library.search_text, "");
        assert_eq!(shell.view().library.kind_filter, None);
        assert_eq!(shell.view().library.pinned_filter, PinnedFilter::All);
        assert_eq!(shell.view().library.results.len(), 4);

        // 模拟应用重启：新建壳实例必须回到默认无筛选状态（不落盘）
        let restarted = GpuiResidentShell::new(ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        ));
        assert_eq!(restarted.view().library.search_text, "");
        assert_eq!(restarted.view().library.kind_filter, None);
        assert_eq!(restarted.view().library.pinned_filter, PinnedFilter::All);
    }

    /// 验证删除撤销在 10 秒窗口内可跨关闭与重开窗口保留并成功恢复
    #[test]
    fn delete_undo_survives_window_close_and_reopen_within_window() {
        let first = test_ui_record(1, "undo across reopen");
        let second = test_ui_record(2, "remaining");
        let service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert!(shell.ui_state().picker.delete_undo_available);

        // 关闭并重新打开 Library，删除撤销槽仍可用
        shell.handle_input(ShellInput::Pointer(PointerInput::CloseClicked));
        assert!(!shell.view().library_visible);
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert!(shell.ui_state().picker.delete_undo_available);

        let restored = shell.handle_input(ShellInput::Pointer(PointerInput::UndoDelete));
        assert_eq!(
            restored,
            vec![
                UiEvent::ClipboardRestored(first),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert!(!shell.ui_state().picker.delete_undo_available);
        assert_eq!(ui_record_ids(&shell.view().library.results), vec![1, 2]);
    }

    /// 验证 Library 启用筛选时不会误删被筛选隐藏条目的缩略图映射
    #[test]
    fn library_filtered_search_does_not_prune_unmatched_thumbnail_keys() {
        let mut image_record = test_ui_record(1, "img");
        image_record.kind = ClipKind::Image;
        let text_record = test_ui_record(2, "txt");
        let cache = ThumbnailCache::new();
        let service = ApplicationService::new(
            FakeHistory::with_records([image_record, text_record]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service).with_thumbnail_cache(cache);
        shell.thumbnail_keys.insert(1, "thumb-image-1".to_owned());
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::SetLibraryKindFilter(
            Some(ClipKind::Text),
        )));
        assert_eq!(ui_record_ids(&shell.view().library.results), vec![2]);
        assert_eq!(
            shell.thumbnail_keys.get(&1).map(String::as_str),
            Some("thumb-image-1")
        );
    }

    /// 提取测试历史条目的标识序列
    ///
    /// @param records 历史条目切片
    /// @return 按原顺序排列的条目标识
    fn ui_record_ids(records: &[ClipRecord]) -> Vec<i64> {
        records.iter().map(|record| record.id).collect()
    }

    /// 判断测试文本是否包含中日韩字符或全角标点
    ///
    /// @param text 待检查文本
    /// @return 包含中文等字符时返回 `true`
    fn contains_cjk_for_test(text: &str) -> bool {
        text.chars().any(|ch| {
            matches!(
                ch,
                '\u{3000}'..='\u{303F}'
                    | '\u{3040}'..='\u{30FF}'
                    | '\u{3400}'..='\u{4DBF}'
                    | '\u{4E00}'..='\u{9FFF}'
                    | '\u{AC00}'..='\u{D7AF}'
                    | '\u{F900}'..='\u{FAFF}'
                    | '\u{FF00}'..='\u{FFEF}'
            )
        })
    }

    /// 创建 UI 测试使用的普通文本条目
    ///
    /// @param id 条目标识
    /// @param preview 条目预览文本
    /// @return 可用于 UI 状态测试的条目
    fn test_ui_record(id: i64, preview: &str) -> ClipRecord {
        ClipRecord {
            id,
            kind: ClipKind::Text,
            preview: preview.into(),
            plain_text: Some(preview.into()),
            source_app: Some(SourceApp {
                process_name: "editor".into(),
                display_name: Some("编辑器".into()),
            }),
            created_at_ms: 10,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 同步写入缓存且可记录调度观察结果的缩略图测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct ImmediateThumbnail {
        store: AsyncThumbnailStore,
        scheduled: Arc<Mutex<Vec<ClipboardObservation>>>,
    }

    impl ImmediateThumbnail {
        /// 创建测试端口及共享缓存和调度记录
        ///
        /// @return 测试端口、共享缓存与调度记录句柄
        fn new() -> (Self, ThumbnailCache, Arc<Mutex<Vec<ClipboardObservation>>>) {
            let store = AsyncThumbnailStore::new_with_generator(1, |observation| {
                let key = ThumbnailCache::key(observation)?;
                Some(ThumbnailArtifact {
                    mime_type: "image/png".into(),
                    data: key.into_bytes(),
                    width: 8,
                    height: 8,
                })
            });
            let cache = store.cache();
            let scheduled = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    store,
                    scheduled: Arc::clone(&scheduled),
                },
                cache,
                scheduled,
            )
        }

        /// 记录图片观察并立即写入派生缓存
        ///
        /// @param observation 待写入的剪切板观察
        /// @return 缩略图写入成功时返回 `Ok(())`
        /// @throws PortError 缩略图生成失败时返回
        fn record(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            self.scheduled
                .lock()
                .expect("测试锁不应失败")
                .push(observation.clone());
            self.store.generate(observation)
        }
    }

    impl ThumbnailPort for ImmediateThumbnail {
        fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            self.record(observation)
        }

        fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            self.record(observation)
        }

        fn try_schedule_recovery(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<ThumbnailScheduleOutcome, PortError> {
            self.record(observation)?;
            Ok(ThumbnailScheduleOutcome::Scheduled)
        }
    }

    /// 创建用于启动恢复测试的图片历史条目与稳定缓存键
    ///
    /// @param count 需要构造的历史条目数量
    /// @return 图片历史条目及其内容表示与对应缓存键
    fn thumbnail_image_fixture(
        count: usize,
    ) -> (Vec<(ClipRecord, ClipboardRepresentations)>, Vec<String>) {
        let mut entries = Vec::with_capacity(count);
        let mut keys = Vec::with_capacity(count);
        for index in 0..count {
            let id = index as i64 + 1;
            let mut data = vec![0u8; 32];
            data[..8].copy_from_slice(&id.to_le_bytes());
            let representations = ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data,
            }]);
            let observation =
                ClipboardObservation::with_representations(representations.clone(), None, id);
            keys.push(ThumbnailCache::key(&observation).unwrap());
            entries.push((
                ClipRecord {
                    id,
                    kind: ClipKind::Image,
                    preview: format!("image-{id}"),
                    plain_text: None,
                    source_app: None,
                    created_at_ms: id,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                },
                representations,
            ));
        }
        (entries, keys)
    }
}

/// 能力刷新行为测试
///
/// 验证打开设置时同步最新平台能力，并确保空闲维护与搜索不重复触发能力探测
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[cfg(test)]
mod capability_refresh_tests {
    use super::*;
    use lumaclip_application::fakes::{
        FakeAutoPaste, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
    };
    use lumaclip_application::{CapabilitiesPort, CapabilityStatus, CapabilityUnavailableReason};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    /// 可在线切换状态并统计探测次数的能力端口 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[derive(Clone)]
    struct ToggleCapabilities {
        state: Arc<Mutex<PlatformCapabilities>>,
        snapshots: Arc<AtomicUsize>,
    }

    impl ToggleCapabilities {
        /// 使用初始能力状态创建 fake 端口
        ///
        /// @param state 初始平台能力快照
        /// @return 可在线切换状态并统计探测次数的 fake 端口
        fn new(state: PlatformCapabilities) -> Self {
            Self {
                state: Arc::new(Mutex::new(state)),
                snapshots: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// 更新下一次探测返回的能力状态
        ///
        /// @param state 最新的平台能力快照
        fn set(&self, state: PlatformCapabilities) {
            *self.state.lock().expect("测试能力状态锁不应中毒") = state;
        }

        /// 返回能力探测已经发生的次数
        ///
        /// @return 探测调用次数
        fn snapshot_count(&self) -> usize {
            self.snapshots.load(Ordering::SeqCst)
        }
    }

    impl CapabilitiesPort for ToggleCapabilities {
        /// 返回当前 fake 能力状态并累计调用次数
        ///
        /// @return 当前平台能力快照
        fn snapshot(&self) -> PlatformCapabilities {
            self.snapshots.fetch_add(1, Ordering::SeqCst);
            self.state.lock().expect("测试能力状态锁不应中毒").clone()
        }
    }

    /// 构造除自动粘贴与前台窗口外均可用的能力快照
    ///
    /// @param reason 自动粘贴与前台窗口不可用原因
    /// @return 带有可授权降级项的平台能力快照
    fn inaccessible_capabilities(reason: CapabilityUnavailableReason) -> PlatformCapabilities {
        PlatformCapabilities {
            clipboard: CapabilityStatus::Available,
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Unavailable { reason },
            foreground_window: CapabilityStatus::Unavailable { reason },
        }
    }

    /// 授权状态变化后打开设置应展示最新能力，空闲维护与搜索不应重复探测
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn settings_open_refreshes_capabilities_without_idle_or_search_probes() {
        let capabilities = ToggleCapabilities::new(inaccessible_capabilities(
            CapabilityUnavailableReason::MacosAccessibilityRequired,
        ));
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            capabilities.clone(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let mut shell = GpuiResidentShell::new(service);

        assert_eq!(capabilities.snapshot_count(), 1);
        assert_eq!(
            shell.view().capabilities.auto_paste,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
            }
        );

        for _ in 0..5 {
            shell.handle_maintenance();
        }
        shell.handle_input(ShellInput::TextInput("needle".into()));
        shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
        assert_eq!(capabilities.snapshot_count(), 1);
        assert!(matches!(
            shell.view().capabilities.auto_paste,
            CapabilityStatus::Unavailable { .. }
        ));

        capabilities.set(PlatformCapabilities::available());
        assert!(matches!(
            shell.view().capabilities.auto_paste,
            CapabilityStatus::Unavailable { .. }
        ));

        shell.handle_tray(TrayCommand::OpenSettings);
        assert!(shell.view().settings_visible);
        assert_eq!(capabilities.snapshot_count(), 2);
        assert_eq!(shell.view().capabilities, PlatformCapabilities::available());

        shell.handle_input(ShellInput::TextInput("still searching".into()));
        shell.handle_maintenance();
        assert_eq!(capabilities.snapshot_count(), 2);
    }

    /// 静态平台能力包装每次读取时都必须合并最新共享快捷键状态
    #[test]
    fn hotkey_capabilities_port_reads_latest_shared_state() {
        let base = PlatformCapabilities {
            clipboard: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::ClipboardPermissionUnavailable,
            },
            global_hotkey: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyNotRegistered,
            },
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        };
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = HotkeyCapabilitiesPort::new(base, hotkey.clone());

        let available = port.snapshot();
        assert_eq!(available.global_hotkey, CapabilityStatus::Available);
        assert_eq!(
            available.clipboard,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::ClipboardPermissionUnavailable,
            }
        );
        assert_eq!(available.auto_paste, CapabilityStatus::Available);
        assert_eq!(available.foreground_window, CapabilityStatus::Available);

        hotkey.set(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyUnavailable,
        });
        assert_eq!(
            port.snapshot().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyUnavailable,
            }
        );

        hotkey.set(CapabilityStatus::Available);
        assert_eq!(port.snapshot().global_hotkey, CapabilityStatus::Available);
    }

    /// macOS 动态能力端口每次快照都应重新探测并合并最新快捷键状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    /// @param port macOS 动态能力端口
    /// @param predicate 判断能力快照是否满足条件的断言
    /// @return 满足条件时的能力快照
    /// @throws 等待 macOS 后台能力探测发布超时时 panic
    #[cfg(target_os = "macos")]
    fn wait_for_mac_capabilities(
        port: &MacCapabilitiesPort,
        predicate: impl Fn(&PlatformCapabilities) -> bool,
    ) -> PlatformCapabilities {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = port.snapshot();
            if predicate(&snapshot) {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "等待 macOS 后台能力探测发布超时");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 多个快照只能复用同一份后台探测结果，不得累积平台探测次数
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_multiple_snapshots_do_not_reprobe() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicUsize;

        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_probe(hotkey, move || {
            probe_count.fetch_add(1, Ordering::SeqCst);
            MacClipboardCapabilities::available()
        });

        let initial = port.snapshot();
        assert!(matches!(
            initial.clipboard,
            CapabilityStatus::Unavailable { .. }
        ));
        wait_for_mac_capabilities(&port, |state| state == &PlatformCapabilities::available());
        for _ in 0..50 {
            assert_eq!(port.snapshot(), PlatformCapabilities::available());
        }

        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    /// 快照读取必须立即返回安全初始值，不能等待后台探测结束
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_snapshot_does_not_block() {
        use lumaclip_application::macos::MacClipboardCapabilities;

        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let release_receiver = Mutex::new(Some(release_receiver));
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_probe(hotkey, move || {
            let _ = started_sender.send(());
            if let Some(receiver) = release_receiver.lock().expect("探测释放锁不应中毒").take()
            {
                let _ = receiver.recv();
            }
            MacClipboardCapabilities::available()
        });
        let (snapshot_sender, snapshot_receiver) = mpsc::channel();
        let snapshot_thread = std::thread::spawn(move || {
            let _ = snapshot_sender.send(port.snapshot());
        });

        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("后台探测应在启动后通知测试");
        let early_snapshot = snapshot_receiver
            .recv_timeout(Duration::from_millis(250))
            .ok();
        let _ = release_sender.send(());
        snapshot_thread.join().expect("快照线程不应 panic");

        let snapshot = early_snapshot.expect("snapshot 不得等待后台探测结束");
        assert!(matches!(
            snapshot.foreground_window,
            CapabilityStatus::Unavailable { .. }
        ));
    }

    /// 并发读取同一份过期缓存时只能启动一个后台探测
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_concurrent_snapshots_share_one_probe() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Barrier, Condvar};

        let probes = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (started_sender, started_receiver) = mpsc::channel();
        let probe_count = Arc::clone(&probes);
        let probe_gate = Arc::clone(&gate);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = Arc::new(MacCapabilitiesPort::with_probe(hotkey, move || {
            probe_count.fetch_add(1, Ordering::SeqCst);
            let _ = started_sender.send(());
            let (lock, condition) = &*probe_gate;
            let mut released = lock.lock().expect("探测门锁不应中毒");
            while !*released {
                released = condition.wait(released).expect("等待探测释放不应失败");
            }
            MacClipboardCapabilities::available()
        }));
        let start = Arc::new(Barrier::new(9));
        let (result_sender, result_receiver) = mpsc::channel();
        let mut callers = Vec::new();
        for _ in 0..8 {
            let port = Arc::clone(&port);
            let start = Arc::clone(&start);
            let result_sender = result_sender.clone();
            callers.push(std::thread::spawn(move || {
                start.wait();
                let _ = result_sender.send(port.snapshot());
            }));
        }

        start.wait();
        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("后台探测应已启动");
        let early_results = (0..8)
            .filter(|_| {
                result_receiver
                    .recv_timeout(Duration::from_millis(250))
                    .is_ok()
            })
            .count();
        let (lock, condition) = &*gate;
        *lock.lock().expect("探测门锁不应中毒") = true;
        condition.notify_all();
        for caller in callers {
            caller.join().expect("并发快照线程不应 panic");
        }

        assert_eq!(early_results, 8);
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    /// 后台探测完成后结果必须发布给后续快照
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_publishes_background_result() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicUsize;

        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_probe(hotkey, move || {
            probe_count.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            MacClipboardCapabilities::available()
        });

        let initial = port.snapshot();
        assert!(matches!(
            initial.clipboard,
            CapabilityStatus::Unavailable { .. }
        ));
        let published =
            wait_for_mac_capabilities(&port, |state| state == &PlatformCapabilities::available());

        assert_eq!(published, PlatformCapabilities::available());
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    /// 快捷键状态变化必须立即反映在每次快照中，同时继续复用平台探测缓存
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_merges_latest_hotkey_without_reprobing() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicUsize;

        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyNotRegistered,
        });
        let port = MacCapabilitiesPort::with_probe(hotkey.clone(), move || {
            probe_count.fetch_add(1, Ordering::SeqCst);
            MacClipboardCapabilities::available()
        });

        let initial = port.snapshot();
        assert_eq!(
            initial.global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyNotRegistered,
            }
        );
        wait_for_mac_capabilities(&port, |state| {
            state.clipboard == CapabilityStatus::Available
                && state.auto_paste == CapabilityStatus::Available
        });

        hotkey.set(CapabilityStatus::Available);
        assert_eq!(port.snapshot().global_hotkey, CapabilityStatus::Available);
        hotkey.set(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyUnavailable,
        });
        assert_eq!(
            port.snapshot().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyUnavailable,
            }
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    /// 打开、选择与关闭选择器都只能读取缓存能力，不得追加后台探测
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_picker_flows_do_not_reprobe() {
        use clipboard_domain::{ClipKind, ClipRecord, SensitiveState};
        use lumaclip_application::macos::MacClipboardCapabilities;

        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_probe(hotkey, move || {
            probe_count.fetch_add(1, Ordering::SeqCst);
            MacClipboardCapabilities::available()
        });
        let record = ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "picker-entry".into(),
            plain_text: Some("picker-entry".into()),
            source_app: None,
            created_at_ms: 1,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            port,
        )
        .with_hotkey(FakeGlobalHotkey::default());

        let initial = service.capabilities();
        assert!(matches!(
            initial.foreground_window,
            CapabilityStatus::Unavailable { .. }
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.capabilities() != PlatformCapabilities::available() {
            assert!(Instant::now() < deadline, "等待 macOS 后台能力探测发布超时");
            std::thread::sleep(Duration::from_millis(5));
        }

        let _ = service.open_picker();
        let _ = service.handle(UiCommand::Select {
            id: 1,
            mode: PasteMode::Default,
        });
        let _ = service.handle(UiCommand::ClosePicker);

        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    /// 后台刷新失败时必须保留上一份有效能力，不得把缓存回退为不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_retains_last_result_when_refresh_fails() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicUsize;

        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_fallible_probe(hotkey, move || {
            let attempt = probe_count.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                Ok(MacClipboardCapabilities::available())
            } else {
                Err(PortError::new(
                    "capability_probe_failed",
                    "后台能力探测失败",
                ))
            }
        });

        wait_for_mac_capabilities(&port, |state| state == &PlatformCapabilities::available());
        port.request_refresh();
        let deadline = Instant::now() + Duration::from_secs(2);
        while probes.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(20));

        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(port.snapshot(), PlatformCapabilities::available());
    }

    /// 缓存超过刷新间隔后，快照应先返回旧值并在后台启动一次刷新
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_refreshes_expired_snapshot_in_background() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicUsize;

        let probes = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_probe_and_interval(
            hotkey,
            Duration::from_millis(100),
            move || {
                let attempt = probe_count.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    MacClipboardCapabilities {
                        clipboard: CapabilityStatus::Unavailable {
                            reason: CapabilityUnavailableReason::Unknown,
                        },
                        accessibility: CapabilityStatus::Unavailable {
                            reason: CapabilityUnavailableReason::Unknown,
                        },
                        auto_paste: CapabilityStatus::Unavailable {
                            reason: CapabilityUnavailableReason::Unknown,
                        },
                        source_app: CapabilityStatus::Unavailable {
                            reason: CapabilityUnavailableReason::Unknown,
                        },
                        foreground_window: CapabilityStatus::Unavailable {
                            reason: CapabilityUnavailableReason::Unknown,
                        },
                    }
                } else {
                    MacClipboardCapabilities::available()
                }
            },
        );

        wait_for_mac_capabilities(&port, |state| {
            state.foreground_window
                == CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::Unknown,
                }
        });
        std::thread::sleep(Duration::from_millis(110));
        let stale = port.snapshot();
        assert_eq!(
            stale.foreground_window,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::Unknown,
            }
        );
        wait_for_mac_capabilities(&port, |state| state == &PlatformCapabilities::available());

        assert_eq!(probes.load(Ordering::SeqCst), 2);
    }

    /// 显式后台刷新完成后应发布新权限状态，并继续合并最新快捷键状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_requested_refresh_merges_hotkey_state() {
        use lumaclip_application::macos::MacClipboardCapabilities;
        use std::sync::atomic::AtomicBool;

        let authorized = Arc::new(AtomicBool::new(false));
        let probes = Arc::new(AtomicUsize::new(0));
        let probe_authorized = Arc::clone(&authorized);
        let probe_count = Arc::clone(&probes);
        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyNotRegistered,
        });
        let port = MacCapabilitiesPort::with_probe(hotkey.clone(), move || {
            probe_count.fetch_add(1, Ordering::SeqCst);
            if probe_authorized.load(Ordering::SeqCst) {
                MacClipboardCapabilities::available()
            } else {
                MacClipboardCapabilities {
                    clipboard: CapabilityStatus::Available,
                    accessibility: CapabilityStatus::Unavailable {
                        reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                    },
                    auto_paste: CapabilityStatus::Unavailable {
                        reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
                    },
                    source_app: CapabilityStatus::Unavailable {
                        reason: CapabilityUnavailableReason::MacosForegroundAppUnavailable,
                    },
                    foreground_window: CapabilityStatus::Unavailable {
                        reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                    },
                }
            }
        });

        let initial = port.snapshot();
        assert!(matches!(
            initial.clipboard,
            CapabilityStatus::Unavailable { .. }
        ));
        assert_eq!(
            initial.global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyNotRegistered,
            }
        );
        let denied = wait_for_mac_capabilities(&port, |state| {
            state.foreground_window
                == CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                }
        });
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        assert_eq!(denied.clipboard, CapabilityStatus::Available);
        assert_eq!(
            denied.foreground_window,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
            }
        );
        assert_eq!(
            denied.auto_paste,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
            }
        );
        assert_eq!(
            denied.global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyNotRegistered,
            }
        );

        authorized.store(true, Ordering::SeqCst);
        hotkey.set(CapabilityStatus::Available);
        port.request_refresh();
        let granted =
            wait_for_mac_capabilities(&port, |state| state == &PlatformCapabilities::available());
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(granted, PlatformCapabilities::available());

        hotkey.set(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyUnavailable,
        });
        let hotkey_degraded = port.snapshot();
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(
            hotkey_degraded.global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyUnavailable,
            }
        );
        assert_eq!(hotkey_degraded.clipboard, CapabilityStatus::Available);
        assert_eq!(hotkey_degraded.auto_paste, CapabilityStatus::Available);
        assert_eq!(
            hotkey_degraded.foreground_window,
            CapabilityStatus::Available
        );
    }

    /// 单项能力探测失败只应禁用该项并保留原因
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_capabilities_port_disables_only_failed_capability() {
        use lumaclip_application::macos::MacClipboardCapabilities;

        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = MacCapabilitiesPort::with_probe(hotkey, || MacClipboardCapabilities {
            clipboard: CapabilityStatus::Available,
            accessibility: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable,
            },
            source_app: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosForegroundAppUnavailable,
            },
            foreground_window: CapabilityStatus::Available,
        });

        let initial = port.snapshot();
        assert!(matches!(
            initial.auto_paste,
            CapabilityStatus::Unavailable { .. }
        ));
        let capabilities = wait_for_mac_capabilities(&port, |state| {
            state.auto_paste
                == CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable,
                }
        });

        assert_eq!(capabilities.clipboard, CapabilityStatus::Available);
        assert_eq!(capabilities.global_hotkey, CapabilityStatus::Available);
        assert_eq!(capabilities.foreground_window, CapabilityStatus::Available);
        assert_eq!(
            capabilities.auto_paste,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable,
            }
        );
    }

    /// 常驻运行时空闲轮询不得重复探测能力，明确打开设置事件才刷新
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn resident_runtime_idle_polling_does_not_reprobe_capabilities() {
        let capabilities = ToggleCapabilities::new(inaccessible_capabilities(
            CapabilityUnavailableReason::MacosAccessibilityRequired,
        ));
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            capabilities.clone(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, handle) = ResidentRuntime::channel(shell);

        for _ in 0..10 {
            assert_eq!(runtime.dispatch_pending(), 0);
        }
        assert_eq!(capabilities.snapshot_count(), 1);

        capabilities.set(PlatformCapabilities::available());
        handle
            .send(ResidentEvent::Tray(TrayCommand::OpenSettings))
            .expect("常驻运行时通道应可接收设置事件");
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(capabilities.snapshot_count(), 2);
        assert!(runtime.view().settings_visible);
        assert_eq!(
            runtime.view().capabilities,
            PlatformCapabilities::available()
        );

        handle
            .send(ResidentEvent::Input(ShellInput::TextInput(
                "runtime search".into(),
            )))
            .expect("常驻运行时通道应可接收搜索事件");
        assert_eq!(runtime.dispatch_pending(), 1);
        assert_eq!(capabilities.snapshot_count(), 2);
    }

    #[test]
    fn shell_syncs_ignored_source_apps_on_startup_and_manages_settings_rules() {
        let service = ApplicationService::new(
            FakeHistory::with_ignored_source_apps(["Zoom", "1Password"]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            lumaclip_application::fakes::FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        assert_eq!(
            shell.view().ui.ignored_source_apps,
            vec!["1password", "zoom"]
        );

        let keepass = clipboard_domain::SourceApp {
            process_name: "KeePassXC".into(),
            display_name: Some("KeePassXC".into()),
        };
        let added_normal = shell.service.capture(ClipboardObservation::new(
            "existing normal",
            Some(keepass.clone()),
            1,
        ));
        let normal_id = match added_normal.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.id,
            other => panic!("unexpected events: {other:?}"),
        };
        let added_pinned = shell.service.capture(ClipboardObservation::new(
            "existing pinned",
            Some(keepass.clone()),
            2,
        ));
        let pinned_id = match added_pinned.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.id,
            other => panic!("unexpected events: {other:?}"),
        };
        shell
            .service
            .handle(UiCommand::TogglePinned { id: pinned_id });

        shell.handle_tray(TrayCommand::OpenSettings);
        shell.handle_tray(TrayCommand::BeginIgnoredSourceAppInput);
        assert!(shell.view().ui.ignored_source_app_input_active);

        // 空值提交返回本地化强类型错误并保留输入状态
        shell.handle_input(ShellInput::TextInput("   ".into()));
        let invalid = shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert_eq!(
            invalid,
            vec![UiEvent::Error {
                code: clipboard_domain::ErrorCode::SourceAppInvalid,
            }]
        );
        assert!(shell.view().ui.ignored_source_app_input_active);
        assert_eq!(
            shell.view().ui.status_message.as_deref(),
            Some("来源应用标识无效")
        );

        // 切换到英文后空值错误也使用英文资源
        shell.handle_tray(TrayCommand::SetLocale(Locale::EnUs));
        let invalid_en = shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert_eq!(
            invalid_en,
            vec![UiEvent::Error {
                code: clipboard_domain::ErrorCode::SourceAppInvalid,
            }]
        );
        assert_eq!(
            shell.view().ui.status_message.as_deref(),
            Some("The source application identifier is invalid")
        );

        // 手动添加并规范化
        shell.handle_input(ShellInput::TextInput("  KeePassXC  ".into()));
        shell.handle_input(ShellInput::Key(KeyInput::Enter));
        assert!(!shell.view().ui.ignored_source_app_input_active);
        assert!(shell.view().ui.ignored_source_app_draft.is_empty());
        assert_eq!(
            shell.view().ui.ignored_source_apps,
            vec!["1password", "keepassxc", "zoom"]
        );

        // 重复添加幂等
        shell.handle_tray(TrayCommand::SetSourceAppIgnored {
            process_name: "KEEPASSXC".into(),
            ignored: true,
        });
        assert_eq!(
            shell.view().ui.ignored_source_apps,
            vec!["1password", "keepassxc", "zoom"]
        );

        // 仅阻止未来采集，不删除或隐藏已有与固定条目
        assert!(shell
            .service
            .capture(ClipboardObservation::new(
                "blocked future secret",
                Some(keepass),
                3,
            ))
            .is_empty());
        shell.handle_tray(TrayCommand::OpenLibrary);
        let ids: Vec<i64> = shell
            .view()
            .library
            .results
            .iter()
            .map(|record| record.id)
            .collect();
        assert!(ids.contains(&normal_id));
        assert!(ids.contains(&pinned_id));

        // 取消忽略
        shell.handle_tray(TrayCommand::OpenSettings);
        shell.handle_tray(TrayCommand::SetSourceAppIgnored {
            process_name: "1password".into(),
            ignored: false,
        });
        assert_eq!(
            shell.view().ui.ignored_source_apps,
            vec!["keepassxc", "zoom"]
        );
    }
}

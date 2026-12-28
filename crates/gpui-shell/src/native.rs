use crate::ui::SearchInputState;
use crate::{
    localized_unavailable_reason, ColorScheme, FocusTarget, GpuiResidentShell, LibraryActionTarget,
    LibraryRowMetrics, Locale, Localizer, ResidentEvent, ResidentRuntime, ResidentRuntimeReport,
    RuntimeForegroundRestoreDrive, SettingsAction, ShellInput, ShellView, StringKey, ThemeMode,
    TrayCommand, VisualTokens, SETTINGS_ACTIONS,
};
use clipboard_domain::{ClipKind, ClipRecord, PinnedFilter, UiEvent};
use gpui::{
    canvas, div, img, point, prelude::*, px, rgb, size, uniform_list, Animation, AnimationExt,
    AnyElement, AnyWindowHandle, App, Bounds, ClickEvent, ClipboardItem, Context, Div,
    ElementInputHandler, EntityInputHandler, FocusHandle, Image, ImageFormat, KeyDownEvent,
    MouseButton, Pixels, Render, Role, ScrollStrategy, Stateful, Subscription, Toggled,
    UTF16Selection, UniformListScrollHandle, Window, WindowAppearance,
};
use gpui_platform::application;
use lumaclip_application::update::{validate_release_page_url, UpdateErrorCode, UpdateState};
#[cfg(test)]
use lumaclip_application::CapabilityUnavailableReason;
use lumaclip_application::{
    CapabilityStatus, ClipboardRepresentations, PlatformCapabilities, PortError, ThumbnailArtifact,
};
use std::cell::Cell;
use std::collections::HashMap;
use std::io::Write;
use std::ops::Range;
use std::rc::Rc;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "native-tray")]
use crate::NativeTray;

/// 原生性能采样默认写入的确定性历史记录数量
const NATIVE_BENCHMARK_DEFAULT_RECORDS: usize = 200;

/// 原生性能采样允许的最小历史记录数量
const NATIVE_BENCHMARK_MIN_RECORDS: usize = 1;

/// 原生性能采样允许的最大历史记录数量
const NATIVE_BENCHMARK_MAX_RECORDS: usize = 10_000;

/// 原生性能采样默认执行的列表滚动步数
const NATIVE_BENCHMARK_DEFAULT_SCROLL_STEPS: usize = 60;

/// 原生性能采样允许的最小列表滚动步数
const NATIVE_BENCHMARK_MIN_SCROLL_STEPS: usize = 1;

/// 原生性能采样允许的最大列表滚动步数
const NATIVE_BENCHMARK_MAX_SCROLL_STEPS: usize = 1000;

/// 原生性能采样默认的空闲等待毫秒数
const NATIVE_BENCHMARK_DEFAULT_IDLE_MS: u64 = 1500;

/// 原生性能采样允许的最大空闲等待毫秒数
const NATIVE_BENCHMARK_MAX_IDLE_MS: u64 = 60000;

/// 原生性能采样默认的启动延迟毫秒数
const NATIVE_BENCHMARK_DEFAULT_STARTUP_DELAY_MS: u64 = 250;

/// 原生性能采样允许的最大启动延迟毫秒数
const NATIVE_BENCHMARK_MAX_STARTUP_DELAY_MS: u64 = 5000;

/// 原生性能采样等待首帧呈现的超时时间
const NATIVE_BENCHMARK_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// 原生性能采样等待搜索结果的超时时间
const NATIVE_BENCHMARK_SEARCH_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// 原生性能采样等待单个滚动帧呈现的超时时间
const NATIVE_BENCHMARK_SCROLL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// 原生性能采样等待窗口隐藏生效的超时时间
const NATIVE_BENCHMARK_WINDOW_HIDE_TIMEOUT: Duration = Duration::from_secs(5);

/// 原生性能采样配置
///
/// 仅在显式启用采样模式时使用，生产模式不会读取或应用这些参数
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeBenchmarkConfig {
    /// 写入独立历史的确定性普通文本记录数量
    pub records: usize,
    /// 列表连续滚动的步数
    pub scroll_steps: usize,
    /// 窗口隐藏后等待外部采样进程的空闲毫秒数
    pub idle_ms: u64,
    /// 窗口创建后等待注入热键输入的毫秒数
    pub startup_delay_ms: u64,
}

impl Default for NativeBenchmarkConfig {
    /// 返回默认的原生性能采样配置
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 默认采样配置
    fn default() -> Self {
        Self {
            records: NATIVE_BENCHMARK_DEFAULT_RECORDS,
            scroll_steps: NATIVE_BENCHMARK_DEFAULT_SCROLL_STEPS,
            idle_ms: NATIVE_BENCHMARK_DEFAULT_IDLE_MS,
            startup_delay_ms: NATIVE_BENCHMARK_DEFAULT_STARTUP_DELAY_MS,
        }
    }
}

/// 原生性能采样配置解析错误
///
/// 错误信息明确包含非法环境变量名、原始值和允许范围，便于命令行直接定位问题
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, PartialEq, Eq)]
pub struct NativeBenchmarkConfigError {
    /// 面向命令行的中文错误说明
    message: String,
}

impl NativeBenchmarkConfigError {
    /// 创建带固定中文说明的配置错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param message 错误说明
    /// @return 配置解析错误
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for NativeBenchmarkConfigError {
    /// 输出可供命令行展示的错误说明
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param formatter 格式化输出器
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::fmt::Debug for NativeBenchmarkConfigError {
    /// 使用面向命令行的说明输出调试文本
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param formatter 格式化输出器
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for NativeBenchmarkConfigError {}

impl NativeBenchmarkConfig {
    /// 从原生性能采样环境变量读取配置
    ///
    /// 未设置的环境变量使用默认值，任何非法值都会返回错误而不会静默回退
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 解析后的采样配置
    /// @throws NativeBenchmarkConfigError 环境变量不是有效文本、整数或超出允许范围时返回
    pub fn from_env() -> Result<Self, NativeBenchmarkConfigError> {
        let records = benchmark_env_value("LUMACLIP_NATIVE_BENCHMARK_RECORDS")?;
        let scroll_steps = benchmark_env_value("LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS")?;
        let idle_ms = benchmark_env_value("LUMACLIP_NATIVE_BENCHMARK_IDLE_MS")?;
        let startup_delay_ms = benchmark_env_value("LUMACLIP_NATIVE_BENCHMARK_STARTUP_DELAY_MS")?;
        Self::from_values(
            records.as_deref(),
            scroll_steps.as_deref(),
            idle_ms.as_deref(),
            startup_delay_ms.as_deref(),
        )
    }

    /// 从原始字符串解析原生性能采样配置
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param records 记录数量原始值
    /// @param scroll_steps 滚动步数原始值
    /// @param idle_ms 空闲毫秒数原始值
    /// @param startup_delay_ms 启动延迟毫秒数原始值
    /// @return 解析后的采样配置
    /// @throws NativeBenchmarkConfigError 任一值不是有效整数或超出允许范围时返回
    fn from_values(
        records: Option<&str>,
        scroll_steps: Option<&str>,
        idle_ms: Option<&str>,
        startup_delay_ms: Option<&str>,
    ) -> Result<Self, NativeBenchmarkConfigError> {
        let records_value = parse_benchmark_u64(
            "LUMACLIP_NATIVE_BENCHMARK_RECORDS",
            records,
            NATIVE_BENCHMARK_DEFAULT_RECORDS as u64,
            NATIVE_BENCHMARK_MIN_RECORDS as u64,
            NATIVE_BENCHMARK_MAX_RECORDS as u64,
        )?;
        let records = usize::try_from(records_value).map_err(|_| {
            NativeBenchmarkConfigError::new(format!(
                "环境变量 LUMACLIP_NATIVE_BENCHMARK_RECORDS 超出平台整数范围：{records_value}"
            ))
        })?;
        let scroll_steps_value = parse_benchmark_u64(
            "LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS",
            scroll_steps,
            NATIVE_BENCHMARK_DEFAULT_SCROLL_STEPS as u64,
            NATIVE_BENCHMARK_MIN_SCROLL_STEPS as u64,
            NATIVE_BENCHMARK_MAX_SCROLL_STEPS as u64,
        )?;
        let scroll_steps = usize::try_from(scroll_steps_value).map_err(|_| {
            NativeBenchmarkConfigError::new(format!(
                "环境变量 LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS 超出平台整数范围：{scroll_steps_value}"
            ))
        })?;
        let idle_ms = parse_benchmark_u64(
            "LUMACLIP_NATIVE_BENCHMARK_IDLE_MS",
            idle_ms,
            NATIVE_BENCHMARK_DEFAULT_IDLE_MS,
            0,
            NATIVE_BENCHMARK_MAX_IDLE_MS,
        )?;
        let startup_delay_ms = parse_benchmark_u64(
            "LUMACLIP_NATIVE_BENCHMARK_STARTUP_DELAY_MS",
            startup_delay_ms,
            NATIVE_BENCHMARK_DEFAULT_STARTUP_DELAY_MS,
            0,
            NATIVE_BENCHMARK_MAX_STARTUP_DELAY_MS,
        )?;
        Ok(Self {
            records,
            scroll_steps,
            idle_ms,
            startup_delay_ms,
        })
    }
}

/// 读取一个可选的性能采样环境变量
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param name 环境变量名
/// @return 未设置时返回 `None`，设置时返回原始文本
/// @throws NativeBenchmarkConfigError 环境变量不是有效 UTF-8 文本时返回
fn benchmark_env_value(name: &'static str) -> Result<Option<String>, NativeBenchmarkConfigError> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(NativeBenchmarkConfigError::new(format!(
            "环境变量 {name} 不是有效 UTF-8 文本"
        ))),
    }
}

/// 解析并校验有上下界的性能采样整数环境变量
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param name 环境变量名
/// @param raw 原始文本
/// @param default 未设置时使用的默认值
/// @param min 允许的最小值
/// @param max 允许的最大值
/// @return 校验通过的整数值
/// @throws NativeBenchmarkConfigError 原始值不是整数或超出范围时返回
fn parse_benchmark_u64(
    name: &'static str,
    raw: Option<&str>,
    default: u64,
    min: u64,
    max: u64,
) -> Result<u64, NativeBenchmarkConfigError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let value = raw.parse::<u64>().map_err(|_| {
        NativeBenchmarkConfigError::new(format!(
            "环境变量 {name} 的值 {raw:?} 无效，应为 {min}..={max} 的整数"
        ))
    })?;
    if !(min..=max).contains(&value) {
        return Err(NativeBenchmarkConfigError::new(format!(
            "环境变量 {name} 的值 {raw:?} 超出允许范围，应为 {min}..={max}"
        )));
    }
    Ok(value)
}

/// 将视觉令牌中的十六进制颜色转换为 GPUI 颜色值
///
/// @param value 形如 `#RRGGBB` 的颜色文本
/// @return GPUI 使用的 24 位 RGB 数值
fn color_value(value: &str) -> u32 {
    value
        .strip_prefix('#')
        .and_then(|value| u32::from_str_radix(value, 16).ok())
        .unwrap_or(0)
}

/// 将 GPUI 窗口外观映射为系统明暗配色
///
/// @author LumaClip Contributors
/// @since 2026-12-26
/// @param appearance GPUI 窗口当前外观
/// @return 对应的系统配色方案
fn color_scheme_for_window_appearance(appearance: WindowAppearance) -> ColorScheme {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ColorScheme::Dark,
        WindowAppearance::Light | WindowAppearance::VibrantLight => ColorScheme::Light,
    }
}

/// 将观察到的窗口外观应用到常驻运行时
///
/// 固定 Light/Dark 模式下仍记录最新系统配色，便于之后切回 System 时立即解析；
/// 仅当可见主题令牌发生变化时返回 `true`，避免固定模式下的系统切换触发多余重绘
///
/// @author LumaClip Contributors
/// @since 2026-12-26
/// @param runtime 常驻运行时
/// @param appearance GPUI 窗口当前外观
/// @return 可见主题令牌发生变化时返回 `true`
fn apply_window_appearance(runtime: &mut ResidentRuntime, appearance: WindowAppearance) -> bool {
    let system_scheme = color_scheme_for_window_appearance(appearance);
    if runtime.view().ui.system_scheme == system_scheme {
        return false;
    }
    let previous_tokens = runtime.view().ui.tokens;
    runtime.set_system_scheme(system_scheme);
    runtime.view().ui.tokens != previous_tokens
}

/// 判断一次原生事件轮询后是否需要重建渲染快照
///
/// 事件计数覆盖同步后端，投影与缩略图修订号覆盖异步后端不产生同步返回值的更新
///
/// @param processed_before 轮询前累计处理事件数
/// @param processed_after 轮询后累计处理事件数
/// @param thumbnail_before 上次构建快照时的缩略图修订号
/// @param thumbnail_after 当前缩略图修订号
/// @param projection_before 上次构建快照时的投影修订号
/// @param projection_after 当前投影修订号
/// @return 任一状态来源发生变化时返回 `true`
/// @author LumaClip Contributors
/// @since 2026-12-28
fn runtime_snapshot_needs_rebuild(
    processed_before: usize,
    processed_after: usize,
    thumbnail_before: u64,
    thumbnail_after: u64,
    projection_before: u64,
    projection_after: u64,
) -> bool {
    processed_after != processed_before
        || thumbnail_after != thumbnail_before
        || projection_after != projection_before
}

/// 判断 GPUI 点击是否应直接激活控件
///
/// AccessKit 的 Click 动作会合成标准左键事件；键盘 Enter/Space 生成的点击继续由根节点统一处理，避免重复触发
///
/// @param event GPUI 生成的点击事件
/// @return 非键盘的标准点击返回 `true`
fn click_activates_control(event: &ClickEvent) -> bool {
    !event.is_keyboard() && event.standard_click()
}

fn button_key_activates(event: &KeyDownEvent) -> bool {
    let modifiers = event.keystroke.modifiers;
    !modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && matches!(event.keystroke.key.as_str(), "enter" | "return" | "space")
}

/// 当更新状态需要引导用户前往 GitHub Release 页面时返回链接
fn update_release_url(state: &UpdateState, in_place_supported: bool) -> Option<&str> {
    match state {
        UpdateState::Failed {
            release_url: Some(url),
            ..
        } => Some(url.as_str()),
        UpdateState::Available(release) if !in_place_supported => {
            Some(release.release_url.as_str())
        }
        _ => None,
    }
}

/// 校验 Release URL 并构造平台打开命令（不直接执行 shell 字符串拼接）
fn open_release_url_command(
    os: &str,
    url: &str,
) -> Result<(&'static str, Vec<String>), UpdateErrorCode> {
    validate_release_page_url(url)?;
    if os.eq_ignore_ascii_case("windows")
        && url.chars().any(|ch| {
            matches!(
                ch,
                '&' | '|' | '^' | '"' | '<' | '>' | '%' | '`' | '$' | ';'
            )
        })
    {
        return Err(UpdateErrorCode::HostDisallowed);
    }
    match os.trim().to_ascii_lowercase().as_str() {
        "macos" | "darwin" => Ok(("open", vec![url.to_owned()])),
        "linux" => Ok(("xdg-open", vec![url.to_owned()])),
        "windows" => Ok((
            "cmd",
            vec![
                "/c".to_owned(),
                "start".to_owned(),
                String::new(),
                url.to_owned(),
            ],
        )),
        _ => Err(UpdateErrorCode::UnsupportedInstall),
    }
}

fn open_release_url(url: &str) -> Result<(), UpdateErrorCode> {
    let (program, args) = open_release_url_command(std::env::consts::OS, url)?;
    std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|_| UpdateErrorCode::Unknown)
}

/// 将粘贴文本安全追加到忽略来源应用草稿中，过滤控制字符
fn append_pasted_source_app_text(draft: &str, pasted: &str) -> String {
    let mut next = draft.to_owned();
    next.extend(pasted.chars().filter(|ch| !ch.is_control()));
    next
}

/// 返回历史条目类型对应的本地化字符串键
///
/// @param item 历史条目
/// @return 类型字符串键
fn record_kind_key(item: &ClipRecord) -> StringKey {
    crate::ui::record_kind_key(item.kind)
}

/// 将 GPUI 按键事件转换为全局快捷键描述
///
/// 录入期间每次按键都记录完整组合，缺少修饰键或主按键时返回 `None`，避免把普通输入误判为快捷键
///
/// @param event GPUI 产生的键盘按下事件
/// @return 满足注册格式的快捷键描述
fn shortcut_from_keystroke(event: &KeyDownEvent) -> Option<String> {
    let modifiers = event.keystroke.modifiers;
    if !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.shift {
        return None;
    }
    let raw_key = event
        .keystroke
        .key_char
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(event.keystroke.key.as_str());
    let key = normalize_shortcut_key(raw_key)?;
    let mut parts = Vec::new();
    if modifiers.control {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.platform {
        parts.push("Super");
    }
    parts.push(key.as_str());
    Some(parts.join("+"))
}

/// 将 GPUI 按键名称转换为快捷键注册可解析的主按键
///
/// @param key GPUI 报告的主按键名称
/// @return 注册格式中的主按键名称，无法识别时返回 `None`
fn normalize_shortcut_key(key: &str) -> Option<String> {
    let normalized = match key {
        "space" => "Space".to_owned(),
        "tab" => "Tab".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "arrowup" | "up" => "Up".to_owned(),
        "arrowdown" | "down" => "Down".to_owned(),
        "arrowleft" | "left" => "Left".to_owned(),
        "arrowright" | "right" => "Right".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "insert" => "Insert".to_owned(),
        value if value.chars().count() == 1 => value.to_uppercase(),
        value if value.len() <= 3 && value.starts_with('f') => value.to_uppercase(),
        _ => return None,
    };
    Some(normalized)
}

/// 搜索框在键盘编辑阶段处理的本地命令
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchKeyCommand {
    /// 向左移动光标
    MoveLeft,
    /// 向右移动光标
    MoveRight,
    /// 删除光标前字符或选区
    Backspace,
    /// 删除光标后字符或选区
    Delete,
}

/// 将 GPUI 键名映射为搜索框本地编辑命令
///
/// @param key GPUI 报告的键名
/// @return 属于搜索框文本编辑时返回对应命令
fn search_key_command(key: &str) -> Option<SearchKeyCommand> {
    match key {
        "arrowleft" | "left" => Some(SearchKeyCommand::MoveLeft),
        "arrowright" | "right" => Some(SearchKeyCommand::MoveRight),
        "backspace" => Some(SearchKeyCommand::Backspace),
        "delete" | "del" => Some(SearchKeyCommand::Delete),
        _ => None,
    }
}

/// 将常驻壳视图状态与 GPUI 按键转换为应用层输入
///
/// 搜索框聚焦时普通字符和退格由 GPUI 的输入法协议接管，这里只保留控制键导航
///
/// @param view 常驻壳当前视图快照
/// @param event GPUI 产生的键盘按下事件
/// @return 可由常驻壳处理的输入，交由 IME 或本地编辑处理时返回 `None`
fn shell_input_for_key_for_view(view: &ShellView, event: &KeyDownEvent) -> Option<ShellInput> {
    shell_input_for_key_for_view_with_composition(view, event, false)
}

/// 判断搜索框组合输入是否应独占当前按键
///
/// 系统输入法正在编辑候选文本时，无平台修饰键的确认、取消、候选导航和编辑键必须交还输入法，
/// 避免壳层提前提交历史条目、关闭页面或改动暂定文本
///
/// @param composition_active 搜索框是否存在未提交的组合文本
/// @param modifiers 当前按键的修饰键状态
/// @return 应由输入法处理的按键返回 `true`
fn search_composition_owns_key(composition_active: bool, modifiers: gpui::Modifiers) -> bool {
    composition_active && !modifiers.control && !modifiers.alt && !modifiers.platform
}

/// 在已知输入法组合状态时将键盘事件映射为应用层输入
///
/// @param view 常驻壳当前视图快照
/// @param event GPUI 产生的键盘按下事件
/// @param composition_active 搜索框是否存在未提交的组合文本
/// @return 可由常驻壳处理的输入，交由 IME 或本地编辑处理时返回 `None`
fn shell_input_for_key_for_view_with_composition(
    view: &ShellView,
    event: &KeyDownEvent,
    composition_active: bool,
) -> Option<ShellInput> {
    if matches!(view.ui.focus(), FocusTarget::Search)
        && search_composition_owns_key(composition_active, event.keystroke.modifiers)
    {
        return None;
    }
    let key = event.keystroke.key.as_str();
    let modifiers = event.keystroke.modifiers;
    let quick_picker_active =
        view.quick_picker_visible && !view.library_visible && !view.settings_visible;
    let history_surface_active =
        !view.settings_visible && (quick_picker_active || view.library_visible);
    if history_surface_active
        && view.ui.picker.delete_undo_available
        && key.eq_ignore_ascii_case("z")
        && (modifiers.platform || modifiers.control)
        && !modifiers.alt
        && !modifiers.shift
    {
        if composition_active && matches!(view.ui.focus(), FocusTarget::Search) {
            return None;
        }
        return Some(ShellInput::Key(crate::KeyInput::UndoDelete));
    }
    if quick_picker_active
        && key.eq_ignore_ascii_case("l")
        && (modifiers.platform || modifiers.control)
        && !modifiers.alt
        && !modifiers.shift
    {
        return Some(ShellInput::ToggleQuickPickerLock);
    }
    if view.settings_visible {
        // 快捷键录入期间只接受取消、确认、退格和真实组合键，避免误触发设置导航
        if view.ui.hotkey_input_active {
            return match key {
                "escape" => Some(ShellInput::Escape),
                "enter" | "return" => Some(ShellInput::Key(crate::KeyInput::Enter)),
                "backspace" => Some(ShellInput::TextInput(String::new())),
                _ => shortcut_from_keystroke(event).map(ShellInput::TextInput),
            };
        }
        if view.ui.ignored_source_app_input_active {
            return match key {
                "escape" => Some(ShellInput::Escape),
                "enter" | "return" => Some(ShellInput::Key(crate::KeyInput::Enter)),
                "backspace" => {
                    let mut text = view.ui.ignored_source_app_draft.clone();
                    text.pop();
                    Some(ShellInput::TextInput(text))
                }
                "space" if !modifiers.control && !modifiers.alt && !modifiers.platform => {
                    let mut text = view.ui.ignored_source_app_draft.clone();
                    text.push(' ');
                    Some(ShellInput::TextInput(text))
                }
                _ if !modifiers.control && !modifiers.alt && !modifiers.platform => {
                    let character = event.keystroke.key_char.as_deref()?;
                    Some(ShellInput::TextInput(format!(
                        "{}{}",
                        view.ui.ignored_source_app_draft, character
                    )))
                }
                _ => None,
            };
        }
        return match key {
            "escape" => Some(ShellInput::Escape),
            "tab" => Some(ShellInput::Key(if modifiers.shift {
                crate::KeyInput::ShiftTab
            } else {
                crate::KeyInput::Tab
            })),
            "arrowup" | "up" => Some(ShellInput::Key(crate::KeyInput::ArrowUp)),
            "arrowdown" | "down" => Some(ShellInput::Key(crate::KeyInput::ArrowDown)),
            "enter" | "return" => Some(ShellInput::Key(crate::KeyInput::Enter)),
            "space" => Some(ShellInput::Key(crate::KeyInput::Space)),
            _ => None,
        };
    }
    let focused = view.ui.focus();
    if matches!(focused, FocusTarget::Search) {
        return match key {
            "escape" => Some(ShellInput::Escape),
            "arrowup" | "up" => Some(ShellInput::Key(crate::KeyInput::ArrowUp)),
            "arrowdown" | "down" => Some(ShellInput::Key(crate::KeyInput::ArrowDown)),
            "enter" | "return" => Some(ShellInput::Key(if modifiers.shift {
                crate::KeyInput::ShiftEnter
            } else {
                crate::KeyInput::Enter
            })),
            "tab" => Some(ShellInput::Key(if modifiers.shift {
                crate::KeyInput::ShiftTab
            } else {
                crate::KeyInput::Tab
            })),
            _ => None,
        };
    }
    let input = match key {
        "escape" => ShellInput::Escape,
        "arrowup" | "up" => ShellInput::Key(crate::KeyInput::ArrowUp),
        "arrowdown" | "down" => ShellInput::Key(crate::KeyInput::ArrowDown),
        "arrowleft" | "left" => ShellInput::Key(crate::KeyInput::ArrowLeft),
        "arrowright" | "right" => ShellInput::Key(crate::KeyInput::ArrowRight),
        "enter" | "return" => ShellInput::Key(if modifiers.shift {
            crate::KeyInput::ShiftEnter
        } else {
            crate::KeyInput::Enter
        }),
        "tab" => ShellInput::Key(if modifiers.shift {
            crate::KeyInput::ShiftTab
        } else {
            crate::KeyInput::Tab
        }),
        "delete" | "del" => ShellInput::Key(crate::KeyInput::Delete),
        "p" if !modifiers.control
            && !modifiers.alt
            && !modifiers.platform
            && matches!(focused, FocusTarget::Result(_) | FocusTarget::Preview) =>
        {
            ShellInput::Key(crate::KeyInput::TogglePinned)
        }
        "backspace" => {
            let mut text = current_search_text_for_view(view).to_owned();
            text.pop();
            ShellInput::TextInput(text)
        }
        "space" => ShellInput::Key(if modifiers.shift {
            crate::KeyInput::ShiftSpace
        } else {
            crate::KeyInput::Space
        }),
        _ if !modifiers.control && !modifiers.alt && !modifiers.platform => {
            let character = event.keystroke.key_char.as_deref()?;
            ShellInput::TextInput(format!(
                "{}{}",
                current_search_text_for_view(view),
                character
            ))
        }
        _ => return None,
    };
    Some(input)
}

/// 读取视图快照中当前页面共用的搜索文本
///
/// @param view 常驻壳当前视图快照
/// @return 快速选择器或 Library 当前搜索文本
fn current_search_text_for_view(view: &ShellView) -> &str {
    if view.library_visible {
        &view.library.search_text
    } else {
        &view.ui.picker.search_text
    }
}

/// 判断本次壳输入是否可能触发原前台恢复
///
/// 只有实际选择历史条目时服务才会恢复原前台窗口，自动粘贴失败后的自身重新激活
/// 需要通过该预期标记与真实用户失焦区分
///
/// @param view 常驻壳当前视图快照
/// @param input 即将投递的壳输入
/// @return 可能调用原前台恢复时返回 `true`
fn input_may_restore_foreground(view: &ShellView, input: &ShellInput) -> bool {
    match input {
        ShellInput::Key(crate::KeyInput::Enter | crate::KeyInput::ShiftEnter) => {
            !view.settings_visible
                && (view.library_visible || view.quick_picker_visible)
                && matches!(
                    view.ui.focus(),
                    FocusTarget::Result(_) | FocusTarget::Preview
                )
        }
        ShellInput::Pointer(crate::PointerInput::SelectResult { .. }) => {
            view.library_visible || view.quick_picker_visible
        }
        _ => false,
    }
}

/// 计算 UTF-16 范围在搜索框内的近似光标矩形
///
/// 单个 UTF-16 码元按固定宽度估算，并将结果夹紧在搜索框左右内边距之间，
/// 用于将系统输入法候选窗定位到搜索框附近
///
/// @param element_bounds 搜索框在窗口内的边界
/// @param text_length_utf16 当前文本的 UTF-16 长度
/// @param range_utf16 光标或组合文本的 UTF-16 范围
/// @return 输入法候选窗可消费的窗口坐标矩形
fn search_cursor_bounds(
    element_bounds: Bounds<Pixels>,
    text_length_utf16: usize,
    range_utf16: Range<usize>,
) -> Bounds<Pixels> {
    const HORIZONTAL_PADDING: f32 = 8.0;
    const CODE_UNIT_WIDTH: f32 = 8.0;

    let width = element_bounds.size.width.as_f32().max(1.0);
    let padding = HORIZONTAL_PADDING.min(width / 4.0);
    let right_limit = (width - padding).max(padding);
    let start = range_utf16.start.min(text_length_utf16);
    let end = range_utf16.end.min(text_length_utf16).max(start);
    let start_x = (padding + start as f32 * CODE_UNIT_WIDTH).min(right_limit);
    let end_x = (padding + end.max(start + 1) as f32 * CODE_UNIT_WIDTH).min(right_limit);
    let end_x = end_x.max(start_x);
    Bounds::from_corners(
        point(element_bounds.left() + px(start_x), element_bounds.top()),
        point(element_bounds.left() + px(end_x), element_bounds.bottom()),
    )
}

/// 返回历史条目来源应用的显示名称
///
/// @param item 历史条目
/// @return 来源应用可用时返回显示名称或进程标识
fn record_source(item: &ClipRecord) -> Option<&str> {
    crate::ui::record_source(item)
}

/// 将条目安全地截断为预览面板可渲染的纯文本
///
/// @param item 历史条目
/// @param plain_only 是否只使用纯文本表示
/// @param locale 当前界面语言
/// @return 最多 512 个字符的纯文本摘要
fn preview_summary(item: &ClipRecord, plain_only: bool, locale: Locale) -> String {
    crate::ui::safe_record_summary(item, plain_only, None, 512, Localizer::new(locale))
}

/// 为历史条目生成包含类型、安全摘要、来源和复制时间的屏幕阅读器名称
///
/// @param item 历史条目
/// @param locale 当前界面语言
/// @return 可供屏幕阅读器读取的条目名称
fn record_accessibility_label(item: &ClipRecord, locale: Locale) -> String {
    crate::ui::record_accessibility_label(item, locale)
}

/// 返回键盘焦点对应的历史条目
///
/// 焦点停在搜索框或索引越界时返回 `None`，预览面据此显示占位说明
///
/// @param results 当前页面展示的历史条目
/// @param focused 当前焦点目标
/// @return 聚焦的历史条目
fn focused_library_record(results: &[ClipRecord], focused: FocusTarget) -> Option<&ClipRecord> {
    match focused {
        FocusTarget::Result(index) => results.get(index),
        FocusTarget::LibraryAction(action) => {
            action.row_index().and_then(|index| results.get(index))
        }
        _ => None,
    }
}

/// 返回设置页动作在当前状态下的本地化文案
///
/// @param action 设置页动作
/// @param settings 设置页快照
/// @return 动作的本地化文案
fn settings_action_label(action: SettingsAction, settings: &SettingsRoot) -> &'static str {
    let localizer = crate::Localizer::new(settings.locale);
    match action {
        SettingsAction::AutoPaste => {
            if settings.auto_paste_enabled {
                localizer.text(StringKey::DisableAutoPaste)
            } else {
                localizer.text(StringKey::EnableAutoPaste)
            }
        }
        SettingsAction::PauseCapture => {
            if settings.capture_paused {
                localizer.text(StringKey::ResumeCapture)
            } else {
                localizer.text(StringKey::PauseCapture)
            }
        }
        SettingsAction::ReducedMotion => {
            if settings.reduced_motion {
                localizer.text(StringKey::DisableReducedMotion)
            } else {
                localizer.text(StringKey::EnableReducedMotion)
            }
        }
        SettingsAction::ThemeSystem => localizer.text(StringKey::SystemTheme),
        SettingsAction::ThemeLight => localizer.text(StringKey::LightTheme),
        SettingsAction::ThemeDark => localizer.text(StringKey::DarkTheme),
        SettingsAction::LocaleZhCn => localizer.text(StringKey::SimplifiedChinese),
        SettingsAction::LocaleEnUs => localizer.text(StringKey::English),
        SettingsAction::Hotkey => localizer.text(StringKey::ConfigureHotkey),
        SettingsAction::AutoCheckUpdates => {
            if settings.auto_check_updates {
                localizer.text(StringKey::DisableAutoCheckUpdates)
            } else {
                localizer.text(StringKey::EnableAutoCheckUpdates)
            }
        }
        SettingsAction::CheckForUpdates => localizer.text(StringKey::CheckForUpdates),
    }
}

/// 将平台能力快照转换为本地化的可见状态摘要
///
/// @param capabilities 平台能力快照
/// @param locale 当前界面语言
/// @return 面向用户的能力状态摘要
fn capability_summary(capabilities: &PlatformCapabilities, locale: Locale) -> String {
    let localizer = Localizer::new(locale);
    let enabled = localizer.text(StringKey::CapabilityAvailable);
    let labels = [
        localizer.text(StringKey::CapabilityClipboard),
        localizer.text(StringKey::CapabilityGlobalHotkey),
        localizer.text(StringKey::CapabilityAutoPaste),
        localizer.text(StringKey::CapabilityForegroundWindow),
    ];
    let statuses = [
        &capabilities.clipboard,
        &capabilities.global_hotkey,
        &capabilities.auto_paste,
        &capabilities.foreground_window,
    ];
    labels
        .into_iter()
        .zip(statuses)
        .map(|(label, status)| match status {
            CapabilityStatus::Available => format!("{label}: {enabled}"),
            CapabilityStatus::Unavailable { reason } => {
                format!("{label}: {}", localized_unavailable_reason(locale, *reason))
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// 将已完成的缩略图派生数据转换为 GPUI 图片元素
///
/// 图片字节只在缓存命中时复制到 GPUI 的 `Image`，未完成的异步任务保持列表占位状态
///
/// @param item_id 历史条目标识
/// @param artifact 已完成的缩略图派生数据
/// @return 可渲染的图片元素，没有缩略图时返回 `None`
fn thumbnail_element(item_id: i64, artifact: Option<&ThumbnailArtifact>) -> Option<AnyElement> {
    thumbnail_element_with_size(item_id, artifact, 64.0)
}

/// 将已完成的缩略图派生数据转换为指定边长的 GPUI 图片元素
///
/// @param item_id 历史条目标识
/// @param artifact 已完成的缩略图派生数据
/// @param size_px 缩略图边长（像素）
/// @return 可渲染的图片元素，没有缩略图时返回 `None`
fn thumbnail_element_with_size(
    item_id: i64,
    artifact: Option<&ThumbnailArtifact>,
    size_px: f32,
) -> Option<AnyElement> {
    let artifact = artifact?;
    let format = ImageFormat::from_mime_type(&artifact.mime_type).unwrap_or(ImageFormat::Png);
    Some(
        img(Arc::new(Image::from_bytes(format, artifact.data.clone())))
            .id(format!("clipboard-thumbnail-{item_id}"))
            .size(px(size_px))
            .into_any_element(),
    )
}

/// 根据 GPUI 窗口真实字体缩放计算 Library 虚拟列表行高度量
///
/// @param window 当前 GPUI 窗口
/// @return 用于行高和缩略图尺寸的度量边界
fn library_row_metrics(window: &Window) -> LibraryRowMetrics {
    LibraryRowMetrics::from_font_metrics(window.rem_size().as_f32(), window.line_height().as_f32())
}

/// 当前原生窗口呈现的页面。
///
/// 页面路由只依赖常驻壳的状态快照，避免 GPUI 视图直接访问应用服务端口。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiSurface {
    /// 快速选择器
    QuickPicker,
    /// 完整历史库
    Library,
    /// 设置页面
    Settings,
}

impl UiSurface {
    /// 根据常驻壳状态选择当前页面。
    ///
    /// @param shell 常驻壳状态
    /// @return 应显示的页面
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        let view = shell.view();
        if view.library_visible {
            Self::Library
        } else if view.settings_visible {
            Self::Settings
        } else {
            Self::QuickPicker
        }
    }
}

/// 当前常驻窗口应持有真实键盘与辅助功能焦点的控件槽位
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusSlot {
    /// 窗口根节点，作为隐藏时的回退焦点
    Root,
    /// 快速选择器搜索框
    PickerSearch,
    /// 快速选择器锁定按钮
    PickerLock,
    /// 快速选择器历史列表容器
    PickerList,
    /// 快速选择器预览区域
    PickerPreview,
    /// 快速选择器撤销删除按钮
    PickerUndoDelete,
    /// Library 搜索框
    LibrarySearch,
    /// Library 历史列表容器
    LibraryList,
    /// Library 预览区域
    LibraryPreview,
    /// Library 维护动作按钮
    LibraryAction(LibraryActionTarget),
    /// 设置页的动作按钮
    SettingsButton(usize),
}

/// 焦点槽位对应的物理 GPUI 焦点句柄种类
///
/// 行级维护动作复用同一组独立句柄，使虚拟列表切换活动行时仍稳定落到标准 focus handle
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusHandleSlot {
    Root,
    PickerSearch,
    PickerLock,
    PickerList,
    PickerPreview,
    PickerUndoDelete,
    LibrarySearch,
    LibraryList,
    LibraryPreview,
    LibraryRowSelection,
    LibraryRowPin,
    LibraryRowDelete,
    LibraryRowIgnoreSource,
    LibraryUndoDelete,
    LibraryDeleteSelected,
    LibraryClearHistory,
    LibraryClearAll,
    LibraryConfirmClearAll,
    LibraryCancelClearAll,
    LibraryClose,
    SettingsButton(usize),
}

impl FocusSlot {
    /// 将视图焦点槽位映射到具体的 GPUI 焦点句柄种类
    ///
    /// @return 独立的焦点句柄种类，全量 Library 动作不会回退到根节点
    fn handle_slot(self) -> FocusHandleSlot {
        match self {
            Self::Root => FocusHandleSlot::Root,
            Self::PickerSearch => FocusHandleSlot::PickerSearch,
            Self::PickerLock => FocusHandleSlot::PickerLock,
            Self::PickerList => FocusHandleSlot::PickerList,
            Self::PickerPreview => FocusHandleSlot::PickerPreview,
            Self::PickerUndoDelete => FocusHandleSlot::PickerUndoDelete,
            Self::LibrarySearch => FocusHandleSlot::LibrarySearch,
            Self::LibraryList => FocusHandleSlot::LibraryList,
            Self::LibraryPreview => FocusHandleSlot::LibraryPreview,
            Self::LibraryAction(action) => match action {
                LibraryActionTarget::ToggleSelection { .. } => FocusHandleSlot::LibraryRowSelection,
                LibraryActionTarget::TogglePinned { .. } => FocusHandleSlot::LibraryRowPin,
                LibraryActionTarget::DeleteResult { .. } => FocusHandleSlot::LibraryRowDelete,
                LibraryActionTarget::IgnoreSource { .. } => FocusHandleSlot::LibraryRowIgnoreSource,
                LibraryActionTarget::UndoDelete => FocusHandleSlot::LibraryUndoDelete,
                LibraryActionTarget::DeleteSelected => FocusHandleSlot::LibraryDeleteSelected,
                LibraryActionTarget::ClearHistory => FocusHandleSlot::LibraryClearHistory,
                LibraryActionTarget::ClearAll => FocusHandleSlot::LibraryClearAll,
                LibraryActionTarget::ConfirmClearAll => FocusHandleSlot::LibraryConfirmClearAll,
                LibraryActionTarget::CancelClearAll => FocusHandleSlot::LibraryCancelClearAll,
                LibraryActionTarget::Close => FocusHandleSlot::LibraryClose,
            },
            Self::SettingsButton(index) => FocusHandleSlot::SettingsButton(index),
        }
    }
}

/// 根据常驻壳视图解析真实焦点应落到的控件槽位
///
/// 页面不可见时回到根节点，设置页索引越界时夹紧到最后一个动作
///
/// @param view 常驻壳的只读状态快照
/// @param settings_action_count 设置页动作总数
/// @return 当前应聚焦的控件槽位
fn focus_slot_for_view(view: &ShellView, settings_action_count: usize) -> FocusSlot {
    if view.settings_visible {
        if settings_action_count == 0 {
            return FocusSlot::Root;
        }
        let index = view.ui.settings_focus_index.min(settings_action_count - 1);
        return FocusSlot::SettingsButton(index);
    }
    if view.library_visible {
        return match view.ui.focus() {
            FocusTarget::Search | FocusTarget::Lock => FocusSlot::LibrarySearch,
            FocusTarget::Result(_) => FocusSlot::LibraryList,
            FocusTarget::Preview => FocusSlot::LibraryPreview,
            FocusTarget::LibraryAction(action) => FocusSlot::LibraryAction(action),
        };
    }
    if view.quick_picker_visible {
        return match view.ui.focus() {
            FocusTarget::Search => FocusSlot::PickerSearch,
            FocusTarget::Lock => FocusSlot::PickerLock,
            FocusTarget::Result(_) => FocusSlot::PickerList,
            FocusTarget::Preview => FocusSlot::PickerPreview,
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
                if view.ui.picker.delete_undo_available =>
            {
                FocusSlot::PickerUndoDelete
            }
            FocusTarget::LibraryAction(_) => FocusSlot::Root,
        };
    }
    FocusSlot::Root
}

/// 判断快速选择器撤销按钮是否持有逻辑或真实 GPUI 焦点
///
/// @param focused 快速选择器当前逻辑焦点
/// @param handle_focused 原生撤销按钮句柄是否持有真实焦点
/// @return 当前应显示焦点环并接管键盘激活时返回 `true`
fn quick_picker_undo_focused(focused: FocusTarget, handle_focused: bool) -> bool {
    matches!(
        focused,
        FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
    ) || handle_focused
}

/// 记录最近一次已经同步到 GPUI 的焦点槽位
///
/// 仅在页面切换或逻辑焦点目标变化时移动真实焦点，避免用户鼠标聚焦控件后又被每帧抢回
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FocusSyncState {
    /// 最近一次同步的槽位
    applied: Option<FocusSlot>,
}

impl FocusSyncState {
    /// 判断目标槽位是否需要同步到 GPUI
    ///
    /// @param target 视图当前期望的焦点槽位
    /// @return 需要移动真实焦点时返回 `true`
    fn needs_sync(&mut self, target: FocusSlot) -> bool {
        if self.applied == Some(target) {
            return false;
        }
        self.applied = Some(target);
        true
    }

    /// 清除已同步记录，使下一次渲染重新应用当前目标焦点
    fn reset(&mut self) {
        self.applied = None;
    }
}

/// 当前键盘焦点对应的历史列表滚动目标
///
/// 同时记录页面与条目索引，页面切换后即使索引相同也会滚动到新列表的对应行
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResultScrollTarget {
    /// 目标列表所属页面
    surface: UiSurface,
    /// 目标条目在结果集中的索引
    index: usize,
}

/// 记录最近一次已请求的历史列表滚动目标
///
/// 仅在焦点条目或页面变化时触发滚动，避免每帧渲染抢回用户手动滚动的位置
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ListScrollSyncState {
    /// 最近一次请求滚动的目标
    applied: Option<ResultScrollTarget>,
}

impl ListScrollSyncState {
    /// 返回当前渲染帧需要滚动到的目标
    ///
    /// @param target 当前视图期望滚动到的目标，焦点不在有效结果上时为 `None`
    /// @return 目标发生变化时返回新目标，其余情况返回 `None`
    fn next(&mut self, target: Option<ResultScrollTarget>) -> Option<ResultScrollTarget> {
        if self.applied == target {
            return None;
        }
        self.applied = target;
        target
    }

    /// 清除已滚动记录，使下一次渲染重新滚动到当前焦点条目
    fn reset(&mut self) {
        self.applied = None;
    }
}

/// 根据常驻壳视图解析需要滚动到的历史列表条目
///
/// 只在页面可见且焦点落在结果集内的真实条目时返回目标，搜索框与预览焦点不触发滚动
///
/// @param view 常驻壳的只读状态快照
/// @return 需要滚动到的页面与条目索引
fn focused_result_scroll_target(view: &ShellView) -> Option<ResultScrollTarget> {
    if view.settings_visible {
        return None;
    }
    let (surface, focused, result_count) = if view.library_visible {
        (
            UiSurface::Library,
            view.ui.focus(),
            view.library.results.len(),
        )
    } else if view.quick_picker_visible {
        (
            UiSurface::QuickPicker,
            view.ui.focus(),
            view.ui.picker.results.len(),
        )
    } else {
        return None;
    };
    match focused {
        FocusTarget::Result(index) if index < result_count => {
            Some(ResultScrollTarget { surface, index })
        }
        FocusTarget::LibraryAction(action) if surface == UiSurface::Library => action
            .row_index()
            .filter(|index| *index < result_count)
            .map(|index| ResultScrollTarget { surface, index }),
        _ => None,
    }
}

/// 将滚动目标应用到对应页面的虚拟列表滚动句柄
///
/// 使用最小滚动策略，使目标行进入视口并尽量保持其余可见行的位置稳定
///
/// @param quick_picker_handle 快速选择器虚拟列表滚动句柄
/// @param library_handle Library 虚拟列表滚动句柄
/// @param target 需要滚动到的页面与条目索引
fn apply_result_scroll(
    quick_picker_handle: &UniformListScrollHandle,
    library_handle: &UniformListScrollHandle,
    target: ResultScrollTarget,
) {
    match target.surface {
        UiSurface::QuickPicker => {
            quick_picker_handle.scroll_to_item(target.index, ScrollStrategy::Nearest);
        }
        UiSurface::Library => {
            library_handle.scroll_to_item(target.index, ScrollStrategy::Nearest);
        }
        UiSurface::Settings => {}
    }
}

/// GPUI 快速选择器窗口的根视图
///
/// 该根视图只保存窗口绘制所需的稳定状态，显示和隐藏通过公开方法形成宿主 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickPickerRoot {
    visible: bool,
    empty: bool,
    search_text: String,
    results: Vec<ClipRecord>,
    thumbnails: HashMap<i64, ThumbnailArtifact>,
    preview_record: Option<ClipRecord>,
    plain_text_preview: bool,
    result_count: usize,
    focused: FocusTarget,
    locked: bool,
    locale: Locale,
    theme: ThemeMode,
    tokens: VisualTokens,
    capabilities: PlatformCapabilities,
    status_message: Option<String>,
    delete_undo_available: bool,
    delete_undo_count: usize,
}

impl QuickPickerRoot {
    /// 根据常驻壳状态创建快速选择器根视图
    ///
    /// @param shell 常驻壳状态
    /// @return 可交给 GPUI 窗口的根视图
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        Self {
            visible: shell.view().quick_picker_visible,
            empty: shell.view().quick_picker_empty,
            search_text: shell.view().ui.picker.search_text.clone(),
            results: shell.view().ui.picker.results.clone(),
            thumbnails: shell.thumbnail_artifacts(),
            preview_record: shell.view().ui.picker.preview_record().cloned(),
            plain_text_preview: shell.view().ui.picker.plain_text_preview,
            result_count: shell.view().ui.picker.results.len(),
            focused: shell.view().ui.focus(),
            locked: shell.view().ui.picker.is_locked(),
            locale: shell.view().ui.locale,
            theme: shell.view().ui.theme_mode,
            tokens: shell.view().ui.tokens,
            capabilities: shell.view().capabilities.clone(),
            status_message: shell.view().ui.status_message.clone(),
            delete_undo_available: shell.view().ui.picker.delete_undo_available,
            delete_undo_count: shell.view().ui.picker.delete_undo_count,
        }
    }

    /// 创建指定初始状态的快速选择器根视图
    ///
    /// @param visible 是否显示快速选择器内容
    /// @param empty 是否显示空状态
    /// @return 快速选择器根视图
    pub fn new(visible: bool, empty: bool) -> Self {
        Self {
            visible,
            empty,
            search_text: String::new(),
            results: Vec::new(),
            thumbnails: HashMap::new(),
            preview_record: None,
            plain_text_preview: false,
            result_count: 0,
            focused: FocusTarget::Search,
            locked: false,
            locale: Locale::ZhCn,
            theme: ThemeMode::System,
            tokens: VisualTokens::for_theme(ThemeMode::System),
            capabilities: PlatformCapabilities::available(),
            status_message: None,
            delete_undo_available: false,
            delete_undo_count: 0,
        }
    }

    /// 返回快速选择器是否显示
    ///
    /// @return 显示时返回 `true`
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 设置快速选择器显示状态
    ///
    /// @param visible 是否显示快速选择器内容
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// 显示快速选择器内容
    pub fn show(&mut self) {
        self.set_visible(true);
    }

    /// 隐藏快速选择器内容
    pub fn hide(&mut self) {
        self.set_visible(false);
    }

    /// 返回当前是否为空状态
    ///
    /// @return 没有历史条目时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// 更新空状态
    ///
    /// @param empty 没有历史条目时传入 `true`
    pub fn set_empty(&mut self, empty: bool) {
        self.empty = empty;
    }

    /// 返回搜索框文本。
    pub fn search_text(&self) -> &str {
        &self.search_text
    }

    /// 返回当前结果数量。
    pub fn result_count(&self) -> usize {
        self.result_count
    }

    /// 返回当前焦点目标。
    pub fn focused(&self) -> FocusTarget {
        self.focused
    }

    /// 返回快速选择器当前是否锁定
    ///
    /// @return 锁定后失焦保持打开时返回 `true`
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// 返回当前快速选择器使用的视觉令牌
    ///
    /// @return 快速选择器的主题、颜色和圆角令牌
    pub fn visual_tokens(&self) -> VisualTokens {
        self.tokens
    }
}

impl Render for QuickPickerRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.element()
    }
}

impl QuickPickerRoot {
    fn element(&self) -> AnyElement {
        let localizer = crate::Localizer::new(self.locale);
        let search_value = if self.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            self.search_text.clone()
        };
        let count_label = localizer.format_count(StringKey::ResultCount, self.result_count);
        let focus_label = match self.focused {
            FocusTarget::Search => localizer.text(StringKey::SearchFocused),
            FocusTarget::Lock => localizer.text(if self.locked {
                StringKey::UnlockPicker
            } else {
                StringKey::LockPicker
            }),
            FocusTarget::Result(_) => localizer.text(StringKey::ResultListFocused),
            FocusTarget::Preview => localizer.text(StringKey::PreviewFocused),
            FocusTarget::LibraryAction(_) => localizer.text(StringKey::ResultListFocused),
        };
        let tokens = self.tokens;
        let lock_label = localizer.text(if self.locked {
            StringKey::UnlockPicker
        } else {
            StringKey::LockPicker
        });
        let lock_state = localizer.text(if self.locked {
            StringKey::PickerLocked
        } else {
            StringKey::PickerUnlocked
        });
        let mut lock = div()
            .id("quick-picker-lock-seam")
            .role(Role::Button)
            .tab_index(0)
            .aria_label(lock_label)
            .aria_description(lock_state)
            .aria_toggled(if self.locked {
                Toggled::True
            } else {
                Toggled::False
            })
            .p_2()
            .child(lock_label);
        if matches!(self.focused, FocusTarget::Lock) {
            lock = lock
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        let mut search = div()
            .id("quick-picker-search-seam")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value);
        if matches!(self.focused, FocusTarget::Search) {
            search = search
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::QuickPicker))
                    .child(search)
                    .child(count_label)
                    .child(focus_label)
                    .child(lock)
                    .child(
                        div()
                            .id("quick-picker-history-list-seam")
                            .role(Role::List)
                            .aria_label(localizer.text(StringKey::HistoryList))
                            .child(localizer.text(StringKey::HistoryList)),
                    )
            })
            .into_any_element()
    }
}

/// Library 页面根视图状态。
///
/// 该类型只承载可渲染状态，列表数据由 `GpuiResidentShell::view` 快照注入。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryRoot {
    visible: bool,
    search_text: String,
    kind_filter: Option<ClipKind>,
    pinned_filter: PinnedFilter,
    results: Vec<ClipRecord>,
    thumbnails: HashMap<i64, ThumbnailArtifact>,
    preview_representations: Option<ClipboardRepresentations>,
    result_count: usize,
    selected_ids: Vec<i64>,
    clear_all_confirmation_pending: bool,
    focused: FocusTarget,
    locale: Locale,
    theme: ThemeMode,
    tokens: VisualTokens,
    capabilities: PlatformCapabilities,
    status_message: Option<String>,
    delete_undo_available: bool,
    delete_undo_count: usize,
}

impl LibraryRoot {
    /// 从常驻壳状态创建 Library 根视图。
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        let view = shell.view();
        Self {
            visible: view.library_visible,
            search_text: view.library.search_text.clone(),
            kind_filter: view.library.kind_filter,
            pinned_filter: view.library.pinned_filter,
            results: view.library.results.clone(),
            thumbnails: shell.thumbnail_artifacts(),
            preview_representations: None,
            result_count: view.library.results.len(),
            selected_ids: view.library.selected_ids.clone(),
            clear_all_confirmation_pending: view.library.clear_all_confirmation_pending,
            focused: view.ui.focus(),
            locale: view.ui.locale,
            theme: view.ui.theme_mode,
            tokens: view.ui.tokens,
            capabilities: view.capabilities.clone(),
            status_message: view.ui.status_message.clone(),
            delete_undo_available: view.ui.picker.delete_undo_available,
            delete_undo_count: view.ui.picker.delete_undo_count,
        }
    }

    /// 返回 Library 是否可见。
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 返回 Library 的结果数。
    pub fn result_count(&self) -> usize {
        self.result_count
    }

    /// 返回当前 Library 内容类型筛选。
    pub fn kind_filter(&self) -> Option<ClipKind> {
        self.kind_filter
    }

    /// 返回当前 Library 固定状态筛选。
    pub fn pinned_filter(&self) -> PinnedFilter {
        self.pinned_filter
    }

    /// 返回当前键盘焦点落到的历史条目
    ///
    /// 焦点停在搜索框或没有结果时返回 `None`，预览面据此显示占位说明
    ///
    /// @return 聚焦的历史条目
    pub fn focused_record(&self) -> Option<&ClipRecord> {
        focused_library_record(&self.results, self.focused)
    }

    /// 返回当前 Library 使用的视觉令牌
    ///
    /// @return Library 的主题、颜色和圆角令牌
    pub fn visual_tokens(&self) -> VisualTokens {
        self.tokens
    }
}

impl Render for LibraryRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.element()
    }
}

impl LibraryRoot {
    fn element(&self) -> AnyElement {
        let localizer = crate::Localizer::new(self.locale);
        let search_value = if self.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            self.search_text.clone()
        };
        let count_label = localizer.format_count(StringKey::HistoryCount, self.result_count);
        let tokens = self.tokens;
        let search = div()
            .id("library-search-seam")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value);
        let filters = div()
            .id("library-filters-seam")
            .flex()
            .gap_2()
            .child(localizer.text(StringKey::FilterKindLabel))
            .child(match self.kind_filter {
                None => localizer.text(StringKey::FilterAll),
                Some(ClipKind::Text) => localizer.text(StringKey::TextItem),
                Some(ClipKind::Html) => localizer.text(StringKey::HtmlItem),
                Some(ClipKind::Image) => localizer.text(StringKey::ImageItem),
                Some(ClipKind::FileUri) => localizer.text(StringKey::FileItem),
            })
            .child(localizer.text(StringKey::FilterPinnedLabel))
            .child(match self.pinned_filter {
                PinnedFilter::All => localizer.text(StringKey::FilterAll),
                PinnedFilter::PinnedOnly => localizer.text(StringKey::FilterPinnedOnly),
                PinnedFilter::UnpinnedOnly => localizer.text(StringKey::FilterUnpinnedOnly),
            })
            .child(localizer.text(StringKey::ResetFilters));
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::HistoryList))
                    .child(search)
                    .child(filters)
                    .child(count_label)
                    .child(if self.clear_all_confirmation_pending {
                        localizer.text(StringKey::ClearAllConfirmation)
                    } else {
                        ""
                    })
            })
            .into_any_element()
    }
}

/// Settings 页面根视图状态。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsRoot {
    visible: bool,
    auto_paste_enabled: bool,
    capture_paused: bool,
    locale: Locale,
    theme: ThemeMode,
    reduced_motion: bool,
    settings_focus_index: usize,
    registered_hotkey: String,
    hotkey_input_active: bool,
    hotkey_draft: String,
    ignored_source_apps: Vec<String>,
    ignored_source_app_input_active: bool,
    ignored_source_app_draft: String,
    current_version: String,
    auto_check_updates: bool,
    update_state: UpdateState,
    update_in_place_supported: bool,
    tokens: VisualTokens,
    capabilities: PlatformCapabilities,
    status_message: Option<String>,
}

impl SettingsRoot {
    /// 从常驻壳状态创建设置根视图。
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        let view = shell.view();
        Self {
            visible: view.settings_visible,
            auto_paste_enabled: view.auto_paste_enabled,
            capture_paused: view.capture_paused,
            locale: view.ui.locale,
            theme: view.ui.theme_mode,
            reduced_motion: view.ui.motion.reduced,
            settings_focus_index: view.ui.settings_focus_index,
            registered_hotkey: view.ui.registered_hotkey.clone(),
            hotkey_input_active: view.ui.hotkey_input_active,
            hotkey_draft: view.ui.hotkey_draft.clone(),
            ignored_source_apps: view.ui.ignored_source_apps.clone(),
            ignored_source_app_input_active: view.ui.ignored_source_app_input_active,
            ignored_source_app_draft: view.ui.ignored_source_app_draft.clone(),
            current_version: view.current_version.clone(),
            auto_check_updates: view.auto_check_updates,
            update_state: view.update_state.clone(),
            update_in_place_supported: view.update_in_place_supported,
            tokens: view.ui.tokens,
            capabilities: view.capabilities.clone(),
            status_message: view.ui.status_message.clone(),
        }
    }

    /// 返回当前同步到设置页的规范化已忽略来源应用列表
    pub fn ignored_source_apps(&self) -> &[String] {
        &self.ignored_source_apps
    }

    /// 返回设置页面是否可见。
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 返回当前设置页面使用的视觉令牌
    ///
    /// @return 设置页面的主题、颜色和圆角令牌
    pub fn visual_tokens(&self) -> VisualTokens {
        self.tokens
    }
}

impl Render for SettingsRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.element()
    }
}

impl SettingsRoot {
    fn element(&self) -> AnyElement {
        let localizer = crate::Localizer::new(self.locale);
        let language = match self.locale {
            Locale::ZhCn => localizer.text(StringKey::SimplifiedChinese),
            Locale::EnUs => localizer.text(StringKey::English),
        };
        let theme = match self.theme {
            ThemeMode::System => localizer.text(StringKey::SystemTheme),
            ThemeMode::Light => localizer.text(StringKey::LightTheme),
            ThemeMode::Dark => localizer.text(StringKey::DarkTheme),
        };
        let auto_paste = if self.auto_paste_enabled {
            localizer.text(StringKey::Enabled)
        } else {
            localizer.text(StringKey::Disabled)
        };
        let capture = if self.capture_paused {
            localizer.text(StringKey::Paused)
        } else {
            localizer.text(StringKey::Running)
        };
        let reduced_motion = if self.reduced_motion {
            localizer.text(StringKey::Enabled)
        } else {
            localizer.text(StringKey::Disabled)
        };
        let auto_check_updates = if self.auto_check_updates {
            localizer.text(StringKey::Enabled)
        } else {
            localizer.text(StringKey::Disabled)
        };
        let version_label = localizer.template(
            StringKey::CurrentVersion,
            &[("version", &self.current_version)],
        );
        let update_status =
            localizer.update_status_text(&self.update_state, self.update_in_place_supported);
        let status = format!(
            "{}: {}; {}: {}; {}: {}; {}: {}; {}: {}; {}: {}",
            localizer.text(StringKey::AutoPaste),
            auto_paste,
            localizer.text(StringKey::Capture),
            capture,
            localizer.text(StringKey::ReducedMotion),
            reduced_motion,
            localizer.text(StringKey::Language),
            language,
            localizer.text(StringKey::Theme),
            theme,
            localizer.text(StringKey::AutoCheckUpdates),
            auto_check_updates,
        );
        let tokens = self.tokens;
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::Settings))
                    .child(status)
                    .child(format!(
                        "{}: {version_label}; {update_status}",
                        localizer.text(StringKey::Updates)
                    ))
                    .child(self.ignored_source_apps_element(localizer))
            })
            .into_any_element()
    }

    fn ignored_source_apps_element(&self, localizer: crate::Localizer) -> AnyElement {
        let mut section = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(localizer.text(StringKey::IgnoredSourceApps));
        if self.ignored_source_apps.is_empty() {
            section = section.child(localizer.text(StringKey::IgnoredSourceAppsEmpty));
        } else {
            for app in &self.ignored_source_apps {
                section = section.child(format!(
                    "{app} [{}]",
                    localizer.text(StringKey::UnignoreSourceApp)
                ));
            }
        }
        section.into_any_element()
    }
}

/// 三个页面共用的 GPUI 根视图。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentRoot {
    /// 当前路由页面
    pub surface: UiSurface,
    /// 快速选择器页面
    pub quick_picker: QuickPickerRoot,
    /// Library 页面
    pub library: LibraryRoot,
    /// Settings 页面
    pub settings: SettingsRoot,
}

impl ResidentRoot {
    /// 从常驻壳状态创建页面根视图。
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        Self::from_view_with_thumbnails(shell.view(), shell.thumbnail_artifacts())
    }

    /// 从常驻壳的只读快照创建页面根视图。
    pub fn from_view(view: &ShellView) -> Self {
        Self::from_view_with_thumbnails(view, HashMap::new())
    }

    /// 从常驻壳快照和缩略图快照创建页面根视图
    ///
    /// @param view 常驻壳的只读状态快照
    /// @param thumbnails 按历史条目标识索引的已生成缩略图
    /// @return 可交给 GPUI 窗口的页面根视图
    pub fn from_view_with_thumbnails(
        view: &ShellView,
        thumbnails: HashMap<i64, ThumbnailArtifact>,
    ) -> Self {
        Self::from_view_with_thumbnails_and_preview(view, thumbnails, None)
    }

    /// 从常驻壳快照、缩略图快照和 Library 预览表示创建页面根视图
    ///
    /// @param view 常驻壳的只读状态快照
    /// @param thumbnails 按历史条目标识索引的已生成缩略图
    /// @param preview_representations 当前 Library 预览条目可用的内容表示
    /// @return 可交给 GPUI 窗口的页面根视图
    pub fn from_view_with_thumbnails_and_preview(
        view: &ShellView,
        thumbnails: HashMap<i64, ThumbnailArtifact>,
        preview_representations: Option<ClipboardRepresentations>,
    ) -> Self {
        Self {
            surface: if view.library_visible {
                UiSurface::Library
            } else if view.settings_visible {
                UiSurface::Settings
            } else {
                UiSurface::QuickPicker
            },
            quick_picker: QuickPickerRoot {
                visible: view.quick_picker_visible,
                empty: view.quick_picker_empty,
                search_text: view.ui.picker.search_text.clone(),
                results: view.ui.picker.results.clone(),
                thumbnails: thumbnails.clone(),
                preview_record: view.ui.picker.preview_record().cloned(),
                plain_text_preview: view.ui.picker.plain_text_preview,
                result_count: view.ui.picker.results.len(),
                focused: view.ui.focus(),
                locked: view.ui.picker.is_locked(),
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                tokens: view.ui.tokens,
                capabilities: view.capabilities.clone(),
                status_message: view.ui.status_message.clone(),
                delete_undo_available: view.ui.picker.delete_undo_available,
                delete_undo_count: view.ui.picker.delete_undo_count,
            },
            library: LibraryRoot {
                visible: view.library_visible,
                search_text: view.library.search_text.clone(),
                kind_filter: view.library.kind_filter,
                pinned_filter: view.library.pinned_filter,
                results: view.library.results.clone(),
                thumbnails,
                preview_representations,
                result_count: view.library.results.len(),
                selected_ids: view.library.selected_ids.clone(),
                clear_all_confirmation_pending: view.library.clear_all_confirmation_pending,
                focused: view.ui.focus(),
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                tokens: view.ui.tokens,
                capabilities: view.capabilities.clone(),
                status_message: view.ui.status_message.clone(),
                delete_undo_available: view.ui.picker.delete_undo_available,
                delete_undo_count: view.ui.picker.delete_undo_count,
            },
            settings: SettingsRoot {
                visible: view.settings_visible,
                auto_paste_enabled: view.auto_paste_enabled,
                capture_paused: view.capture_paused,
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                reduced_motion: view.ui.motion.reduced,
                settings_focus_index: view.ui.settings_focus_index,
                registered_hotkey: view.ui.registered_hotkey.clone(),
                hotkey_input_active: view.ui.hotkey_input_active,
                hotkey_draft: view.ui.hotkey_draft.clone(),
                ignored_source_apps: view.ui.ignored_source_apps.clone(),
                ignored_source_app_input_active: view.ui.ignored_source_app_input_active,
                ignored_source_app_draft: view.ui.ignored_source_app_draft.clone(),
                current_version: view.current_version.clone(),
                auto_check_updates: view.auto_check_updates,
                update_state: view.update_state.clone(),
                update_in_place_supported: view.update_in_place_supported,
                tokens: view.ui.tokens,
                capabilities: view.capabilities.clone(),
                status_message: view.ui.status_message.clone(),
            },
        }
    }
}

impl Render for ResidentRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match self.surface {
            UiSurface::QuickPicker => self.quick_picker.element(),
            UiSurface::Library => self.library.element(),
            UiSurface::Settings => self.settings.element(),
        }
    }
}

/// 常驻窗口持有的独立 GPUI 焦点句柄集合
///
/// 搜索框、列表容器、预览区域与设置按钮分别使用独立句柄，辅助功能焦点才能落到真实控件
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct FocusHandles {
    /// 根节点回退句柄
    root: FocusHandle,
    /// 快速选择器搜索框
    picker_search: FocusHandle,
    /// 快速选择器锁定按钮
    picker_lock: FocusHandle,
    /// 快速选择器历史列表
    picker_list: FocusHandle,
    /// 快速选择器预览区域
    picker_preview: FocusHandle,
    /// 快速选择器撤销删除按钮
    picker_undo_delete: FocusHandle,
    /// Library 搜索框
    library_search: FocusHandle,
    /// Library 历史列表
    library_list: FocusHandle,
    /// Library 预览区域
    library_preview: FocusHandle,
    /// Library 活动结果行的批量选择按钮
    library_row_selection: FocusHandle,
    /// Library 活动结果行的固定按钮
    library_row_pin: FocusHandle,
    /// Library 活动结果行的删除按钮
    library_row_delete: FocusHandle,
    /// Library 活动结果行的忽略来源按钮
    library_row_ignore_source: FocusHandle,
    /// Library 工具栏的撤销删除按钮
    library_undo_delete: FocusHandle,
    /// Library 工具栏的删除选中按钮
    library_delete_selected: FocusHandle,
    /// Library 工具栏的清空历史按钮
    library_clear_history: FocusHandle,
    /// Library 工具栏的清空全部按钮
    library_clear_all: FocusHandle,
    /// Library 清空全部确认层的确认按钮
    library_confirm_clear_all: FocusHandle,
    /// Library 清空全部确认层的取消按钮
    library_cancel_clear_all: FocusHandle,
    /// Library 工具栏的关闭按钮
    library_close: FocusHandle,
    /// Library 筛选按钮（5 个类型 + 3 个固定状态）
    library_filter_buttons: [FocusHandle; 8],
    /// Library 重置筛选按钮
    library_reset_filters: FocusHandle,
    /// 设置页动作按钮
    settings_buttons: Vec<FocusHandle>,
    /// 设置页“下载并更新”按钮
    settings_download_and_update: FocusHandle,
    /// 设置页“打开下载页面”按钮
    settings_open_release_url: FocusHandle,
    /// 设置页“复制下载链接”按钮
    settings_copy_release_url: FocusHandle,
    /// 设置页“添加忽略来源应用”按钮
    settings_add_ignored_source_app: FocusHandle,
    /// 设置页逐行“取消忽略”按钮
    settings_unignore_source_apps: Vec<FocusHandle>,
}

impl FocusHandles {
    /// 在当前视图上下文中创建全部独立焦点句柄
    ///
    /// @param cx 当前视图上下文
    /// @return 绑定到各核心控件的焦点句柄集合
    fn new(cx: &mut Context<NativeResidentView>) -> Self {
        Self {
            root: cx.focus_handle(),
            picker_search: cx.focus_handle(),
            picker_lock: cx.focus_handle(),
            picker_list: cx.focus_handle(),
            picker_preview: cx.focus_handle(),
            picker_undo_delete: cx.focus_handle(),
            library_search: cx.focus_handle(),
            library_list: cx.focus_handle(),
            library_preview: cx.focus_handle(),
            library_row_selection: cx.focus_handle(),
            library_row_pin: cx.focus_handle(),
            library_row_delete: cx.focus_handle(),
            library_row_ignore_source: cx.focus_handle(),
            library_undo_delete: cx.focus_handle(),
            library_delete_selected: cx.focus_handle(),
            library_clear_history: cx.focus_handle(),
            library_clear_all: cx.focus_handle(),
            library_confirm_clear_all: cx.focus_handle(),
            library_cancel_clear_all: cx.focus_handle(),
            library_close: cx.focus_handle(),
            library_filter_buttons: std::array::from_fn(|_| cx.focus_handle()),
            library_reset_filters: cx.focus_handle(),
            settings_buttons: (0..SETTINGS_ACTIONS.len())
                .map(|_| cx.focus_handle())
                .collect(),
            settings_download_and_update: cx.focus_handle(),
            settings_open_release_url: cx.focus_handle(),
            settings_copy_release_url: cx.focus_handle(),
            settings_add_ignored_source_app: cx.focus_handle(),
            settings_unignore_source_apps: Vec::new(),
        }
    }

    /// 返回指定焦点槽位对应的句柄
    ///
    /// @param slot 焦点槽位
    /// @return 该槽位拥有的焦点句柄，索引越界时回退到根句柄
    fn handle(&self, slot: FocusSlot) -> &FocusHandle {
        match slot.handle_slot() {
            FocusHandleSlot::Root => &self.root,
            FocusHandleSlot::PickerSearch => &self.picker_search,
            FocusHandleSlot::PickerLock => &self.picker_lock,
            FocusHandleSlot::PickerList => &self.picker_list,
            FocusHandleSlot::PickerPreview => &self.picker_preview,
            FocusHandleSlot::PickerUndoDelete => &self.picker_undo_delete,
            FocusHandleSlot::LibrarySearch => &self.library_search,
            FocusHandleSlot::LibraryList => &self.library_list,
            FocusHandleSlot::LibraryPreview => &self.library_preview,
            FocusHandleSlot::LibraryRowSelection => &self.library_row_selection,
            FocusHandleSlot::LibraryRowPin => &self.library_row_pin,
            FocusHandleSlot::LibraryRowDelete => &self.library_row_delete,
            FocusHandleSlot::LibraryRowIgnoreSource => &self.library_row_ignore_source,
            FocusHandleSlot::LibraryUndoDelete => &self.library_undo_delete,
            FocusHandleSlot::LibraryDeleteSelected => &self.library_delete_selected,
            FocusHandleSlot::LibraryClearHistory => &self.library_clear_history,
            FocusHandleSlot::LibraryClearAll => &self.library_clear_all,
            FocusHandleSlot::LibraryConfirmClearAll => &self.library_confirm_clear_all,
            FocusHandleSlot::LibraryCancelClearAll => &self.library_cancel_clear_all,
            FocusHandleSlot::LibraryClose => &self.library_close,
            FocusHandleSlot::SettingsButton(index) => {
                self.settings_buttons.get(index).unwrap_or(&self.root)
            }
        }
    }
}

/// 事件泵需要对原生窗口执行的宿主级动作
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostWindowAction {
    /// 保持当前窗口状态
    None,
    /// 激活应用并恢复窗口
    Activate,
    /// 隐藏应用窗口但保持常驻进程
    Hide,
}

/// 窗口失焦观察后的路由结果
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowDeactivationRoute {
    /// 保持当前窗口与选择器状态
    None,
    /// 按失焦关闭路径隐藏 Quick Picker 并恢复原前台
    CloseQuickPicker,
}

/// 过滤自身前台恢复造成的短暂失焦
///
/// 自动粘贴流程会先把前台交还给目标应用再重新激活 Quick Picker，这一代失焦不能
/// 当作真实用户失焦关闭选择器；启动隐藏、Settings/Library 与关闭流程由可见性过滤
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PickerActivationGuard {
    /// 下一次失焦是否来自选择流程的预期原前台恢复
    suppress_restore_deactivation: bool,
}

/// 单次扫描归类失焦保护关心的选择与恢复事件结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RestoreEventSummary {
    /// 本批事件是否包含剪切板写回完成
    clipboard_written: bool,
    /// 本批事件是否包含前台窗口恢复失败
    restore_failed: bool,
    /// 本批事件是否包含自动粘贴失败
    paste_failed: bool,
}

impl RestoreEventSummary {
    /// 统计本批界面事件中的写回、恢复失败与粘贴失败信号
    ///
    /// @param events 待归类的界面事件列表
    /// @return 单次扫描得到的事件分类结果
    fn from_events(events: &[UiEvent]) -> Self {
        let mut summary = Self::default();
        for event in events {
            match event {
                UiEvent::ClipboardWriteCompleted { .. } => summary.clipboard_written = true,
                UiEvent::Error {
                    code: clipboard_domain::ErrorCode::ForegroundRestoreFailed,
                } => summary.restore_failed = true,
                UiEvent::PasteFailed { .. } => summary.paste_failed = true,
                _ => {}
            }
        }
        summary
    }
}

impl PickerActivationGuard {
    /// 标记即将执行可能恢复原前台的选择流程
    fn arm_restore_deactivation(&mut self) {
        self.suppress_restore_deactivation = true;
    }

    /// 清除尚未消费的恢复追踪
    fn clear_restore_deactivation(&mut self) {
        self.suppress_restore_deactivation = false;
    }

    /// 根据选择流程结果校准预期失焦抑制
    ///
    /// 只有剪切板写回成功且没有前台恢复失败时才实际触发前台恢复
    /// 自动粘贴失败后选择器会保持可见并重新激活，需要重新布防以过滤本次自身失焦
    ///
    /// @param may_restore_foreground 该输入是否可能触发原前台恢复
    /// @param events 选择流程产生的应用事件
    fn track_selection_events(&mut self, may_restore_foreground: bool, events: &[UiEvent]) {
        if !may_restore_foreground {
            return;
        }
        let summary = RestoreEventSummary::from_events(events);
        if !summary.clipboard_written || summary.restore_failed {
            self.clear_restore_deactivation();
            return;
        }
        if summary.paste_failed {
            self.arm_restore_deactivation();
        }
    }

    /// 根据挂起恢复的最终结果校准预期失焦抑制
    ///
    /// 恢复失败说明窗口未因系统切换失焦，必须清除抑制以免吞掉下一次真实失焦；
    /// 恢复成功但自动粘贴失败时选择器保持可见并由宿主重新激活，需要重新布防过滤本次自身失焦
    ///
    /// @param events 挂起恢复完成时产生的最终应用事件
    fn track_pending_restore_resolution(&mut self, events: &[UiEvent]) {
        let summary = RestoreEventSummary::from_events(events);
        if !summary.restore_failed && summary.paste_failed {
            self.arm_restore_deactivation();
        } else {
            self.clear_restore_deactivation();
        }
    }

    /// 根据异步投影后端的选择结果校准预期失焦抑制
    ///
    /// 只有待处理流程已结束且没有新的粘贴失败时才清除布防，避免空闲轮询或其他投影事件
    /// 过早吞掉自动粘贴失败后等待自身重新激活的失焦保护
    ///
    /// @param events 本次投影后端产生的界面事件
    /// @param flow_resolved 选择或前台恢复流程是否已在本轮结束
    /// @param has_pending_flow 当前是否仍存在挂起选择或前台恢复
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    fn track_projection_outcome_events(
        &mut self,
        events: &[UiEvent],
        flow_resolved: bool,
        has_pending_flow: bool,
    ) {
        let summary = RestoreEventSummary::from_events(events);
        if summary.restore_failed {
            self.clear_restore_deactivation();
        } else if summary.paste_failed {
            self.arm_restore_deactivation();
        } else if flow_resolved && !has_pending_flow {
            self.clear_restore_deactivation();
        }
    }

    /// 根据窗口激活状态决定是否关闭解锁的 Quick Picker
    ///
    /// @param active 窗口当前是否被系统激活
    /// @param picker_visible Quick Picker 是否为当前唯一可见页面
    /// @param picker_locked Quick Picker 是否已锁定
    /// @return 本次激活变化需要执行的失焦路由
    fn route_activation_change(
        &mut self,
        active: bool,
        picker_visible: bool,
        picker_locked: bool,
    ) -> WindowDeactivationRoute {
        if active {
            self.suppress_restore_deactivation = false;
            return WindowDeactivationRoute::None;
        }
        if self.suppress_restore_deactivation {
            self.suppress_restore_deactivation = false;
            return WindowDeactivationRoute::None;
        }
        if picker_visible && !picker_locked {
            WindowDeactivationRoute::CloseQuickPicker
        } else {
            WindowDeactivationRoute::None
        }
    }

    /// 根据当前常驻壳视图路由窗口激活变化
    ///
    /// @param active 窗口当前是否被系统激活
    /// @param view 常驻壳当前视图快照
    /// @return 本次激活变化需要执行的失焦路由
    fn route_view_activation_change(
        &mut self,
        active: bool,
        view: &ShellView,
    ) -> WindowDeactivationRoute {
        let picker_visible =
            view.quick_picker_visible && !view.library_visible && !view.settings_visible;
        self.route_activation_change(active, picker_visible, view.ui.picker.is_locked())
    }
}

/// 跟踪逻辑可见性与显式唤起输入的纯状态机
///
/// 显式唤起使用独立代次计数，即使逻辑可见性仍为 `true` 也会产生激活动作
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NativeWindowHostState {
    /// 最近一次处理后的逻辑可见状态
    last_visible: Option<bool>,
    /// 收到显式唤起输入的累计代次
    wake_generation: u64,
    /// 已消费到的显式唤起代次
    handled_wake_generation: u64,
}

impl NativeWindowHostState {
    /// 根据窗口创建时的初始可见状态初始化
    ///
    /// @param initial_visible 窗口创建时是否显示
    /// @return 窗口宿主状态机
    fn new(initial_visible: bool) -> Self {
        Self {
            last_visible: Some(initial_visible),
            wake_generation: 0,
            handled_wake_generation: 0,
        }
    }

    /// 记录一次来自全局快捷键或托盘打开命令的显式唤起
    fn record_wake(&mut self) {
        self.wake_generation = self.wake_generation.wrapping_add(1);
    }

    /// 接入原生窗口关闭拦截
    ///
    /// @return 隐藏窗口而不退出常驻循环的宿主动作
    fn record_intercepted_close(&mut self) -> HostWindowAction {
        self.last_visible = Some(false);
        HostWindowAction::Hide
    }

    /// 根据当前逻辑可见状态计算本次轮询应执行的窗口动作
    ///
    /// 显式唤起只要服务层最终显示任一页面就无条件激活窗口
    /// 若唤起被服务层拒绝且所有页面仍隐藏，则不显示隐藏窗口；
    /// 已显示窗口在同一轮轮询中变为隐藏时仍必须执行隐藏，避免遗留可见窗口
    ///
    /// @param visible 当前逻辑可见状态
    /// @return 需要执行的窗口动作
    fn sync(&mut self, visible: bool) -> HostWindowAction {
        let explicit_wake = self.wake_generation != self.handled_wake_generation;
        if explicit_wake {
            self.handled_wake_generation = self.wake_generation;
        }
        let was_visible = self.last_visible == Some(true);
        self.last_visible = Some(visible);
        match (visible, was_visible, explicit_wake) {
            (true, _, true) | (true, false, false) => HostWindowAction::Activate,
            (false, true, _) => HostWindowAction::Hide,
            _ => HostWindowAction::None,
        }
    }
}

/// 构造常驻窗口选项
///
/// 使用浮动工具窗口策略，并在 GPUI 0.3.0 缺少取消最小化 API 时禁用原生最小化按钮
///
/// @param initial_visible 窗口创建时是否显示
/// @param bounds 窗口初始位置与尺寸
/// @return GPUI 窗口选项
fn host_window_options(initial_visible: bool, bounds: gpui::WindowBounds) -> gpui::WindowOptions {
    gpui::WindowOptions {
        show: initial_visible,
        focus: initial_visible,
        kind: gpui::WindowKind::Floating,
        is_minimizable: false,
        window_bounds: Some(bounds),
        ..Default::default()
    }
}

/// 生成系统托盘不可用时的脱敏日志
///
/// 底层托盘错误可能包含系统路径、依赖详情或剪贴板正文，日志只保留稳定错误码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param _error 原始托盘创建错误
/// @return 固定脱敏文案
fn tray_unavailable_log(_error: &impl std::fmt::Display) -> String {
    "system tray unavailable (tray_unavailable)".to_owned()
}

/// 生成原生窗口创建失败时的脱敏日志
///
/// 窗口创建错误来自底层平台依赖，日志只保留稳定错误码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param _error 原始窗口创建错误
/// @return 固定脱敏文案
fn window_open_failed_log(_error: &impl std::fmt::Display) -> String {
    WINDOW_OPEN_FAILED_MESSAGE.to_owned()
}

/// 原生窗口创建失败时对日志和调用方公开的固定脱敏文案
const WINDOW_OPEN_FAILED_MESSAGE: &str = "native window open failed (window_open_failed)";

/// 原生宿主启动阶段向调用方返回的稳定脱敏错误
///
/// 错误只携带固定说明，不包含窗口系统原始错误、文件路径或剪贴板内容
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NativeHostStartupError {
    /// 原生窗口创建失败
    WindowOpenFailed,
    /// 宿主未发送正常报告就结束
    HostExitedWithoutReport,
}

impl NativeHostStartupError {
    /// 返回可用于诊断与匹配的稳定错误码
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    /// @return 不含平台原始详情的稳定错误码
    pub const fn code(&self) -> &'static str {
        match self {
            Self::WindowOpenFailed => "window_open_failed",
            Self::HostExitedWithoutReport => "native_host_exited_without_report",
        }
    }
}

impl std::fmt::Display for NativeHostStartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WindowOpenFailed => formatter.write_str(WINDOW_OPEN_FAILED_MESSAGE),
            Self::HostExitedWithoutReport => formatter
                .write_str("native host exited without report (native_host_exited_without_report)"),
        }
    }
}

impl std::fmt::Debug for NativeHostStartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for NativeHostStartupError {}

/// 原生宿主启动任务向调用方返回的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-24
type NativeHostOutcome = Result<ResidentRuntimeReport, NativeHostStartupError>;

/// 原生宿主启动失败结算
///
/// 作为可注入的启动边界，真实 GPUI 窗口任务和确定性测试都通过这里处理窗口创建结果；
/// 失败时先上报稳定错误再请求应用退出，确保调用方不会永久等待报告
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param window_open_result 窗口创建任务结果，原始错误不会进入日志或返回给调用方
/// @param outcome_sender 向调用方发送报告或启动错误的通道
/// @param quit 请求 GPUI 应用退出的动作
/// @return 窗口创建成功返回 `true`，失败并触发退出返回 `false`
fn settle_native_window_open<W, E: std::fmt::Display>(
    window_open_result: Result<W, E>,
    outcome_sender: &SyncSender<NativeHostOutcome>,
    quit: impl FnOnce(),
) -> bool {
    match window_open_result {
        Ok(_) => true,
        Err(error) => {
            eprintln!("{}", window_open_failed_log(&error));
            let _ = outcome_sender.send(Err(NativeHostStartupError::WindowOpenFailed));
            quit();
            false
        }
    }
}

/// 运行可注入的原生宿主主循环并接收退出结果
///
/// 正常退出与启动失败共用同一结果通道，宿主未发送报告就结束时会返回稳定错误而不是 panic
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param run_application 运行原生应用主循环并在一开始获得结果发送端的回调
/// @return 正常退出时的常驻运行报告或稳定脱敏启动错误
/// @throws NativeHostStartupError 宿主未发送报告就退出时返回
fn run_native_host<RunApplication>(
    run_application: RunApplication,
) -> Result<ResidentRuntimeReport, NativeHostStartupError>
where
    RunApplication: FnOnce(SyncSender<NativeHostOutcome>),
{
    let (outcome_sender, outcome_receiver) = sync_channel(1);
    run_application(outcome_sender);
    match outcome_receiver.recv() {
        Ok(outcome) => outcome,
        Err(_) => Err(NativeHostStartupError::HostExitedWithoutReport),
    }
}

/// 设置按钮的视觉与焦点绑定参数
///
/// 将同一交互按钮的呈现状态收拢为一个值，避免构造器参数持续膨胀
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct SettingsButtonPresentation<'a> {
    /// 当前主题的视觉令牌
    tokens: VisualTokens,
    /// 是否显示键盘焦点环
    focused: bool,
    /// 需要绑定真实焦点的独立句柄
    focus_handle: Option<&'a FocusHandle>,
}

/// 搜索框所属页面
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchField {
    /// 快速选择器搜索框
    Picker,
    /// Library 搜索框
    Library,
}

/// 计算两个时刻之间的毫秒耗时
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param start 起始时刻
/// @param end 结束时刻
/// @return 非负毫秒耗时
fn benchmark_elapsed_ms(start: Instant, end: Instant) -> f64 {
    end.saturating_duration_since(start).as_secs_f64() * 1000.0
}

/// 判断指定时刻是否已到达采样阶段超时
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param started_at 阶段开始时刻
/// @param timeout 允许的最长耗时
/// @param now 当前时刻
/// @return 已到达或超过超时时间时返回 `true`
fn benchmark_timeout_reached(started_at: Option<Instant>, timeout: Duration, now: Instant) -> bool {
    started_at.is_some_and(|started_at| now.saturating_duration_since(started_at) >= timeout)
}

/// 计算已排序样本的指定最近秩分位数
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param sorted_samples 已升序排列的样本
/// @param percentile 百分位，范围 1 到 100
/// @return 指定分位数，样本为空时返回 `None`
fn benchmark_sorted_percentile_ms(sorted_samples: &[f64], percentile: u8) -> Option<f64> {
    if sorted_samples.is_empty() {
        return None;
    }
    let rank = (usize::from(percentile) * sorted_samples.len())
        .div_ceil(100)
        .max(1);
    Some(sorted_samples[rank.min(sorted_samples.len()) - 1])
}

/// 对未排序样本计算指定最近秩分位数
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param samples 待计算的样本
/// @param percentile 百分位，范围 1 到 100
/// @return 指定分位数，样本为空时返回 `None`
fn benchmark_percentile_ms(samples: &mut [f64], percentile: u8) -> Option<f64> {
    samples.sort_by(f64::total_cmp);
    benchmark_sorted_percentile_ms(samples, percentile)
}

/// 原生性能采样滚动帧汇总
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug, PartialEq)]
struct NativeBenchmarkScrollSummary {
    /// 已采集的滚动帧数量
    count: usize,
    /// 中位数耗时
    p50_ms: f64,
    /// 95 分位耗时
    p95_ms: f64,
    /// 最大耗时
    max_ms: f64,
    /// 最小耗时
    min_ms: f64,
}

/// 汇总滚动帧耗时样本
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param samples 原始滚动帧耗时样本
/// @return 滚动帧统计结果，样本为空时返回 `None`
fn benchmark_scroll_summary(samples: &[f64]) -> Option<NativeBenchmarkScrollSummary> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    let p50_ms = benchmark_percentile_ms(&mut sorted, 50)?;
    let p95_ms = benchmark_percentile_ms(&mut sorted, 95)?;
    Some(NativeBenchmarkScrollSummary {
        count: sorted.len(),
        p50_ms,
        p95_ms,
        max_ms: *sorted.last()?,
        min_ms: *sorted.first()?,
    })
}

/// 首帧呈现回调记录的真实窗口指标
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug, PartialEq)]
struct NativeBenchmarkFirstFrame {
    /// 热键派发到首帧 render 进入的耗时
    render_ms: f64,
    /// 热键派发到下一帧回调确认呈现的耗时
    presented_ms: f64,
    /// 回调时窗口是否处于系统激活状态
    window_active: bool,
    /// 回调时窗口宽度
    window_width_px: f32,
    /// 回调时窗口高度
    window_height_px: f32,
}

/// 单个滚动帧呈现后的下一步动作
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeBenchmarkScrollProgress {
    /// 立即派发指定序号的下一步滚动
    DispatchNext(usize),
    /// 全部滚动步骤已经呈现
    Complete,
}

/// 原生性能采样状态机阶段
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeBenchmarkPhase {
    /// 等待窗口创建后的启动延迟
    WaitingStartup,
    /// 等待首帧 render 进入
    WaitingFirstFrameRender,
    /// 等待下一帧回调确认首帧呈现
    WaitingFirstFramePresented,
    /// 等待搜索结果进入当前页
    WaitingSearchReady,
    /// 搜索结果已就绪，等待 render 派发首步滚动
    ReadyToStartScroll,
    /// 等待当前滚动帧呈现
    WaitingScrollFrame {
        /// 当前等待呈现的滚动步序号
        step: usize,
    },
    /// 上一滚动帧已呈现，等待立即派发下一步
    WaitingScrollDispatch {
        /// 下一步滚动序号
        step: usize,
    },
    /// 全部滚动帧已呈现，等待关闭选择器
    ScrollComplete,
    /// 等待窗口失活与隐藏生效
    WaitingWindowHidden,
    /// 等待外部进程完成空闲资源采样
    WaitingIdle,
    /// 全部采样与退出流程已完成
    Completed,
    /// 采样失败并记录稳定错误码
    Failed(&'static str),
}

/// 原生性能采样状态机
///
/// 仅维护时间、阶段和统计样本，不依赖 GPUI 窗口即可进行确定性单元测试
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Debug)]
struct NativeBenchmarkState {
    /// 当前采样配置
    config: NativeBenchmarkConfig,
    /// 当前状态机阶段
    phase: NativeBenchmarkPhase,
    /// 视图与窗口创建时刻
    created_at: Instant,
    /// 热键输入派发时刻
    hotkey_dispatched_at: Option<Instant>,
    /// 热键派发到首帧 render 进入的耗时
    first_frame_render_ms: Option<f64>,
    /// 首帧呈现确认时刻
    first_frame_presented_at: Option<Instant>,
    /// 首帧呈现回调时的窗口状态与耗时
    first_frame: Option<NativeBenchmarkFirstFrame>,
    /// 首步滚动前的焦点结果索引
    scroll_focus_before: Option<usize>,
    /// 当前滚动步派发时刻
    scroll_dispatch_at: Option<Instant>,
    /// 每个滚动步从派发到呈现回调确认的耗时
    scroll_frames: Vec<f64>,
    /// 关闭选择器的 Escape 派发时刻
    escape_dispatched_at: Option<Instant>,
    /// 窗口隐藏确认并进入空闲阶段的时刻
    idle_started_at: Option<Instant>,
}

impl NativeBenchmarkState {
    /// 创建等待启动延迟的采样状态机
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param config 采样配置
    /// @param now 窗口创建时刻
    /// @return 新的采样状态机
    fn new(config: NativeBenchmarkConfig, now: Instant) -> Self {
        Self {
            config,
            phase: NativeBenchmarkPhase::WaitingStartup,
            created_at: now,
            hotkey_dispatched_at: None,
            first_frame_render_ms: None,
            first_frame_presented_at: None,
            first_frame: None,
            scroll_focus_before: None,
            scroll_dispatch_at: None,
            scroll_frames: Vec::with_capacity(config.scroll_steps),
            escape_dispatched_at: None,
            idle_started_at: None,
        }
    }

    /// 判断是否已到注入热键输入的启动延迟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 当前时刻
    /// @return 启动延迟已经到达时返回 `true`
    fn hotkey_due(&self, now: Instant) -> bool {
        self.phase == NativeBenchmarkPhase::WaitingStartup
            && now.saturating_duration_since(self.created_at)
                >= Duration::from_millis(self.config.startup_delay_ms)
    }

    /// 记录热键输入已经派发并进入首帧等待阶段
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 热键输入接收并派发的时刻
    /// @return 成功转换阶段时返回 `true`
    fn mark_hotkey_dispatched(&mut self, now: Instant) -> bool {
        if !self.hotkey_due(now) {
            return false;
        }
        self.hotkey_dispatched_at = Some(now);
        self.phase = NativeBenchmarkPhase::WaitingFirstFrameRender;
        true
    }

    /// 记录首帧 render 进入并进入呈现确认阶段
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 首帧 render 进入时刻
    /// @return 热键派发到 render 进入的毫秒耗时，非等待阶段返回 `None`
    fn record_first_frame_render(&mut self, now: Instant) -> Option<f64> {
        if self.phase != NativeBenchmarkPhase::WaitingFirstFrameRender {
            return None;
        }
        let hotkey_dispatched_at = self.hotkey_dispatched_at?;
        let render_ms = benchmark_elapsed_ms(hotkey_dispatched_at, now);
        self.first_frame_render_ms = Some(render_ms);
        self.phase = NativeBenchmarkPhase::WaitingFirstFramePresented;
        Some(render_ms)
    }

    /// 记录下一帧回调确认首帧已经呈现
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 下一帧回调执行时刻
    /// @param window_active 回调时窗口是否处于系统激活状态
    /// @param window_width_px 回调时窗口宽度
    /// @param window_height_px 回调时窗口高度
    /// @return 首帧指标，非等待呈现阶段返回 `None`
    fn record_first_frame_presented(
        &mut self,
        now: Instant,
        window_active: bool,
        window_width_px: f32,
        window_height_px: f32,
    ) -> Option<NativeBenchmarkFirstFrame> {
        if self.phase != NativeBenchmarkPhase::WaitingFirstFramePresented {
            return None;
        }
        let hotkey_dispatched_at = self.hotkey_dispatched_at?;
        let render_ms = self.first_frame_render_ms?;
        let presented_ms = benchmark_elapsed_ms(hotkey_dispatched_at, now);
        let metrics = NativeBenchmarkFirstFrame {
            render_ms,
            presented_ms,
            window_active,
            window_width_px,
            window_height_px,
        };
        self.first_frame_presented_at = Some(now);
        self.first_frame = Some(metrics);
        self.phase = NativeBenchmarkPhase::WaitingSearchReady;
        Some(metrics)
    }

    /// 标记搜索结果已经进入当前页
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 状态从等待搜索转换为可开始滚动时返回 `true`
    fn mark_search_ready(&mut self) -> bool {
        if self.phase != NativeBenchmarkPhase::WaitingSearchReady {
            return false;
        }
        self.phase = NativeBenchmarkPhase::ReadyToStartScroll;
        true
    }

    /// 判断是否可以开始派发首步滚动
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 搜索结果已就绪且尚未派发滚动时返回 `true`
    fn ready_to_start_scroll(&self) -> bool {
        self.phase == NativeBenchmarkPhase::ReadyToStartScroll
    }

    /// 记录首步滚动已经派发
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 首步 ArrowDown 派发时刻
    /// @param focus_before 派发前的当前结果焦点索引
    /// @return 成功进入滚动等待阶段时返回 `true`
    fn begin_scroll(&mut self, now: Instant, focus_before: Option<usize>) -> bool {
        if self.phase != NativeBenchmarkPhase::ReadyToStartScroll {
            return false;
        }
        self.scroll_focus_before = focus_before;
        self.scroll_dispatch_at = Some(now);
        self.phase = NativeBenchmarkPhase::WaitingScrollFrame { step: 0 };
        true
    }

    /// 记录当前滚动帧已在下一帧回调确认呈现
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 下一帧回调执行时刻
    /// @return 下一步滚动动作，非滚动等待阶段返回 `None`
    fn complete_scroll_frame(&mut self, now: Instant) -> Option<NativeBenchmarkScrollProgress> {
        let NativeBenchmarkPhase::WaitingScrollFrame { step } = self.phase else {
            return None;
        };
        let dispatch_at = self.scroll_dispatch_at?;
        self.scroll_frames
            .push(benchmark_elapsed_ms(dispatch_at, now));
        let next_step = step + 1;
        if next_step < self.config.scroll_steps {
            self.phase = NativeBenchmarkPhase::WaitingScrollDispatch { step: next_step };
            Some(NativeBenchmarkScrollProgress::DispatchNext(next_step))
        } else {
            self.phase = NativeBenchmarkPhase::ScrollComplete;
            Some(NativeBenchmarkScrollProgress::Complete)
        }
    }

    /// 记录下一步滚动已经立即派发
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 下一步 ArrowDown 派发时刻
    /// @return 成功恢复滚动等待阶段时返回 `true`
    fn mark_scroll_dispatched(&mut self, now: Instant) -> bool {
        let NativeBenchmarkPhase::WaitingScrollDispatch { step } = self.phase else {
            return false;
        };
        self.scroll_dispatch_at = Some(now);
        self.phase = NativeBenchmarkPhase::WaitingScrollFrame { step };
        true
    }

    /// 记录关闭 Quick Picker 的 Escape 已经派发
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now Escape 派发时刻
    /// @return 成功进入窗口隐藏等待阶段时返回 `true`
    fn mark_escape_dispatched(&mut self, now: Instant) -> bool {
        if self.phase != NativeBenchmarkPhase::ScrollComplete {
            return false;
        }
        self.escape_dispatched_at = Some(now);
        self.phase = NativeBenchmarkPhase::WaitingWindowHidden;
        true
    }

    /// 记录窗口隐藏与失活已经生效并进入空闲阶段
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 窗口隐藏确认时刻
    /// @return 成功进入空闲阶段时返回 `true`
    fn confirm_window_hidden(&mut self, now: Instant) -> bool {
        if self.phase != NativeBenchmarkPhase::WaitingWindowHidden {
            return false;
        }
        self.idle_started_at = Some(now);
        self.phase = NativeBenchmarkPhase::WaitingIdle;
        true
    }

    /// 判断空闲等待时间是否已经结束
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 当前时刻
    /// @return 空闲阶段已满足配置等待时长时返回 `true`
    fn idle_completed(&self, now: Instant) -> bool {
        self.phase == NativeBenchmarkPhase::WaitingIdle
            && self.idle_started_at.is_some_and(|started_at| {
                now.saturating_duration_since(started_at)
                    >= Duration::from_millis(self.config.idle_ms)
            })
    }

    /// 将正常完成的空闲阶段标记为完成
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 状态从空闲等待转换为完成时返回 `true`
    fn complete(&mut self) -> bool {
        if self.phase != NativeBenchmarkPhase::WaitingIdle {
            return false;
        }
        self.phase = NativeBenchmarkPhase::Completed;
        true
    }

    /// 将尚未结束的采样状态标记为失败
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param code 稳定错误码
    /// @return 首次进入失败状态时返回 `true`
    fn fail(&mut self, code: &'static str) -> bool {
        if matches!(
            self.phase,
            NativeBenchmarkPhase::Completed | NativeBenchmarkPhase::Failed(_)
        ) {
            return false;
        }
        self.phase = NativeBenchmarkPhase::Failed(code);
        true
    }

    /// 检查当前阶段是否已经超时
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 当前时刻
    /// @return 超时时返回稳定错误码，否则返回 `None`
    fn timeout_code(&self, now: Instant) -> Option<&'static str> {
        match self.phase {
            NativeBenchmarkPhase::WaitingFirstFrameRender
                if benchmark_timeout_reached(
                    self.hotkey_dispatched_at,
                    NATIVE_BENCHMARK_FIRST_FRAME_TIMEOUT,
                    now,
                ) =>
            {
                Some("first_frame_render_timeout")
            }
            NativeBenchmarkPhase::WaitingFirstFramePresented
                if benchmark_timeout_reached(
                    self.hotkey_dispatched_at,
                    NATIVE_BENCHMARK_FIRST_FRAME_TIMEOUT,
                    now,
                ) =>
            {
                Some("first_frame_present_timeout")
            }
            NativeBenchmarkPhase::WaitingSearchReady | NativeBenchmarkPhase::ReadyToStartScroll
                if benchmark_timeout_reached(
                    self.first_frame_presented_at,
                    NATIVE_BENCHMARK_SEARCH_READY_TIMEOUT,
                    now,
                ) =>
            {
                Some("search_ready_timeout")
            }
            NativeBenchmarkPhase::WaitingScrollFrame { .. }
            | NativeBenchmarkPhase::WaitingScrollDispatch { .. }
                if benchmark_timeout_reached(
                    self.scroll_dispatch_at,
                    NATIVE_BENCHMARK_SCROLL_FRAME_TIMEOUT,
                    now,
                ) =>
            {
                Some("scroll_frame_timeout")
            }
            NativeBenchmarkPhase::WaitingWindowHidden
                if benchmark_timeout_reached(
                    self.escape_dispatched_at,
                    NATIVE_BENCHMARK_WINDOW_HIDE_TIMEOUT,
                    now,
                ) =>
            {
                Some("window_hidden_timeout")
            }
            _ => None,
        }
    }

    /// 返回首步滚动前的结果焦点索引
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 首步滚动前的结果焦点索引
    fn scroll_focus_before(&self) -> Option<usize> {
        self.scroll_focus_before
    }

    /// 汇总已经采集的滚动帧耗时
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 滚动帧汇总，尚无样本时返回 `None`
    fn scroll_summary(&self) -> Option<NativeBenchmarkScrollSummary> {
        benchmark_scroll_summary(&self.scroll_frames)
    }

    /// 判断是否需要宿主动作后读取窗口激活状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 正在等待窗口隐藏确认时返回 `true`
    fn needs_window_active_check(&self) -> bool {
        self.phase == NativeBenchmarkPhase::WaitingWindowHidden
    }
}

/// 立即刷新原生性能采样的标准输出
///
/// @author LumaClip Contributors
/// @since 2026-12-29
fn flush_native_benchmark_stdout() {
    let _ = std::io::stdout().flush();
}

/// 输出首帧渲染、呈现与真实窗口指标
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param metrics 首帧呈现回调记录的真实窗口指标
fn emit_native_benchmark_first_frame(metrics: &NativeBenchmarkFirstFrame) {
    println!(
        "benchmark.native.first_frame_render_ms={:.3}",
        metrics.render_ms
    );
    println!(
        "benchmark.native.first_frame_presented_ms={:.3}",
        metrics.presented_ms
    );
    println!("benchmark.native.window_active={}", metrics.window_active);
    println!(
        "benchmark.native.window_width_px={:.3}",
        metrics.window_width_px
    );
    println!(
        "benchmark.native.window_height_px={:.3}",
        metrics.window_height_px
    );
    flush_native_benchmark_stdout();
}

/// 输出滚动帧数量与分位数统计
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param summary 滚动帧汇总
fn emit_native_benchmark_scroll_summary(summary: &NativeBenchmarkScrollSummary) {
    println!("benchmark.native.scroll_frames_count={}", summary.count);
    println!(
        "benchmark.native.scroll_frames_p50_ms={:.3}",
        summary.p50_ms
    );
    println!(
        "benchmark.native.scroll_frames_p95_ms={:.3}",
        summary.p95_ms
    );
    println!(
        "benchmark.native.scroll_frames_max_ms={:.3}",
        summary.max_ms
    );
    println!(
        "benchmark.native.scroll_frames_min_ms={:.3}",
        summary.min_ms
    );
    flush_native_benchmark_stdout();
}

/// 输出窗口已隐藏与空闲采样就绪标记
///
/// @author LumaClip Contributors
/// @since 2026-12-29
fn emit_native_benchmark_idle_ready() {
    println!("benchmark.native.idle_window_hidden=true");
    println!("benchmark.native.idle_ready=1");
    flush_native_benchmark_stdout();
}

/// 输出稳定失败状态与错误码
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param code 稳定错误码
fn emit_native_benchmark_failure(code: &'static str) {
    println!("benchmark.native.status=failed");
    println!("benchmark.native.error_code={code}");
    flush_native_benchmark_stdout();
}

/// 输出采样正常完成状态
///
/// @author LumaClip Contributors
/// @since 2026-12-29
fn emit_native_benchmark_completed() {
    println!("benchmark.native.status=completed");
    flush_native_benchmark_stdout();
}

/// 提取 Quick Picker 当前结果焦点索引
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param view 当前常驻壳视图
/// @return 焦点位于结果条目时返回其索引，否则返回 `None`
fn picker_result_focus_index(view: &ShellView) -> Option<usize> {
    if !view.quick_picker_visible || view.library_visible || view.settings_visible {
        return None;
    }
    match view.ui.focus() {
        FocusTarget::Result(index) => Some(index),
        _ => None,
    }
}

/// 判断滚动后焦点索引是否确实前进
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param before 首步滚动前的焦点索引
/// @param after 全部滚动后的焦点索引
/// @return 焦点进入结果列表或索引增大时返回 `true`
fn scroll_focus_advanced(before: Option<usize>, after: Option<usize>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => after > before,
        (None, Some(_)) => true,
        _ => false,
    }
}

/// 负责把业务事件循环接到真实 GPUI 应用线程的根实体
///
/// @author LumaClip Contributors
/// @since 2026-12-23
struct NativeResidentView {
    runtime: ResidentRuntime,
    root: ResidentRoot,
    focus_handles: FocusHandles,
    focus_sync: FocusSyncState,
    /// 快速选择器虚拟列表的滚动句柄
    quick_picker_scroll: UniformListScrollHandle,
    /// Library 虚拟列表的滚动句柄
    library_scroll: UniformListScrollHandle,
    /// 键盘焦点变化后的列表滚动同步状态
    list_scroll_sync: ListScrollSyncState,
    window_state: NativeWindowHostState,
    window_activation_subscription: Option<Subscription>,
    /// 窗口外观观察订阅，随视图存活期间持续接收系统明暗切换回调
    window_appearance_subscription: Option<Subscription>,
    activation_guard: PickerActivationGuard,
    picker_search_input: SearchInputState,
    library_search_input: SearchInputState,
    search_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// 当前常驻窗口句柄，用于把初始隐藏的窗口重新显示并聚焦
    window_handle: AnyWindowHandle,
    processed_events: usize,
    /// 最近一次构建渲染快照时观察到的缩略图缓存版本
    thumbnail_revision: u64,
    /// 最近一次构建渲染快照时观察到的投影版本
    projection_revision: u64,
    report_sender: Option<SyncSender<NativeHostOutcome>>,
    /// 原生性能采样状态，生产模式下为 `None`
    benchmark: Option<NativeBenchmarkState>,
    /// Release 链接操作后的瞬态提示文案（复制成功或打开失败）
    release_link_feedback: Option<StringKey>,
    #[cfg(feature = "native-tray")]
    tray: Option<NativeTray>,
}

/// 单次原生事件轮询的结果
///
/// 事件泵需要同时判断进程是否继续运行、窗口宿主动作以及快照是否需要重绘
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PollOutcome {
    /// 常驻进程是否继续运行
    running: bool,
    /// 本次轮询需要执行的窗口动作
    window_action: HostWindowAction,
    /// 根视图快照是否发生变化
    changed: bool,
    /// benchmark 是否需要在宿主动作后读取真实窗口激活状态
    benchmark_window_active_check: bool,
}

impl NativeResidentView {
    /// 创建接入常驻事件循环的原生根视图实体
    ///
    /// @param runtime 已组装的常驻事件循环
    /// @param report_sender 向宿主入口回传退出报告或启动错误的通道
    /// @param window_handle 当前原生窗口句柄
    /// @param benchmark 可选的性能采样配置
    /// @param cx 视图上下文
    /// @return 原生根视图实体
    fn new(
        mut runtime: ResidentRuntime,
        report_sender: SyncSender<NativeHostOutcome>,
        window_handle: AnyWindowHandle,
        benchmark: Option<NativeBenchmarkConfig>,
        cx: &mut Context<Self>,
    ) -> Self {
        let preview_representations = runtime.library_preview_representations();
        let root = ResidentRoot::from_view_with_thumbnails_and_preview(
            runtime.view(),
            runtime.thumbnail_artifacts(),
            preview_representations,
        );
        let thumbnail_revision = runtime.thumbnail_revision();
        let projection_revision = runtime.projection_revision();
        let initial_visible = {
            let view = runtime.view();
            view.quick_picker_visible || view.library_visible || view.settings_visible
        };
        #[cfg(feature = "native-tray")]
        let tray = match NativeTray::new(runtime.view().ui.locale) {
            Ok(tray) => Some(tray),
            Err(error) => {
                eprintln!("{}", tray_unavailable_log(&error));
                None
            }
        };
        let picker_search_input =
            SearchInputState::new(runtime.view().ui.picker.search_text.clone());
        let library_search_input =
            SearchInputState::new(runtime.view().library.search_text.clone());
        let mut view = Self {
            runtime,
            root,
            focus_handles: FocusHandles::new(cx),
            focus_sync: FocusSyncState::default(),
            quick_picker_scroll: UniformListScrollHandle::new(),
            library_scroll: UniformListScrollHandle::new(),
            list_scroll_sync: ListScrollSyncState::default(),
            window_state: NativeWindowHostState::new(initial_visible),
            window_activation_subscription: None,
            window_appearance_subscription: None,
            activation_guard: PickerActivationGuard::default(),
            picker_search_input,
            library_search_input,
            search_bounds: Rc::new(Cell::new(None)),
            window_handle,
            processed_events: 0,
            thumbnail_revision,
            projection_revision,
            report_sender: Some(report_sender),
            benchmark: benchmark.map(|config| NativeBenchmarkState::new(config, Instant::now())),
            release_link_feedback: None,
            #[cfg(feature = "native-tray")]
            tray,
        };
        view.start_event_pump(cx);
        view
    }

    /// 按当前壳状态、缩略图和预览表示构建新的根视图
    ///
    /// @return 与当前常驻壳状态一致的根视图快照
    fn build_root(&mut self) -> ResidentRoot {
        let preview_representations = self.runtime.library_preview_representations();
        ResidentRoot::from_view_with_thumbnails_and_preview(
            self.runtime.view(),
            self.runtime.thumbnail_artifacts(),
            preview_representations,
        )
    }

    /// 重建当前渲染快照
    fn rebuild_root(&mut self) {
        let thumbnail_revision = self.runtime.thumbnail_revision();
        let projection_revision = self.runtime.projection_revision();
        self.root = self.build_root();
        self.thumbnail_revision = thumbnail_revision;
        self.projection_revision = projection_revision;
    }

    /// 安装真实 GPUI 窗口激活观察器
    ///
    /// 观察回调与窗口真实激活状态绑定，用于在用户切走窗口时关闭未锁定的 Quick Picker
    ///
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn install_window_activation_observer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_activation_subscription =
            Some(cx.observe_window_activation(window, Self::on_window_activation));
    }

    /// 安装真实 GPUI 窗口外观观察器
    ///
    /// 订阅保存在视图字段中，视图存活期间持续接收系统明暗切换；
    /// GPUI 调用回调前已更新 `Window::appearance` 缓存，回调只读取缓存并请求重绘
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn install_window_appearance_observer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_appearance_subscription =
            Some(cx.observe_window_appearance(window, Self::on_window_appearance));
    }

    /// 响应 GPUI 窗口外观变化回调
    ///
    /// 回调由 GPUI 在释放应用借用后于前台执行，不持有原生窗口锁，也不在回调内同步操作窗口；
    /// 可见主题变化时重建根快照并请求下一帧重绘
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn on_window_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_window_appearance(window.appearance()) {
            cx.notify();
        }
    }

    /// 将当前窗口外观同步到常驻运行时并在主题令牌变化时重建根快照
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    /// @param appearance 当前窗口外观
    /// @return 可见主题令牌发生变化时返回 `true`
    fn sync_window_appearance(&mut self, appearance: WindowAppearance) -> bool {
        if !apply_window_appearance(&mut self.runtime, appearance) {
            return false;
        }
        self.rebuild_root();
        true
    }

    /// 响应 GPUI 窗口激活或失活回调
    ///
    /// 仅在窗口真正失去激活且 Quick Picker 未锁定时走失焦关闭路径；自动粘贴失败后的
    /// 自身恢复与程序化关闭不会误触发关闭
    ///
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn on_window_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = window.is_window_active();
        if self
            .activation_guard
            .route_view_activation_change(active, self.runtime.view())
            != WindowDeactivationRoute::CloseQuickPicker
        {
            return;
        }

        let pending_flow_before_dispatch =
            self.runtime.has_pending_foreground_restore() || self.runtime.has_pending_selection();
        let events = self
            .runtime
            .dispatch(ResidentEvent::Input(ShellInput::WindowDeactivated));
        if self.runtime.is_projection_driven() {
            let pending_flow_after_dispatch = self.runtime.has_pending_foreground_restore()
                || self.runtime.has_pending_selection();
            let flow_resolved = pending_flow_before_dispatch && !pending_flow_after_dispatch;
            self.track_runtime_outcome_events(&events, flow_resolved);
        }
        self.processed_events += 1;
        self.rebuild_root();
        self.focus_sync.reset();
        self.list_scroll_sync.reset();
        self.finish_all_search_keyboard_editing();
        cx.notify();
    }

    /// 将 GPUI 键盘事件映射到常驻壳输入，并刷新窗口快照
    ///
    /// @param event GPUI 产生的键盘按下事件
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_search_inputs();
        let search_focused = self.search_is_focused();
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let composition_active = search_focused && self.active_search_has_composition(window);
        if search_composition_owns_key(composition_active, modifiers) {
            // 组合输入期间不停止事件传播，让平台输入法处理提交、取消、候选导航和删除
            return;
        }
        let allows_local_edit =
            search_focused && !modifiers.control && !modifiers.alt && !modifiers.platform;
        if allows_local_edit {
            if let Some(command) = search_key_command(key) {
                self.apply_search_key_command(command, window, cx);
                cx.stop_propagation();
                return;
            }
            if event
                .keystroke
                .key_char
                .as_deref()
                .is_some_and(|value| value.chars().all(|character| !character.is_control()))
            {
                // 可打印字符留给 GPUI 与系统输入法，避免这里重复插入
                return;
            }
        }
        let paste_ignored_draft = {
            let view = self.runtime.view();
            (view.settings_visible
                && view.ui.ignored_source_app_input_active
                && key.eq_ignore_ascii_case("v")
                && (modifiers.platform || modifiers.control)
                && !modifiers.alt
                && !modifiers.shift)
                .then(|| view.ui.ignored_source_app_draft.clone())
        };
        if let Some(draft) = paste_ignored_draft {
            if let Some(pasted) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let next = append_pasted_source_app_text(&draft, &pasted);
                self.dispatch_input(ShellInput::TextInput(next));
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        let Some(input) = self.shell_input_for_key(event) else {
            return;
        };
        if search_focused {
            self.finish_active_search_keyboard_editing(window);
        }
        self.dispatch_input(input);
        if search_focused {
            self.finish_active_search_keyboard_editing(window);
        }
        cx.notify();
        cx.stop_propagation();
    }

    /// 将 GPUI 按键转换为应用层输入
    ///
    /// @param event GPUI 产生的键盘按下事件
    /// @return 可由常驻壳处理的输入，没有匹配时返回 `None`
    fn shell_input_for_key(&self, event: &KeyDownEvent) -> Option<ShellInput> {
        shell_input_for_key_for_view(self.runtime.view(), event)
    }

    /// 判断当前逻辑焦点是否位于搜索框
    ///
    /// @return 设置页未显示且搜索框拥有焦点时返回 `true`
    fn search_is_focused(&self) -> bool {
        let view = self.runtime.view();
        !view.settings_visible
            && matches!(view.ui.focus(), FocusTarget::Search)
            && (view.quick_picker_visible || view.library_visible)
    }

    /// 解析当前真实持有 GPUI 焦点的搜索框
    ///
    /// @param window 当前 GPUI 窗口
    /// @return 当前聚焦的搜索框所属页面
    fn active_search_field(&self, window: &Window) -> Option<SearchField> {
        let view = self.runtime.view();
        if view.settings_visible {
            return None;
        }
        if view.library_visible && self.focus_handles.library_search.is_focused(window) {
            return Some(SearchField::Library);
        }
        if view.quick_picker_visible && self.focus_handles.picker_search.is_focused(window) {
            return Some(SearchField::Picker);
        }
        None
    }

    /// 返回指定搜索框对应的 GPUI 焦点句柄
    ///
    /// @param field 搜索框所属页面
    /// @return 对应的焦点句柄
    fn search_focus_handle(&self, field: SearchField) -> &FocusHandle {
        match field {
            SearchField::Picker => &self.focus_handles.picker_search,
            SearchField::Library => &self.focus_handles.library_search,
        }
    }

    /// 返回指定搜索框的编辑状态
    ///
    /// @param field 搜索框所属页面
    /// @return 搜索框编辑状态
    fn search_input(&self, field: SearchField) -> &SearchInputState {
        match field {
            SearchField::Picker => &self.picker_search_input,
            SearchField::Library => &self.library_search_input,
        }
    }

    /// 返回指定搜索框的可变编辑状态
    ///
    /// @param field 搜索框所属页面
    /// @return 搜索框编辑状态的可变引用
    fn search_input_mut(&mut self, field: SearchField) -> &mut SearchInputState {
        match field {
            SearchField::Picker => &mut self.picker_search_input,
            SearchField::Library => &mut self.library_search_input,
        }
    }

    /// 判断当前真实聚焦的搜索框是否正在组合输入
    ///
    /// @param window 当前 GPUI 窗口
    /// @return 存在未提交 IME 组合文本时返回 `true`
    fn active_search_has_composition(&self, window: &Window) -> bool {
        self.active_search_field(window)
            .and_then(|field| self.search_input(field).marked_range_utf16())
            .is_some()
    }

    /// 将搜索框编辑状态与常驻壳当前搜索文本对齐
    ///
    /// 内容一致时保留光标、选区和组合范围；外部清空或切换页面后重建状态
    fn sync_search_inputs(&mut self) {
        let picker_text = self.runtime.view().ui.picker.search_text.clone();
        if self.picker_search_input.content() != picker_text {
            self.picker_search_input = SearchInputState::new(picker_text);
        }
        let library_text = self.runtime.view().library.search_text.clone();
        if self.library_search_input.content() != library_text {
            self.library_search_input = SearchInputState::new(library_text);
        }
    }

    /// 在键盘焦点切换到新的历史条目时请求列表滚动到可见位置
    ///
    /// 只在可见页面的结果索引或页面发生变化时触发，避免重复抢占用户手动滚动后的位置
    fn sync_result_scroll(&mut self) {
        let target = focused_result_scroll_target(self.runtime.view());
        if let Some(target) = self.list_scroll_sync.next(target) {
            apply_result_scroll(&self.quick_picker_scroll, &self.library_scroll, target);
        }
    }

    /// 应用一次搜索框本地按键编辑
    ///
    /// @param command 搜索框编辑命令
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn apply_search_key_command(
        &mut self,
        command: SearchKeyCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.active_search_field(window) else {
            return;
        };
        let focus_handle = self.search_focus_handle(field).clone();
        let content_changed = {
            let input = self.search_input_mut(field);
            match command {
                SearchKeyCommand::MoveLeft => {
                    input.move_cursor_left();
                    false
                }
                SearchKeyCommand::MoveRight => {
                    input.move_cursor_right();
                    false
                }
                SearchKeyCommand::Backspace => input.delete_backward(),
                SearchKeyCommand::Delete => input.delete_forward(),
            }
        };
        if content_changed {
            let text = self.search_input(field).content().to_owned();
            self.dispatch_input(ShellInput::TextInput(text));
            window.notify_text_input_changed(&focus_handle);
        }
        window.notify_text_selection_changed(&focus_handle);
        cx.notify();
    }

    /// 清除当前搜索框尚未提交的键盘组合状态
    ///
    /// @param window 当前 GPUI 窗口
    fn finish_active_search_keyboard_editing(&mut self, window: &mut Window) {
        let Some(field) = self.active_search_field(window) else {
            return;
        };
        self.finish_search_keyboard_editing_for_field(field, window);
    }

    /// 清除指定搜索框尚未提交的键盘组合状态
    ///
    /// @param field 搜索框所属页面
    /// @param window 当前 GPUI 窗口
    fn finish_search_keyboard_editing_for_field(
        &mut self,
        field: SearchField,
        window: &mut Window,
    ) {
        let focus_handle = self.search_focus_handle(field).clone();
        if self.search_input_mut(field).finish_keyboard_editing() {
            window.notify_text_input_changed(&focus_handle);
        }
    }

    /// 在焦点离开搜索框前清理对应搜索框的组合标记
    ///
    /// @param slot 即将离开的焦点槽位
    /// @param window 当前 GPUI 窗口
    fn finish_search_keyboard_editing_for_slot(&mut self, slot: FocusSlot, window: &mut Window) {
        match slot {
            FocusSlot::PickerSearch => {
                self.finish_search_keyboard_editing_for_field(SearchField::Picker, window);
            }
            FocusSlot::LibrarySearch => {
                self.finish_search_keyboard_editing_for_field(SearchField::Library, window);
            }
            _ => {}
        }
    }

    /// 清理两个搜索框的键盘组合状态，供窗口隐藏或关闭前使用
    fn finish_all_search_keyboard_editing(&mut self) {
        self.picker_search_input.finish_keyboard_editing();
        self.library_search_input.finish_keyboard_editing();
    }

    /// 替换指定搜索框的文本范围并同步壳状态
    ///
    /// @param field 搜索框所属页面
    /// @param range_utf16 协议提供的 UTF-16 替换范围
    /// @param text 替换文本
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn replace_search_text(
        &mut self,
        field: SearchField,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = self.search_focus_handle(field).clone();
        let (previous, next) = {
            let input = self.search_input_mut(field);
            let previous = input.content().to_owned();
            input.replace_text_in_range(range_utf16, text);
            (previous, input.content().to_owned())
        };
        if previous != next {
            self.dispatch_input(ShellInput::TextInput(next));
        }
        window.notify_text_input_changed(&focus_handle);
        window.notify_text_selection_changed(&focus_handle);
        cx.notify();
    }

    /// 替换并标记指定搜索框的 IME 组合文本范围
    ///
    /// @param field 搜索框所属页面
    /// @param range_utf16 协议提供的 UTF-16 替换范围
    /// @param new_text 新的组合文本
    /// @param new_selected_range 相对新组合文本的 UTF-16 选区
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn replace_and_mark_search_text(
        &mut self,
        field: SearchField,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = self.search_focus_handle(field).clone();
        let (previous, next) = {
            let input = self.search_input_mut(field);
            let previous = input.content().to_owned();
            input.replace_and_mark_text_in_range(range_utf16, new_text, new_selected_range);
            (previous, input.content().to_owned())
        };
        if previous != next {
            self.dispatch_input(ShellInput::TextInput(next));
        }
        window.notify_text_input_changed(&focus_handle);
        window.notify_text_selection_changed(&focus_handle);
        cx.notify();
    }

    /// 构造覆盖搜索框的输入处理层
    ///
    /// 在绘制阶段记录元素边界并向 GPUI 注册输入处理器，使系统输入法可以访问搜索状态
    ///
    /// @param focus_handle 搜索框焦点句柄
    /// @param cx 当前视图上下文
    /// @return 绝对定位并覆盖搜索框的输入处理层
    fn search_input_overlay(
        &self,
        focus_handle: &FocusHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let focus_handle = focus_handle.clone();
        let bounds = self.search_bounds.clone();
        canvas(
            move |element_bounds, _window, _cx| {
                bounds.set(Some(element_bounds));
            },
            move |element_bounds, (), window, cx| {
                window.handle_input(
                    &focus_handle,
                    ElementInputHandler::new(element_bounds, entity.clone()),
                    cx,
                );
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    /// 将输入事件投递到常驻事件循环并重建渲染快照
    ///
    /// @param input 待处理的壳输入
    fn dispatch_input(&mut self, input: ShellInput) {
        let may_restore_foreground = input_may_restore_foreground(self.runtime.view(), &input);
        let pending_restore_before_dispatch = self.runtime.has_pending_foreground_restore();
        let pending_flow_before_dispatch =
            pending_restore_before_dispatch || self.runtime.has_pending_selection();
        if may_restore_foreground {
            self.activation_guard.arm_restore_deactivation();
        }
        let events = self.runtime.dispatch(ResidentEvent::Input(input));
        if self.runtime.is_projection_driven() {
            let pending_flow_after_dispatch = self.runtime.has_pending_foreground_restore()
                || self.runtime.has_pending_selection();
            let flow_resolved = (pending_flow_before_dispatch || may_restore_foreground)
                && !pending_flow_after_dispatch;
            self.track_runtime_outcome_events(&events, flow_resolved);
        } else {
            self.activation_guard
                .track_selection_events(may_restore_foreground, &events);
            if pending_restore_before_dispatch && !self.runtime.has_pending_foreground_restore() {
                // 输入取消挂起恢复且未开启新恢复时清除遗留的失焦抑制
                self.activation_guard.clear_restore_deactivation();
            }
        }
        self.rebuild_root();
        self.processed_events += 1;
    }

    /// 将点击结果投递到应用层
    ///
    /// @param index 被点击的历史条目索引
    /// @param cx 当前视图上下文
    fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        self.dispatch_input(ShellInput::Pointer(crate::PointerInput::SelectResult {
            index,
        }));
        cx.notify();
    }

    /// 处理关闭按钮的点击
    ///
    /// @param cx 当前视图上下文
    fn close_picker(&mut self, cx: &mut Context<Self>) {
        self.dispatch_input(ShellInput::Pointer(crate::PointerInput::CloseClicked));
        cx.notify();
    }

    /// 拦截原生窗口关闭并转为隐藏常驻窗口
    ///
    /// 若当前有页面可见则投递 Esc 输入，保留 Quick Picker 关闭时的前台恢复行为；
    /// 同时把宿主状态标记为隐藏，确保下一次热键或托盘打开仍能重新激活窗口
    ///
    /// @param cx 当前视图上下文
    fn intercept_native_close(&mut self, cx: &mut Context<Self>) {
        let visible = {
            let view = self.runtime.view();
            view.quick_picker_visible || view.library_visible || view.settings_visible
        };
        if visible {
            let pending_restore_before_dispatch = self.runtime.has_pending_foreground_restore();
            let pending_flow_before_dispatch =
                pending_restore_before_dispatch || self.runtime.has_pending_selection();
            let events = self
                .runtime
                .dispatch(ResidentEvent::Input(ShellInput::Escape));
            if self.runtime.is_projection_driven() {
                let pending_flow_after_dispatch = self.runtime.has_pending_foreground_restore()
                    || self.runtime.has_pending_selection();
                let flow_resolved = pending_flow_before_dispatch && !pending_flow_after_dispatch;
                self.track_runtime_outcome_events(&events, flow_resolved);
            } else if pending_restore_before_dispatch
                && !self.runtime.has_pending_foreground_restore()
            {
                self.activation_guard.clear_restore_deactivation();
            }
            self.processed_events += 1;
            self.rebuild_root();
        }
        self.window_state.record_intercepted_close();
        self.focus_sync.reset();
        self.list_scroll_sync.reset();
        self.finish_all_search_keyboard_editing();
        cx.notify();
    }

    /// 将设置页的操作投递到常驻壳并刷新渲染快照
    ///
    /// @param command 设置页产生的托盘命令
    /// @param cx 当前视图上下文
    fn dispatch_tray(&mut self, command: TrayCommand, cx: &mut Context<Self>) {
        let pending_restore_before_dispatch = self.runtime.has_pending_foreground_restore();
        let pending_flow_before_dispatch =
            pending_restore_before_dispatch || self.runtime.has_pending_selection();
        let events = self.runtime.dispatch(ResidentEvent::Tray(command));
        if self.runtime.is_projection_driven() {
            let pending_flow_after_dispatch = self.runtime.has_pending_foreground_restore()
                || self.runtime.has_pending_selection();
            let flow_resolved = pending_flow_before_dispatch && !pending_flow_after_dispatch;
            self.track_runtime_outcome_events(&events, flow_resolved);
        } else if pending_restore_before_dispatch && !self.runtime.has_pending_foreground_restore()
        {
            // 托盘或设置操作取消挂起恢复时清除遗留的失焦抑制
            self.activation_guard.clear_restore_deactivation();
        }
        self.rebuild_root();
        self.processed_events += 1;
        cx.notify();
    }

    /// 构造设置页中的可访问按钮
    ///
    /// @param id GPUI 元素标识
    /// @param label 按钮可见文本
    /// @param command 点击后投递的托盘命令
    /// @param presentation 按钮视觉与焦点绑定参数
    /// @param cx 当前视图上下文
    /// @return 绑定了点击行为的设置按钮
    fn settings_button(
        &self,
        id: &'static str,
        label: String,
        command: TrayCommand,
        presentation: SettingsButtonPresentation<'_>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let SettingsButtonPresentation {
            tokens,
            focused,
            focus_handle,
        } = presentation;
        let mut button = div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .aria_label(label.clone())
            .p_2()
            .cursor_pointer()
            .bg(rgb(color_value(tokens.panel_background)));
        if let Some(handle) = focus_handle {
            button = button.track_focus(handle);
        }
        button = button
            .when(focused, |button| {
                button
                    .border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .child(label);
        button = button.on_click(cx.listener(move |this, event, _window, cx| {
            if click_activates_control(event) {
                this.dispatch_tray(command.clone(), cx);
            }
        }));
        button
    }

    /// 构造设置页并绑定自动粘贴、暂停、主题、语言和动效控制
    ///
    /// @param window 当前 GPUI 窗口，用于判断按钮的真实焦点
    /// @param cx 当前视图上下文
    /// @return 可呈现的设置页元素
    fn settings_element(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let settings = &self.root.settings;
        let localizer = crate::Localizer::new(settings.locale);
        let language = match settings.locale {
            Locale::ZhCn => localizer.text(StringKey::SimplifiedChinese),
            Locale::EnUs => localizer.text(StringKey::English),
        };
        let theme = match settings.theme {
            ThemeMode::System => localizer.text(StringKey::SystemTheme),
            ThemeMode::Light => localizer.text(StringKey::LightTheme),
            ThemeMode::Dark => localizer.text(StringKey::DarkTheme),
        };
        let hotkey_value = if settings.hotkey_input_active {
            if settings.hotkey_draft.is_empty() {
                localizer.text(StringKey::HotkeyPrompt).to_owned()
            } else {
                settings.hotkey_draft.clone()
            }
        } else if settings.registered_hotkey.is_empty() {
            localizer.text(StringKey::Disabled).to_owned()
        } else {
            settings.registered_hotkey.clone()
        };
        let tokens = settings.tokens;
        let capability_label = capability_summary(&settings.capabilities, settings.locale);
        let status_label = settings.status_message.clone().unwrap_or_default();
        let version_label = localizer.template(
            StringKey::CurrentVersion,
            &[("version", &settings.current_version)],
        );
        let auto_check_label = format!(
            "{}: {}",
            localizer.text(StringKey::AutoCheckUpdates),
            if settings.auto_check_updates {
                localizer.text(StringKey::Enabled)
            } else {
                localizer.text(StringKey::Disabled)
            }
        );
        let update_status_label = localizer
            .update_status_text(&settings.update_state, settings.update_in_place_supported);
        let show_download_button = matches!(settings.update_state, UpdateState::Available(_));
        let view = self.runtime.view();
        let mut buttons = SETTINGS_ACTIONS
            .iter()
            .enumerate()
            .map(|(index, action)| {
                let focus_handle = self.focus_handles.settings_buttons.get(index);
                let focused = focus_handle.is_some_and(|handle| handle.is_focused(window));
                self.settings_button(
                    action.id(),
                    settings_action_label(*action, settings).to_owned(),
                    action.command(view),
                    SettingsButtonPresentation {
                        tokens,
                        focused,
                        focus_handle,
                    },
                    cx,
                )
                .into_any_element()
            })
            .collect::<Vec<_>>();
        if show_download_button {
            let download_handle = &self.focus_handles.settings_download_and_update;
            let download_focused = download_handle.is_focused(window);
            buttons.push(
                self.settings_button(
                    "settings-download-and-update",
                    localizer.text(StringKey::DownloadAndUpdate).to_owned(),
                    TrayCommand::DownloadAndUpdate,
                    SettingsButtonPresentation {
                        tokens,
                        focused: download_focused,
                        focus_handle: Some(download_handle),
                    },
                    cx,
                )
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                    if button_key_activates(event) {
                        this.dispatch_tray(TrayCommand::DownloadAndUpdate, cx);
                        cx.stop_propagation();
                    }
                }))
                .into_any_element(),
            );
        }
        let release_url_controls = update_release_url(
            &settings.update_state,
            settings.update_in_place_supported,
        )
        .map(|url| {
            let open_url = url.to_owned();
            let open_key_url = url.to_owned();
            let copy_url = url.to_owned();
            let copy_key_url = url.to_owned();
            let open_handle = &self.focus_handles.settings_open_release_url;
            let open_focused = open_handle.is_focused(window);
            let open_label = localizer.text(StringKey::OpenReleasePage).to_owned();
            let open_button = div()
                .id("settings-open-release-url")
                .role(Role::Button)
                .tab_index(0)
                .track_focus(open_handle)
                .aria_label(open_label.clone())
                .p_2()
                .cursor_pointer()
                .bg(rgb(color_value(tokens.panel_background)))
                .when(open_focused, |button| {
                    button
                        .border_1()
                        .border_color(rgb(color_value(tokens.focus_ring)))
                })
                .child(open_label)
                .on_click(cx.listener(move |this, event, _window, cx| {
                    if click_activates_control(event) {
                        this.release_link_feedback = open_release_url(&open_url)
                            .err()
                            .map(|_| StringKey::ReleaseLinkOpenFailed);
                        cx.notify();
                    }
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                    if button_key_activates(event) {
                        this.release_link_feedback = open_release_url(&open_key_url)
                            .err()
                            .map(|_| StringKey::ReleaseLinkOpenFailed);
                        cx.notify();
                        cx.stop_propagation();
                    }
                }));

            let copy_handle = &self.focus_handles.settings_copy_release_url;
            let copy_focused = copy_handle.is_focused(window);
            let copy_label = localizer.text(StringKey::CopyReleaseLink).to_owned();
            let copy_button = div()
                .id("settings-copy-release-url")
                .role(Role::Button)
                .tab_index(0)
                .track_focus(copy_handle)
                .aria_label(copy_label.clone())
                .p_2()
                .cursor_pointer()
                .bg(rgb(color_value(tokens.panel_background)))
                .when(copy_focused, |button| {
                    button
                        .border_1()
                        .border_color(rgb(color_value(tokens.focus_ring)))
                })
                .child(copy_label)
                .on_click(cx.listener(move |this, event, _window, cx| {
                    if click_activates_control(event) {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                        this.release_link_feedback = Some(StringKey::ReleaseLinkCopied);
                        cx.notify();
                    }
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                    if button_key_activates(event) {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_key_url.clone()));
                        this.release_link_feedback = Some(StringKey::ReleaseLinkCopied);
                        cx.notify();
                        cx.stop_propagation();
                    }
                }));

            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(open_button)
                        .child(copy_button),
                )
                .when_some(self.release_link_feedback, |container, key| {
                    container.child(localizer.text(key))
                })
        });
        let ignored_section =
            self.settings_ignored_source_apps_element(settings, localizer, window, cx);
        div()
            .size_full()
            .when(settings.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::Settings))
                    .child(capability_label)
                    .child(status_label)
                    .child(format!(
                        "{}: {}; {}: {}",
                        localizer.text(StringKey::Language),
                        language,
                        localizer.text(StringKey::Theme),
                        theme
                    ))
                    .child(format!(
                        "{}: {}",
                        localizer.text(StringKey::Hotkey),
                        hotkey_value
                    ))
                    .child(localizer.text(StringKey::Updates))
                    .child(version_label)
                    .child(auto_check_label)
                    .child(update_status_label)
                    .when_some(release_url_controls, |root, controls| root.child(controls))
                    .children(buttons)
                    .child(ignored_section)
            })
            .into_any_element()
    }

    /// 构造设置页中的“已忽略来源应用”管理区块
    fn settings_ignored_source_apps_element(
        &self,
        settings: &SettingsRoot,
        localizer: crate::Localizer,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = settings.tokens;
        let input_text = if settings.ignored_source_app_draft.is_empty() {
            localizer
                .text(StringKey::IgnoredSourceAppPlaceholder)
                .to_owned()
        } else {
            settings.ignored_source_app_draft.clone()
        };
        let input_control = div()
            .id("settings-ignored-source-app-input")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(
                localizer
                    .text(StringKey::IgnoredSourceAppPlaceholder)
                    .to_owned(),
            )
            .p_2()
            .cursor_text()
            .bg(rgb(color_value(tokens.panel_background)))
            .when(settings.ignored_source_app_input_active, |el| {
                el.border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .child(input_text)
            .on_click(cx.listener(|this, event, _window, cx| {
                if click_activates_control(event) {
                    this.dispatch_tray(TrayCommand::BeginIgnoredSourceAppInput, cx);
                }
            }));
        let add_draft = settings.ignored_source_app_draft.clone();
        let add_key_draft = add_draft.clone();
        let add_handle = &self.focus_handles.settings_add_ignored_source_app;
        let add_focused = add_handle.is_focused(window);
        let add_button = self
            .settings_button(
                "settings-add-ignored-source-app",
                localizer.text(StringKey::AddIgnoredSourceApp).to_owned(),
                TrayCommand::SetSourceAppIgnored {
                    process_name: add_draft,
                    ignored: true,
                },
                SettingsButtonPresentation {
                    tokens,
                    focused: add_focused,
                    focus_handle: Some(add_handle),
                },
                cx,
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                if button_key_activates(event) {
                    this.dispatch_tray(
                        TrayCommand::SetSourceAppIgnored {
                            process_name: add_key_draft.clone(),
                            ignored: true,
                        },
                        cx,
                    );
                    cx.stop_propagation();
                }
            }));
        let mut section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(localizer.text(StringKey::IgnoredSourceApps))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(input_control)
                    .child(add_button),
            );
        if settings.ignored_source_apps.is_empty() {
            section = section.child(localizer.text(StringKey::IgnoredSourceAppsEmpty));
        } else {
            for (index, app) in settings.ignored_source_apps.iter().enumerate() {
                let unignore_label = localizer.text(StringKey::UnignoreSourceApp).to_owned();
                let process_name = app.clone();
                let key_process_name = app.clone();
                let unignore_handle = self.focus_handles.settings_unignore_source_apps.get(index);
                let unignore_focused =
                    unignore_handle.is_some_and(|handle| handle.is_focused(window));
                let mut unignore_button = div()
                    .id(("settings-unignore-source-app", index))
                    .role(Role::Button)
                    .tab_index(0)
                    .aria_label(format!("{unignore_label}: {app}"))
                    .p_1()
                    .cursor_pointer()
                    .bg(rgb(color_value(tokens.panel_background)));
                if let Some(handle) = unignore_handle {
                    unignore_button = unignore_button.track_focus(handle);
                }
                let unignore_button = unignore_button
                    .when(unignore_focused, |button| {
                        button
                            .border_1()
                            .border_color(rgb(color_value(tokens.focus_ring)))
                    })
                    .child(unignore_label)
                    .on_click(cx.listener(move |this, event, _window, cx| {
                        if click_activates_control(event) {
                            this.dispatch_tray(
                                TrayCommand::SetSourceAppIgnored {
                                    process_name: process_name.clone(),
                                    ignored: false,
                                },
                                cx,
                            );
                        }
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                        if button_key_activates(event) {
                            this.dispatch_tray(
                                TrayCommand::SetSourceAppIgnored {
                                    process_name: key_process_name.clone(),
                                    ignored: false,
                                },
                                cx,
                            );
                            cx.stop_propagation();
                        }
                    }));
                section = section.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(app.clone())
                        .child(unignore_button),
                );
            }
        }
        section.into_any_element()
    }

    /// 判断 Library 维护动作是否持有逻辑或真实 GPUI 焦点
    ///
    /// @param window 当前 GPUI 窗口
    /// @param action 维护动作
    /// @return 当前应显示焦点环并接管键盘激活时返回 `true`
    fn library_action_focused(&self, window: &Window, action: LibraryActionTarget) -> bool {
        matches!(
            self.root.library.focused,
            FocusTarget::LibraryAction(focused) if focused == action
        ) || self
            .focus_handles
            .handle(FocusSlot::LibraryAction(action))
            .is_focused(window)
    }

    /// 构造 Library 条目维护按钮
    ///
    /// @param id GPUI 元素标识
    /// @param label 按钮可见文本
    /// @param pointer 点击后投递的 Library 指针操作
    /// @param focused 是否显示键盘焦点环
    /// @param focus_handle 需要绑定的标准 GPUI 焦点句柄
    /// @param cx 当前视图上下文
    /// @return 绑定了指针操作的维护按钮
    fn library_pointer_button(
        &self,
        id: String,
        label: String,
        pointer: crate::PointerInput,
        focused: bool,
        focus_handle: Option<&FocusHandle>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tokens = self.root.library.tokens;
        let mut button = div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .aria_label(label.clone())
            .p_1()
            .cursor_pointer()
            .bg(rgb(color_value(tokens.panel_background)));
        if let Some(focus_handle) = focus_handle {
            button = button.track_focus(focus_handle);
        }
        button = button
            .when(focused, |button| {
                button
                    .border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .child(label);
        button = button.on_click(cx.listener(move |this, event, _window, cx| {
            if click_activates_control(event) {
                this.dispatch_input(ShellInput::Pointer(pointer));
                cx.notify();
            }
        }));
        button
    }

    /// 构造 Library 的筛选切换按钮，并用视觉与无障碍状态表达当前激活项
    ///
    /// @param id 按钮稳定标识
    /// @param label 本地化按钮标签
    /// @param active 当前筛选项是否激活
    /// @param pointer 点击后投递的指针输入
    /// @param tokens 当前主题视觉令牌
    /// @param cx 当前视图上下文
    /// @return 绑定了点击行为的筛选按钮
    fn library_filter_button(
        &self,
        id: &'static str,
        label: String,
        active: bool,
        pointer: crate::PointerInput,
        focus: (&FocusHandle, bool),
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tokens = self.root.library.tokens;
        let (focus_handle, focused) = focus;
        let background = if active {
            tokens.accent
        } else {
            tokens.panel_background
        };
        let border = if focused {
            tokens.focus_ring
        } else if active {
            tokens.accent
        } else {
            tokens.border
        };
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .track_focus(focus_handle)
            .aria_label(label.clone())
            .aria_toggled(if active {
                Toggled::True
            } else {
                Toggled::False
            })
            .px_2()
            .py_1()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(color_value(border)))
            .bg(rgb(color_value(background)))
            .text_color(rgb(color_value(tokens.text_primary)))
            .child(label)
            .on_click(cx.listener(move |this, event, _window, cx| {
                if click_activates_control(event) {
                    this.dispatch_input(ShellInput::Pointer(pointer));
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                if button_key_activates(event) {
                    this.dispatch_input(ShellInput::Pointer(pointer));
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
    }

    /// 构造 Library 的单行历史条目
    ///
    /// 虚拟列表按可视范围逐行调用该构造函数，避免上万条历史一次性全部建树
    ///
    /// @param index 条目在 Library 结果集中的索引
    /// @param window 当前 GPUI 窗口，用于判断维护按钮的真实焦点
    /// @param tokens 当前主题的视觉令牌
    /// @param row_metrics 由窗口字体缩放计算的行高度量
    /// @param cx 当前视图上下文
    /// @return 已绑定指针操作的列表行元素
    fn library_row_element(
        &self,
        index: usize,
        window: &Window,
        tokens: VisualTokens,
        row_metrics: LibraryRowMetrics,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let library = &self.root.library;
        let Some(item) = library.results.get(index) else {
            return div().into_any_element();
        };
        let localizer = crate::Localizer::new(library.locale);
        let total = library.results.len();
        let selection_action = LibraryActionTarget::ToggleSelection { index };
        let pin_action = LibraryActionTarget::TogglePinned { index };
        let delete_action = LibraryActionTarget::DeleteResult { index };
        let ignore_action = LibraryActionTarget::IgnoreSource { index };
        let selection_focused = self.library_action_focused(window, selection_action);
        let pin_focused = self.library_action_focused(window, pin_action);
        let delete_focused = self.library_action_focused(window, delete_action);
        let ignore_focused = self.library_action_focused(window, ignore_action);
        let focused = matches!(library.focused, FocusTarget::Result(value) if value == index)
            || selection_focused
            || pin_focused
            || delete_focused
            || ignore_focused;
        let selection_focus_handle = selection_focused.then_some(
            self.focus_handles
                .handle(FocusSlot::LibraryAction(selection_action)),
        );
        let pin_focus_handle = pin_focused.then_some(
            self.focus_handles
                .handle(FocusSlot::LibraryAction(pin_action)),
        );
        let delete_focus_handle = delete_focused.then_some(
            self.focus_handles
                .handle(FocusSlot::LibraryAction(delete_action)),
        );
        let ignore_focus_handle = ignore_focused.then_some(
            self.focus_handles
                .handle(FocusSlot::LibraryAction(ignore_action)),
        );
        let thumbnail = thumbnail_element_with_size(
            item.id,
            library.thumbnails.get(&item.id),
            row_metrics.thumbnail_size(),
        );
        let selected = library.selected_ids.contains(&item.id);
        let item_label = record_accessibility_label(item, library.locale);
        let selection_label = if selected {
            format!("{} ✓", localizer.text(StringKey::SelectItem))
        } else {
            localizer.text(StringKey::SelectItem).to_owned()
        };
        let pin_label = localizer
            .text(if item.pinned {
                StringKey::Unpin
            } else {
                StringKey::Pin
            })
            .to_owned();
        let delete_label = localizer.text(StringKey::Delete).to_owned();
        let selection_button = self.library_pointer_button(
            format!("library-select-{index}"),
            selection_label,
            crate::PointerInput::ToggleSelection { index },
            selection_focused,
            selection_focus_handle,
            cx,
        );
        let pin_button = self.library_pointer_button(
            format!("library-pin-{index}"),
            pin_label,
            crate::PointerInput::TogglePinned { index },
            pin_focused,
            pin_focus_handle,
            cx,
        );
        let delete_button = self.library_pointer_button(
            format!("library-delete-{index}"),
            delete_label,
            crate::PointerInput::DeleteResult { index },
            delete_focused,
            delete_focus_handle,
            cx,
        );
        let ignore_button = self.library_pointer_button(
            format!("library-ignore-source-{index}"),
            localizer.text(StringKey::IgnoreSource).into(),
            crate::PointerInput::IgnoreSource { index },
            ignore_focused,
            ignore_focus_handle,
            cx,
        );
        let mut select_body = div()
            .id(format!("library-open-{index}"))
            .role(Role::Button)
            .tab_index(0)
            .aria_label(item_label.clone())
            .flex_1()
            // 缩略图与文本必须在行内横向排列，纵向堆叠会在统一行高下被裁掉
            .flex_row()
            .items_center()
            .gap_1()
            .overflow_hidden()
            .cursor_pointer();
        if let Some(thumbnail) = thumbnail {
            select_body = select_body.child(thumbnail);
        }
        select_body = select_body.child(item_label.clone());
        select_body = select_body.on_click(cx.listener(move |this, event, _window, cx| {
            if click_activates_control(event) {
                this.select_result(index, cx);
            }
        }));
        div()
            .id(format!("library-result-{index}"))
            .role(Role::ListItem)
            .tab_index(0)
            .aria_label(item_label)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(total)
            .w_full()
            // 虚拟列表按首行高度布局全部行，统一行高由窗口字体缩放推导，保证各行对齐且不被裁切
            .h(px(row_metrics.row_height()))
            .flex_row()
            .items_center()
            .gap_1()
            .overflow_hidden()
            .p_2()
            .cursor_pointer()
            .when(selected, |row| {
                row.bg(rgb(color_value(tokens.secondary_background)))
            })
            .when(focused, |row| {
                row.aria_active_descendant()
                    .border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .child(select_body)
            .child(selection_button)
            .child(pin_button)
            .child(delete_button)
            .child(ignore_button)
            .into_any_element()
    }

    /// 构造快速选择器的单行历史条目
    ///
    /// 虚拟列表按可视范围逐行调用该构造函数，保留行内缩略图、选中语义与点击行为
    ///
    /// @param index 条目在搜索结果集中的索引
    /// @param tokens 当前主题的视觉令牌
    /// @param row_metrics 由窗口字体缩放计算的行高度量
    /// @param cx 当前视图上下文
    /// @return 已绑定点击行为的列表行元素
    fn quick_picker_row_element(
        &self,
        index: usize,
        tokens: VisualTokens,
        row_metrics: LibraryRowMetrics,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let picker = &self.root.quick_picker;
        let Some(item) = picker.results.get(index) else {
            return div().into_any_element();
        };
        let localizer = crate::Localizer::new(picker.locale);
        let focused = matches!(picker.focused, FocusTarget::Result(focused) if focused == index);
        let thumbnail = thumbnail_element_with_size(
            item.id,
            picker.thumbnails.get(&item.id),
            row_metrics.thumbnail_size(),
        );
        let kind_label = localizer.text(record_kind_key(item));
        let source_label = record_source(item)
            .map(|source| format!("{}: {source}", localizer.text(StringKey::Source)));
        let mut row = div()
            .id(format!("quick-picker-result-{index}"))
            .role(Role::ListItem)
            .tab_index(0)
            .aria_label(record_accessibility_label(item, picker.locale))
            .aria_position_in_set(index + 1)
            .aria_size_of_set(picker.results.len())
            .aria_selected(focused)
            .w_full()
            // 虚拟列表按首行高度布局全部行，统一行高避免缩略图和文本被裁切
            .h(px(row_metrics.row_height()))
            .p_2()
            .cursor_pointer()
            .when(focused, |row| {
                row.border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .when(focused, |row| row.aria_active_descendant());
        if let Some(thumbnail) = thumbnail {
            row = row.child(thumbnail);
        }
        let summary = crate::ui::safe_record_summary(item, false, None, 120, localizer);
        row = row
            .child(format!("{kind_label}: {summary}"))
            .when_some(source_label, |row, source| row.child(source));
        row.on_click(cx.listener(move |this, event, _window, cx| {
            if click_activates_control(event) {
                this.select_result(index, cx);
            }
        }))
        .into_any_element()
    }

    /// 构造快速选择器的 GPUI 元素，并为列表条目绑定点击行为
    ///
    /// @param window 当前 GPUI 窗口，用于判断真实焦点
    /// @param cx 当前视图上下文
    /// @return 可呈现的快速选择器元素
    fn quick_picker_element(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let picker = &self.root.quick_picker;
        let localizer = crate::Localizer::new(picker.locale);
        let search_value = if picker.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            picker.search_text.clone()
        };
        let count_label = localizer.format_count(StringKey::ResultCount, picker.result_count);
        let capability_label = capability_summary(&picker.capabilities, picker.locale);
        let status_label = picker.status_message.clone().unwrap_or_default();
        let tokens = picker.tokens;
        let undo_focused = quick_picker_undo_focused(
            picker.focused,
            self.focus_handles.picker_undo_delete.is_focused(window),
        );
        let undo_delete = picker.delete_undo_available.then(|| {
            let label = localizer.text(StringKey::UndoDelete).to_owned();
            let description = localizer.format_count(
                StringKey::DeleteUndoAvailableStatus,
                picker.delete_undo_count,
            );
            let mut button = div()
                .id("quick-picker-undo-delete")
                .role(Role::Button)
                .tab_index(0)
                .track_focus(&self.focus_handles.picker_undo_delete)
                .aria_label(label.clone())
                .aria_description(description)
                .aria_keyshortcuts(if cfg!(target_os = "macos") {
                    "Meta+Z"
                } else {
                    "Ctrl+Z"
                })
                .p_2()
                .cursor_pointer()
                .bg(rgb(color_value(tokens.panel_background)));
            if undo_focused {
                button = button
                    .border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)));
            }
            button = button.child(label);
            button = button.on_click(cx.listener(|this, event, _window, cx| {
                if click_activates_control(event) {
                    this.dispatch_input(ShellInput::Pointer(crate::PointerInput::UndoDelete));
                    cx.notify();
                }
            }));
            button.into_any_element()
        });
        let mut close = div()
            .id("quick-picker-close")
            .role(Role::Button)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::ClosePicker))
            .p_2()
            .cursor_pointer()
            .child(localizer.text(StringKey::ClosePicker));
        close = close.on_click(cx.listener(|this, event, _window, cx| {
            if click_activates_control(event) {
                this.close_picker(cx);
            }
        }));
        let lock_label = localizer.text(if picker.locked {
            StringKey::UnlockPicker
        } else {
            StringKey::LockPicker
        });
        let lock_state = localizer.text(if picker.locked {
            StringKey::PickerLocked
        } else {
            StringKey::PickerUnlocked
        });
        let lock_focused = self.focus_handles.picker_lock.is_focused(window);
        let mut lock = div()
            .id("quick-picker-lock")
            .role(Role::Button)
            .tab_index(0)
            .track_focus(&self.focus_handles.picker_lock)
            .aria_label(lock_label)
            .aria_description(lock_state)
            .aria_toggled(if picker.locked {
                Toggled::True
            } else {
                Toggled::False
            })
            .aria_keyshortcuts(if cfg!(target_os = "macos") {
                "Meta+L"
            } else {
                "Ctrl+L"
            })
            .p_2()
            .cursor_pointer()
            .child(lock_label)
            .when(
                lock_focused || matches!(picker.focused, FocusTarget::Lock),
                |lock| {
                    lock.border_1()
                        .border_color(rgb(color_value(tokens.focus_ring)))
                },
            );
        lock = lock.on_click(cx.listener(|this, event, _window, cx| {
            if click_activates_control(event) {
                this.dispatch_input(ShellInput::Pointer(crate::PointerInput::ToggleLock));
                cx.notify();
            }
        }));
        let mut search = div()
            .id("quick-picker-search")
            .role(Role::TextInput)
            .tab_index(0)
            .track_focus(&self.focus_handles.picker_search)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .relative()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value)
            .child(self.search_input_overlay(&self.focus_handles.picker_search, cx));
        search = search.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dispatch_input(ShellInput::Pointer(crate::PointerInput::SearchClicked));
                cx.notify();
            }),
        );
        if self.focus_handles.picker_search.is_focused(window)
            || matches!(picker.focused, FocusTarget::Search)
        {
            search = search
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        let list_focused = self.focus_handles.picker_list.is_focused(window);
        let preview_focused = self.focus_handles.picker_preview.is_focused(window);
        let preview = picker.preview_record.as_ref().map(|item| {
            let title = format!(
                "{} · {}",
                localizer.text(StringKey::Preview),
                localizer.text(record_kind_key(item))
            );
            let summary = preview_summary(item, picker.plain_text_preview, picker.locale);
            let source = record_source(item)
                .map(|source| format!("{}: {source}", localizer.text(StringKey::Source)))
                .unwrap_or_default();
            div()
                .id("quick-picker-preview")
                .role(Role::Article)
                .track_focus(&self.focus_handles.picker_preview)
                .aria_label(title.clone())
                .aria_value(summary.clone())
                .p_3()
                .border_1()
                .border_color(rgb(color_value(if preview_focused {
                    tokens.focus_ring
                } else {
                    tokens.border
                })))
                .bg(rgb(color_value(tokens.panel_background)))
                .child(title)
                .child(summary)
                .child(source)
                .into_any_element()
        });
        div()
            .size_full()
            .when(picker.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::QuickPicker))
                    .child(search)
                    .child(count_label)
                    .children(undo_delete)
                    .child(capability_label)
                    .child(status_label)
                    .child(if picker.empty {
                        localizer.text(StringKey::HistoryList)
                    } else {
                        ""
                    })
                    .child(
                        div()
                            .id("quick-picker-history-list")
                            .role(Role::List)
                            .track_focus(&self.focus_handles.picker_list)
                            .aria_label(localizer.text(StringKey::HistoryList))
                            .flex_1()
                            .when(list_focused, |list| {
                                list.border_1()
                                    .border_color(rgb(color_value(tokens.focus_ring)))
                            })
                            .child(
                                uniform_list(
                                    "quick-picker-history-rows",
                                    picker.results.len(),
                                    cx.processor(move |this, range: Range<usize>, window, cx| {
                                        let row_metrics = library_row_metrics(window);
                                        range
                                            .map(|index| {
                                                this.quick_picker_row_element(
                                                    index,
                                                    tokens,
                                                    row_metrics,
                                                    cx,
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    }),
                                )
                                .track_scroll(&self.quick_picker_scroll)
                                .size_full(),
                            ),
                    )
                    .children(preview)
                    .child(lock)
                    .child(close)
            })
            .into_any_element()
    }

    /// 构造 Library 的 GPUI 元素，并为列表条目绑定点击行为
    ///
    /// @param window 当前 GPUI 窗口，用于判断真实焦点
    /// @param cx 当前视图上下文
    /// @return 可呈现的 Library 元素
    fn library_element(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let library = &self.root.library;
        let localizer = crate::Localizer::new(library.locale);
        let search_value = if library.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            library.search_text.clone()
        };
        let count_label = localizer.format_count(StringKey::HistoryCount, library.result_count);
        let tokens = library.tokens;
        let mut search = div()
            .id("library-search")
            .role(Role::TextInput)
            .tab_index(0)
            .track_focus(&self.focus_handles.library_search)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .relative()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value)
            .child(self.search_input_overlay(&self.focus_handles.library_search, cx));
        search = search.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dispatch_input(ShellInput::Pointer(crate::PointerInput::SearchClicked));
                cx.notify();
            }),
        );
        if self.focus_handles.library_search.is_focused(window)
            || matches!(library.focused, FocusTarget::Search)
        {
            search = search
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        let kind_filters = [
            (
                "library-filter-kind-all",
                None,
                localizer.text(StringKey::FilterAll),
            ),
            (
                "library-filter-kind-text",
                Some(ClipKind::Text),
                localizer.text(StringKey::TextItem),
            ),
            (
                "library-filter-kind-html",
                Some(ClipKind::Html),
                localizer.text(StringKey::HtmlItem),
            ),
            (
                "library-filter-kind-image",
                Some(ClipKind::Image),
                localizer.text(StringKey::ImageItem),
            ),
            (
                "library-filter-kind-file",
                Some(ClipKind::FileUri),
                localizer.text(StringKey::FileItem),
            ),
        ];
        let pinned_filters = [
            (
                "library-filter-pinned-all",
                PinnedFilter::All,
                localizer.text(StringKey::FilterAll),
            ),
            (
                "library-filter-pinned-only",
                PinnedFilter::PinnedOnly,
                localizer.text(StringKey::FilterPinnedOnly),
            ),
            (
                "library-filter-pinned-unpinned",
                PinnedFilter::UnpinnedOnly,
                localizer.text(StringKey::FilterUnpinnedOnly),
            ),
        ];
        let filter_row =
            div()
                .id("library-filters")
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(rgb(color_value(tokens.text_secondary)))
                        .child(localizer.text(StringKey::FilterKindLabel)),
                )
                .children(
                    kind_filters
                        .into_iter()
                        .enumerate()
                        .map(|(index, (id, kind, label))| {
                            let handle = &self.focus_handles.library_filter_buttons[index];
                            self.library_filter_button(
                                id,
                                label.to_owned(),
                                library.kind_filter == kind,
                                crate::PointerInput::SetLibraryKindFilter(kind),
                                (handle, handle.is_focused(window)),
                                cx,
                            )
                        }),
                )
                .child(
                    div()
                        .text_color(rgb(color_value(tokens.text_secondary)))
                        .child(localizer.text(StringKey::FilterPinnedLabel)),
                )
                .children(pinned_filters.into_iter().enumerate().map(
                    |(index, (id, filter, label))| {
                        let handle = &self.focus_handles.library_filter_buttons[5 + index];
                        self.library_filter_button(
                            id,
                            label.to_owned(),
                            library.pinned_filter == filter,
                            crate::PointerInput::SetLibraryPinnedFilter(filter),
                            (handle, handle.is_focused(window)),
                            cx,
                        )
                    },
                ))
                .child(
                    self.library_pointer_button(
                        "library-reset-filters".into(),
                        localizer.text(StringKey::ResetFilters).into(),
                        crate::PointerInput::ResetLibraryFilters,
                        self.focus_handles.library_reset_filters.is_focused(window),
                        Some(&self.focus_handles.library_reset_filters),
                        cx,
                    )
                    .on_key_down(cx.listener(
                        |this, event: &KeyDownEvent, _window, cx| {
                            if button_key_activates(event) {
                                this.dispatch_input(ShellInput::Pointer(
                                    crate::PointerInput::ResetLibraryFilters,
                                ));
                                cx.notify();
                                cx.stop_propagation();
                            }
                        },
                    )),
                );
        let selected_count = format!(
            "{}: {}",
            localizer.text(StringKey::SelectedCount),
            library.selected_ids.len()
        );
        let undo_action = LibraryActionTarget::UndoDelete;
        let undo_focused = self.library_action_focused(window, undo_action);
        let undo_delete = library.delete_undo_available.then(|| {
            let label = localizer.text(StringKey::UndoDelete).to_owned();
            let description = localizer.format_count(
                StringKey::DeleteUndoAvailableStatus,
                library.delete_undo_count,
            );
            let mut button = div()
                .id("library-undo-delete")
                .role(Role::Button)
                .tab_index(0)
                .track_focus(
                    self.focus_handles
                        .handle(FocusSlot::LibraryAction(undo_action)),
                )
                .aria_label(label.clone())
                .aria_description(description)
                .aria_keyshortcuts(if cfg!(target_os = "macos") {
                    "Meta+Z"
                } else {
                    "Ctrl+Z"
                })
                .p_1()
                .cursor_pointer()
                .bg(rgb(color_value(tokens.panel_background)));
            if undo_focused {
                button = button
                    .border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)));
            }
            button = button.child(label);
            button = button.on_click(cx.listener(|this, event, _window, cx| {
                if click_activates_control(event) {
                    this.dispatch_input(ShellInput::Pointer(crate::PointerInput::UndoDelete));
                    cx.notify();
                }
            }));
            button.into_any_element()
        });
        let delete_selected_action = LibraryActionTarget::DeleteSelected;
        let delete_selected_focused = self.library_action_focused(window, delete_selected_action);
        let delete_selected = self.library_pointer_button(
            "library-delete-selected".into(),
            localizer.text(StringKey::DeleteSelected).into(),
            crate::PointerInput::DeleteSelected,
            delete_selected_focused,
            Some(
                self.focus_handles
                    .handle(FocusSlot::LibraryAction(delete_selected_action)),
            ),
            cx,
        );
        let clear_history_action = LibraryActionTarget::ClearHistory;
        let clear_history_focused = self.library_action_focused(window, clear_history_action);
        let clear_history = self.settings_button(
            "library-clear-history",
            localizer.text(StringKey::ClearHistory).into(),
            TrayCommand::ClearHistory,
            SettingsButtonPresentation {
                tokens,
                focused: clear_history_focused,
                focus_handle: Some(
                    self.focus_handles
                        .handle(FocusSlot::LibraryAction(clear_history_action)),
                ),
            },
            cx,
        );
        let clear_all_action = LibraryActionTarget::ClearAll;
        let clear_all_focused = self.library_action_focused(window, clear_all_action);
        let clear_all = self.settings_button(
            "library-clear-all",
            localizer.text(StringKey::ClearAll).into(),
            TrayCommand::RequestClearAll,
            SettingsButtonPresentation {
                tokens,
                focused: clear_all_focused,
                focus_handle: Some(
                    self.focus_handles
                        .handle(FocusSlot::LibraryAction(clear_all_action)),
                ),
            },
            cx,
        );
        let close_action = LibraryActionTarget::Close;
        let close_focused = self.library_action_focused(window, close_action);
        let close = self.library_pointer_button(
            "library-close".into(),
            localizer.text(StringKey::ClosePicker).into(),
            crate::PointerInput::CloseClicked,
            close_focused,
            Some(
                self.focus_handles
                    .handle(FocusSlot::LibraryAction(close_action)),
            ),
            cx,
        );
        let confirmation = if library.clear_all_confirmation_pending {
            let confirm_action = LibraryActionTarget::ConfirmClearAll;
            let confirm_focused = self.library_action_focused(window, confirm_action);
            let cancel_action = LibraryActionTarget::CancelClearAll;
            let cancel_focused = self.library_action_focused(window, cancel_action);
            div()
                .child(localizer.text(StringKey::ClearAllConfirmation))
                .child(
                    self.settings_button(
                        "library-confirm-clear-all",
                        localizer.text(StringKey::Confirm).into(),
                        TrayCommand::ConfirmClearAll,
                        SettingsButtonPresentation {
                            tokens,
                            focused: confirm_focused,
                            focus_handle: Some(
                                self.focus_handles
                                    .handle(FocusSlot::LibraryAction(confirm_action)),
                            ),
                        },
                        cx,
                    ),
                )
                .child(
                    self.settings_button(
                        "library-cancel-clear-all",
                        localizer.text(StringKey::Cancel).into(),
                        TrayCommand::CancelClearAll,
                        SettingsButtonPresentation {
                            tokens,
                            focused: cancel_focused,
                            focus_handle: Some(
                                self.focus_handles
                                    .handle(FocusSlot::LibraryAction(cancel_action)),
                            ),
                        },
                        cx,
                    ),
                )
        } else {
            div()
        };
        // 历史条目可达上万条，交给 GPUI 的虚拟列表只渲染可视窗口内的行
        let list_focused = self.focus_handles.library_list.is_focused(window);
        let history_list = div()
            .id("library-history-list")
            .role(Role::List)
            .track_focus(&self.focus_handles.library_list)
            .aria_label(localizer.text(StringKey::HistoryList))
            .flex_1()
            .when(list_focused, |list| {
                list.border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .child(
                uniform_list(
                    "library-history-rows",
                    library.results.len(),
                    cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                        let row_metrics = library_row_metrics(window);
                        range
                            .map(|index| {
                                this.library_row_element(index, window, tokens, row_metrics, cx)
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.library_scroll)
                .size_full(),
            );
        let preview_pane = self.library_preview_element(window, tokens);
        div()
            .size_full()
            .when(library.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::HistoryList))
                    .child(search)
                    .child(filter_row)
                    .child(count_label)
                    .child(selected_count)
                    .children(undo_delete)
                    .child(delete_selected)
                    .child(clear_history)
                    .child(clear_all)
                    .child(close)
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .gap_3()
                            .child(history_list)
                            .child(preview_pane),
                    )
                    .child(confirmation)
            })
            .into_any_element()
    }

    /// 渲染 Library 的预览面
    ///
    /// 预览以纯文本列表展示类型、安全摘要、来源、复制时间、格式数量、大小、
    /// 隐私状态与缩略图，不执行富文本标记也不展示敏感正文
    ///
    /// @param window 当前 GPUI 窗口，用于判断真实焦点
    /// @param tokens 当前视觉令牌
    /// @return 预览面元素
    fn library_preview_element(&self, window: &Window, tokens: VisualTokens) -> AnyElement {
        let library = &self.root.library;
        let localizer = crate::Localizer::new(library.locale);
        let title = localizer.text(StringKey::Preview);
        let (lines, thumbnail) = match library.focused_record() {
            Some(record) => {
                let lines = crate::ui::library_preview_lines(
                    record,
                    library.preview_representations.as_ref(),
                    library.locale,
                );
                let thumbnail = thumbnail_element(record.id, library.thumbnails.get(&record.id));
                (lines, thumbnail)
            }
            None => (vec![localizer.text(StringKey::SelectItem).to_owned()], None),
        };
        let body = lines.join("\n");
        let preview_focused = self.focus_handles.library_preview.is_focused(window);
        let mut pane = div()
            .id("library-preview")
            .role(Role::Article)
            .track_focus(&self.focus_handles.library_preview)
            .aria_label(title)
            .aria_value(body.clone())
            .flex()
            .flex_col()
            .gap_2()
            .w(px(280.0))
            .p_3()
            .bg(rgb(color_value(tokens.panel_background)))
            .when(preview_focused, |pane| {
                pane.border_1()
                    .border_color(rgb(color_value(tokens.focus_ring)))
            })
            .child(title);
        if let Some(thumbnail) = thumbnail {
            pane = pane.child(thumbnail);
        }
        for line in lines {
            pane = pane.child(line);
        }
        pane.into_any_element()
    }

    /// 在首帧 render 进入时安排下一帧呈现确认回调
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 本次 render 进入时刻
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn observe_benchmark_first_frame(
        &mut self,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.runtime.view().quick_picker_visible {
            return;
        }
        if !self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.record_first_frame_render(now).is_some())
        {
            return;
        }
        let weak_view = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            let presented_at = Instant::now();
            let window_active = window.is_window_active();
            let bounds = window.bounds();
            let window_width_px = bounds.size.width.as_f32();
            let window_height_px = bounds.size.height.as_f32();
            let _ = weak_view.update(cx, |view, cx| {
                view.finish_benchmark_first_frame(
                    presented_at,
                    window_active,
                    window_width_px,
                    window_height_px,
                    window,
                    cx,
                );
            });
        });
    }

    /// 记录首帧已经呈现并继续等待搜索结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param presented_at 下一帧回调执行时刻
    /// @param window_active 回调时窗口是否处于系统激活状态
    /// @param window_width_px 回调时窗口宽度
    /// @param window_height_px 回调时窗口高度
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn finish_benchmark_first_frame(
        &mut self,
        presented_at: Instant,
        window_active: bool,
        window_width_px: f32,
        window_height_px: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(metrics) = self.benchmark.as_mut().and_then(|state| {
            state.record_first_frame_presented(
                presented_at,
                window_active,
                window_width_px,
                window_height_px,
            )
        }) else {
            return;
        };
        emit_native_benchmark_first_frame(&metrics);
        if !self.runtime.view().quick_picker_visible {
            self.fail_benchmark("quick_picker_not_visible");
            return;
        }
        if self.runtime.view().ui.picker.results.is_empty() {
            return;
        }
        if self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.mark_search_ready())
            && self.start_benchmark_scroll(window, cx)
        {
            cx.notify();
        }
    }

    /// 在搜索结果就绪后派发首步 ArrowDown 并安排呈现确认
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    /// @return 已派发首步滚动时返回 `true`
    fn start_benchmark_scroll(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.runtime.view().quick_picker_visible
            || self.runtime.view().ui.picker.results.is_empty()
            || !self
                .benchmark
                .as_ref()
                .is_some_and(|state| state.ready_to_start_scroll())
        {
            return false;
        }
        let focus_before = picker_result_focus_index(self.runtime.view());
        let dispatched_at = Instant::now();
        if !self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.begin_scroll(dispatched_at, focus_before))
        {
            return false;
        }
        self.dispatch_input(ShellInput::Key(crate::KeyInput::ArrowDown));
        self.schedule_benchmark_scroll_callback(window, cx);
        true
    }

    /// 安排下一帧回调确认本次滚动帧已经呈现
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn schedule_benchmark_scroll_callback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let weak_view = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            let presented_at = Instant::now();
            let _ = weak_view.update(cx, |view, cx| {
                view.finish_benchmark_scroll_frame(presented_at, window, cx);
            });
        });
    }

    /// 在滚动帧呈现回调中立即派发下一步或关闭选择器
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param presented_at 下一帧回调执行时刻
    /// @param window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn finish_benchmark_scroll_frame(
        &mut self,
        presented_at: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(progress) = self
            .benchmark
            .as_mut()
            .and_then(|state| state.complete_scroll_frame(presented_at))
        else {
            return;
        };
        match progress {
            NativeBenchmarkScrollProgress::DispatchNext(_) => {
                let dispatched_at = Instant::now();
                if !self
                    .benchmark
                    .as_mut()
                    .is_some_and(|state| state.mark_scroll_dispatched(dispatched_at))
                {
                    return;
                }
                self.dispatch_input(ShellInput::Key(crate::KeyInput::ArrowDown));
                self.schedule_benchmark_scroll_callback(window, cx);
                cx.notify();
            }
            NativeBenchmarkScrollProgress::Complete => {
                let summary = self
                    .benchmark
                    .as_ref()
                    .and_then(|state| state.scroll_summary());
                let focus_before = self
                    .benchmark
                    .as_ref()
                    .and_then(|state| state.scroll_focus_before());
                let focus_after = picker_result_focus_index(self.runtime.view());
                let Some(summary) = summary else {
                    self.fail_benchmark("scroll_metrics_unavailable");
                    return;
                };
                emit_native_benchmark_scroll_summary(&summary);
                if !scroll_focus_advanced(focus_before, focus_after) {
                    self.fail_benchmark("scroll_focus_not_advanced");
                    return;
                }
                let escaped_at = Instant::now();
                if !self
                    .benchmark
                    .as_mut()
                    .is_some_and(|state| state.mark_escape_dispatched(escaped_at))
                {
                    return;
                }
                self.dispatch_input(ShellInput::Escape);
                cx.notify();
            }
        }
    }

    /// 在真实窗口失活后确认 Quick Picker 已经隐藏并进入空闲阶段
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param window_active 当前 GPUI 窗口是否仍处于系统激活状态
    fn observe_benchmark_window_active(&mut self, window_active: bool) {
        let view = self.runtime.view();
        let window_hidden =
            !view.quick_picker_visible && !view.library_visible && !view.settings_visible;
        if !window_hidden || window_active {
            return;
        }
        let now = Instant::now();
        if self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.confirm_window_hidden(now))
        {
            emit_native_benchmark_idle_ready();
        }
    }

    /// 推进性能采样的超时、空闲完成与搜索就绪判断
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param now 当前轮询时刻
    /// @return 搜索结果刚刚就绪并需要触发 render 时返回 `true`
    fn poll_benchmark_lifecycle(&mut self, now: Instant) -> bool {
        let timeout = self
            .benchmark
            .as_ref()
            .and_then(|state| state.timeout_code(now));
        if let Some(code) = timeout {
            self.fail_benchmark(code);
            return false;
        }
        if self
            .benchmark
            .as_ref()
            .is_some_and(|state| state.idle_completed(now))
        {
            self.complete_benchmark();
            return false;
        }
        let picker_ready = self.runtime.view().quick_picker_visible
            && !self.runtime.view().ui.picker.results.is_empty();
        picker_ready
            && self
                .benchmark
                .as_mut()
                .is_some_and(|state| state.mark_search_ready())
    }

    /// 输出稳定失败结果并通过托盘退出命令结束宿主
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param code 稳定错误码
    fn fail_benchmark(&mut self, code: &'static str) {
        if !self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.fail(code))
        {
            return;
        }
        emit_native_benchmark_failure(code);
        let _ = self
            .runtime
            .dispatch(ResidentEvent::Tray(TrayCommand::Quit));
        self.processed_events += 1;
        self.rebuild_root();
    }

    /// 输出正常完成结果并通过托盘退出命令结束宿主
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    fn complete_benchmark(&mut self) {
        if !self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.complete())
        {
            return;
        }
        emit_native_benchmark_completed();
        let _ = self
            .runtime
            .dispatch(ResidentEvent::Tray(TrayCommand::Quit));
        self.processed_events += 1;
        self.rebuild_root();
    }

    /// 启动驱动常驻事件轮询与重绘的后台任务
    ///
    /// @param cx 视图上下文，用于派发定时轮询并通知重绘
    fn start_event_pump(&mut self, cx: &mut Context<Self>) {
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
                // 驱动请求通过不借用实体的独立句柄取得，平台主循环必须在全部 GPUI 借用之外运行
                let drive_request =
                    match this.update(cx, |view, _| view.pending_foreground_restore_drive()) {
                        Ok(request) => request,
                        Err(_) => break,
                    };
                let drive_result = drive_request.map(|request| {
                    let generation = request.generation();
                    (generation, request.drive())
                });
                let Some(outcome) = this
                    .update(cx, |view, cx| {
                        view.apply_foreground_restore_drive_result(drive_result);
                        let outcome = view.poll_events();
                        // 只在快照真正变化时请求重绘，空闲轮询不产生额外帧
                        if outcome.changed {
                            cx.notify();
                        }
                        outcome
                    })
                    .ok()
                else {
                    break;
                };

                let benchmark_window_active = cx.update(|app| {
                    if !outcome.running {
                        app.quit();
                        None
                    } else {
                        match outcome.window_action {
                            HostWindowAction::Activate => {
                                app.activate(true);
                                // 初始窗口可能隐藏，且逻辑可见时窗口也可能失焦，因此每次显式唤起都重新激活
                                let _ = window_handle
                                    .update(&mut *app, |_, window, _| window.activate_window());
                            }
                            HostWindowAction::Hide => {
                                app.hide();
                            }
                            HostWindowAction::None => {}
                        }
                        if outcome.benchmark_window_active_check {
                            window_handle
                                .update(&mut *app, |_, window, _| window.is_window_active())
                                .ok()
                        } else {
                            None
                        }
                    }
                });
                if let Some(window_active) = benchmark_window_active {
                    let _ = this.update(cx, |view, _| {
                        view.observe_benchmark_window_active(window_active);
                    });
                }
                if !outcome.running {
                    break;
                }
            }
        })
        .detach();
    }

    /// 返回当前挂起原前台恢复对应的顶层主循环驱动请求
    ///
    /// @return 存在挂起恢复且端口需要驱动主循环时返回请求，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn pending_foreground_restore_drive(&self) -> Option<RuntimeForegroundRestoreDrive> {
        self.runtime.pending_foreground_restore_drive()
    }

    /// 记录顶层主循环驱动结果并同步失败事件
    ///
    /// @param drive_result 驱动请求代次与驱动结果；没有执行驱动时为 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn apply_foreground_restore_drive_result(
        &mut self,
        drive_result: Option<(u64, Result<(), PortError>)>,
    ) {
        let Some((generation, result)) = drive_result else {
            return;
        };
        if let Some(events) = self
            .runtime
            .apply_foreground_restore_drive_result(generation, result)
        {
            self.processed_events += 1;
            self.track_runtime_outcome_events(&events, true);
        }
    }

    /// 根据异步或同步后端的最终结果更新失焦关闭守卫
    ///
    /// 同步后端沿用完整事件序列语义；异步后端在自动粘贴仍挂起时保持抑制，只有最终
    /// 粘贴结果或恢复失败才能改变守卫，避免中途恢复阶段误关新窗口
    ///
    /// @param events 本次从后端取得的选择或恢复相关界面事件
    /// @param flow_resolved 异步后端的选择或前台恢复流程是否已在本轮结束
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    fn track_runtime_outcome_events(&mut self, events: &[UiEvent], flow_resolved: bool) {
        if !self.runtime.is_projection_driven() {
            self.activation_guard
                .track_pending_restore_resolution(events);
            return;
        }
        let has_pending_flow =
            self.runtime.has_pending_selection() || self.runtime.has_pending_foreground_restore();
        self.activation_guard.track_projection_outcome_events(
            events,
            flow_resolved,
            has_pending_flow,
        );
    }

    /// 轮询一次原生事件源并同步 GPUI 根视图快照
    ///
    /// @return 单次轮询的运行状态、窗口宿主动作与快照变化
    fn poll_events(&mut self) -> PollOutcome {
        let processed_before = self.processed_events;
        let pending_before_poll = self.runtime.has_pending_foreground_restore();
        let pending_flow_before_poll = pending_before_poll || self.runtime.has_pending_selection();
        let mut runtime_events = Vec::new();
        let mut explicit_wake = false;
        let benchmark_hotkey_at = Instant::now();
        if self
            .benchmark
            .as_mut()
            .is_some_and(|state| state.mark_hotkey_dispatched(benchmark_hotkey_at))
        {
            explicit_wake = true;
            runtime_events.extend(
                self.runtime
                    .dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey)),
            );
            self.processed_events += 1;
        }
        let hotkey_count = lumaclip_application::native_hotkey::drain_pressed_event_count();
        if hotkey_count > 0 {
            explicit_wake = true;
        }
        for _ in 0..hotkey_count {
            runtime_events.extend(
                self.runtime
                    .dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey)),
            );
            self.processed_events += 1;
        }

        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        let portal_hotkey_count =
            lumaclip_application::wayland::native::drain_portal_pressed_event_count();
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if portal_hotkey_count > 0 {
            explicit_wake = true;
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        for _ in 0..portal_hotkey_count {
            runtime_events.extend(
                self.runtime
                    .dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey)),
            );
            self.processed_events += 1;
        }

        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        for _ in 0..lumaclip_application::wayland::native::drain_portal_event_stream_failure_count()
        {
            runtime_events.extend(self.runtime.dispatch(ResidentEvent::Service(
                clipboard_domain::UiEvent::Error {
                    code: clipboard_domain::ErrorCode::WaylandPortalEventStream,
                },
            )));
            self.processed_events += 1;
        }

        #[cfg(feature = "native-tray")]
        for command in NativeTray::poll_commands() {
            if matches!(
                command,
                TrayCommand::OpenHistory
                    | TrayCommand::OpenLibrary
                    | TrayCommand::OpenSettings
                    | TrayCommand::CheckForUpdates
            ) {
                explicit_wake = true;
            }
            runtime_events.extend(self.runtime.dispatch(ResidentEvent::Tray(command)));
            self.processed_events += 1;
        }

        self.processed_events += self.runtime.dispatch_pending();
        runtime_events.extend(self.runtime.take_ui_events());
        let restore_events = self.runtime.poll_pending_foreground_restore();
        let restore_resolved = restore_events.is_some();
        if let Some(events) = restore_events {
            self.processed_events += 1;
            if self.runtime.is_projection_driven() {
                runtime_events.extend(events);
            } else {
                self.track_runtime_outcome_events(&events, true);
            }
        } else if pending_before_poll
            && !self.runtime.has_pending_foreground_restore()
            && (!self.runtime.is_projection_driven() || !self.runtime.has_pending_selection())
        {
            // 挂起恢复被界面切换、关闭自动粘贴或退出取消时清除不再需要的失焦抑制
            self.activation_guard.clear_restore_deactivation();
        }
        if self.runtime.is_projection_driven() {
            let pending_flow_after_poll = self.runtime.has_pending_foreground_restore()
                || self.runtime.has_pending_selection();
            let flow_resolved =
                restore_resolved || (pending_flow_before_poll && !pending_flow_after_poll);
            if !runtime_events.is_empty() || flow_resolved {
                self.track_runtime_outcome_events(&runtime_events, flow_resolved);
            }
        }
        let benchmark_changed = self.poll_benchmark_lifecycle(Instant::now());
        #[cfg(feature = "native-tray")]
        if let Some(tray) = self.tray.as_mut() {
            tray.set_locale(self.runtime.view().ui.locale);
            tray.set_capture_paused(self.runtime.view().capture_paused);
        }
        let thumbnail_revision = self.runtime.thumbnail_revision();
        let projection_revision = self.runtime.projection_revision();
        // 空闲轮询既没有新事件、投影也没有新缩略图时跳过快照重建，避免每 20 毫秒克隆全部历史与缩略图字节
        let changed = (if !runtime_snapshot_needs_rebuild(
            processed_before,
            self.processed_events,
            self.thumbnail_revision,
            thumbnail_revision,
            self.projection_revision,
            projection_revision,
        ) {
            false
        } else {
            self.thumbnail_revision = thumbnail_revision;
            self.projection_revision = projection_revision;
            let next_root = self.build_root();
            let changed = next_root != self.root;
            if changed {
                self.root = next_root;
            }
            changed
        }) || benchmark_changed;
        let benchmark_window_active_check = self
            .benchmark
            .as_ref()
            .is_some_and(|state| state.needs_window_active_check());
        let running = self.runtime.view().running;
        if !running {
            if let Some(sender) = self.report_sender.take() {
                let _ = sender.send(Ok(ResidentRuntimeReport {
                    processed_events: self.processed_events,
                    view: self.runtime.view().clone(),
                }));
            }
        }
        // 自动粘贴失败时服务已恢复原前台应用，即使 Quick Picker 逻辑可见也要重新激活窗口
        if self.runtime.take_host_wake_request() {
            explicit_wake = true;
        }
        let view = self.runtime.view();
        let visible = view.quick_picker_visible || view.library_visible || view.settings_visible;
        if explicit_wake {
            self.window_state.record_wake();
        }
        let window_action = if running {
            self.window_state.sync(visible)
        } else {
            HostWindowAction::None
        };
        if window_action != HostWindowAction::None {
            self.focus_sync.reset();
            self.list_scroll_sync.reset();
            self.finish_all_search_keyboard_editing();
        }
        PollOutcome {
            running,
            window_action,
            changed,
            benchmark_window_active_check,
        }
    }
}

impl EntityInputHandler for NativeResidentView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let field = self.active_search_field(window)?;
        let (text, normalized) = self.search_input(field).text_for_range_utf16(range_utf16);
        *adjusted_range = Some(normalized);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let field = self.active_search_field(window)?;
        let input = self.search_input(field);
        Some(UTF16Selection {
            range: input.selected_range_utf16(),
            reversed: input.selection_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        let field = self.active_search_field(window)?;
        self.search_input(field).marked_range_utf16()
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.active_search_field(window) else {
            return;
        };
        let focus_handle = self.search_focus_handle(field).clone();
        if self.search_input_mut(field).unmark_text() {
            window.notify_text_input_changed(&focus_handle);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.active_search_field(window) else {
            return;
        };
        self.replace_search_text(field, range_utf16, text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.active_search_field(window) else {
            return;
        };
        self.replace_and_mark_search_text(
            field,
            range_utf16,
            new_text,
            new_selected_range,
            window,
            cx,
        );
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let field = self.active_search_field(window)?;
        Some(search_cursor_bounds(
            element_bounds,
            self.search_input(field).text_length_utf16(),
            range_utf16,
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let field = self.active_search_field(window)?;
        let bounds = self.search_bounds.get()?;
        let local = bounds.localize(&point)?;
        let width = bounds.size.width.as_f32().max(1.0);
        let padding = 8.0_f32.min(width / 4.0);
        let x = (local.x.as_f32() - padding).max(0.0);
        let text_length = self.search_input(field).text_length_utf16();
        Some(((x / 8.0).round() as usize).min(text_length))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.active_search_field(window) else {
            return;
        };
        let focus_handle = self.search_focus_handle(field).clone();
        self.search_input_mut(field)
            .set_selected_range_utf16(range_utf16);
        window.notify_text_selection_changed(&focus_handle);
        cx.notify();
    }

    fn text_length_utf16(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
        let field = self.active_search_field(window)?;
        Some(self.search_input(field).text_length_utf16())
    }

    fn accepts_text_input(&self, window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.active_search_field(window).is_some()
    }
}

impl Render for NativeResidentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_entered_at = Instant::now();
        self.observe_benchmark_first_frame(render_entered_at, window, cx);
        if self
            .benchmark
            .as_ref()
            .is_some_and(|state| state.ready_to_start_scroll())
        {
            let _ = self.start_benchmark_scroll(window, cx);
        }
        self.sync_search_inputs();
        // 用户选择减少动效时同步到 GPUI 全局策略，非必要的过渡与动画会被渲染为静态状态
        cx.set_reduce_motion(self.runtime.view().ui.motion.reduced);
        // 首帧渲染同步当前外观；空闲期间的切换由外观观察器回调触发重建重绘
        self.sync_window_appearance(window.appearance());
        self.sync_result_scroll();
        // 页面打开或 FocusTarget 变化时把真实键盘与辅助功能焦点同步到对应控件句柄
        let target_slot = focus_slot_for_view(self.runtime.view(), SETTINGS_ACTIONS.len());
        let previous_slot = self.focus_sync.applied;
        if self.focus_sync.needs_sync(target_slot) {
            if let Some(previous_slot) = previous_slot {
                self.finish_search_keyboard_editing_for_slot(previous_slot, window);
            }
            self.focus_handles.handle(target_slot).focus(window, cx);
        }
        let ignored_count = self.root.settings.ignored_source_apps.len();
        while self.focus_handles.settings_unignore_source_apps.len() < ignored_count {
            self.focus_handles
                .settings_unignore_source_apps
                .push(cx.focus_handle());
        }
        self.focus_handles
            .settings_unignore_source_apps
            .truncate(ignored_count);
        let content = match self.root.surface {
            UiSurface::QuickPicker => self.quick_picker_element(window, cx),
            UiSurface::Library => self.library_element(window, cx),
            UiSurface::Settings => self.settings_element(window, cx),
        };
        // 页面切换只做一次克制的淡入，减少动效策略下时长归零并由 GPUI 直接渲染终态
        let transition_id = format!("lumaclip-surface-transition-{:?}", self.root.surface);
        let transition = Animation::new(Duration::from_millis(u64::from(
            self.runtime.view().ui.motion.transition_ms(),
        )));
        div()
            .size_full()
            .track_focus(&self.focus_handles.root)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(div().size_full().child(content).with_animation(
                transition_id,
                transition,
                |panel, delta| panel.opacity(delta),
            ))
    }
}

/// 启动真实 GPUI 常驻窗口宿主，并接入统一的 `ResidentRuntime` 事件循环
///
/// 外部平台线程通过 `ResidentRuntimeHandle` 投递事件；GPUI 主线程负责轮询
/// 全局快捷键、托盘菜单并驱动窗口显示状态，窗口初始隐藏，Quick Picker、Library
/// 或 Settings 打开时由应用线程激活
///
/// @param runtime 已组装的常驻事件循环
/// @return 托盘退出后返回常驻循环的处理报告，窗口创建失败时返回稳定脱敏错误
/// @throws NativeHostStartupError 窗口创建失败或宿主未报告就退出时返回
pub fn run_native_runtime(
    runtime: ResidentRuntime,
) -> Result<ResidentRuntimeReport, NativeHostStartupError> {
    run_native_runtime_with_benchmark(runtime, None)
}

/// 启动真实 GPUI 常驻窗口宿主，并按需启用原生性能采样
///
/// 未提供采样配置时与普通常驻模式完全一致；提供配置后会在真实生产栈上执行热键首帧、
/// 列表滚动与空闲资源采样流程，并在结束或失败时通过托盘退出命令正常停止宿主
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param runtime 已组装的常驻事件循环
/// @param benchmark 可选的性能采样配置
/// @return 托盘退出后返回常驻循环的处理报告，窗口创建失败时返回稳定脱敏错误
/// @throws NativeHostStartupError 窗口创建失败或宿主未报告就退出时返回
pub fn run_native_runtime_with_benchmark(
    runtime: ResidentRuntime,
    benchmark: Option<NativeBenchmarkConfig>,
) -> Result<ResidentRuntimeReport, NativeHostStartupError> {
    let initial_visible = {
        let view = runtime.view();
        view.quick_picker_visible || view.library_visible || view.settings_visible
    };
    run_native_host(|outcome_sender| {
        application().run(move |cx: &mut App| {
            let failure_sender = outcome_sender.clone();
            let window_task = cx.open_window(
                host_window_options(
                    initial_visible,
                    gpui::WindowBounds::centered(None, size(px(640.0), px(480.0)), cx),
                ),
                move |window, cx| {
                    let window_handle = window.window_handle();
                    let view = cx.new(|cx| {
                        NativeResidentView::new(
                            runtime,
                            outcome_sender,
                            window_handle,
                            benchmark,
                            cx,
                        )
                    });
                    view.update(cx, |view, cx| {
                        view.install_window_activation_observer(window, cx);
                        view.install_window_appearance_observer(window, cx);
                    });
                    let weak_view = view.downgrade();
                    // 拦截原生关闭：只隐藏常驻窗口并保持托盘与热键运行
                    window.on_window_should_close(cx, move |_window, cx| {
                        let Some(view) = weak_view.upgrade() else {
                            return true;
                        };
                        view.update(cx, |view, cx| view.intercept_native_close(cx));
                        cx.hide();
                        false
                    });
                    view
                },
            );
            cx.spawn(async move |cx| {
                let window_open_result = window_task.await;
                settle_native_window_open(window_open_result, &failure_sender, || {
                    cx.update(|app| app.quit());
                });
            })
            .detach();
        });
    })
}

/// 启动一个没有外部平台生产者的 GPUI 常驻壳
///
/// 该兼容入口保留给最小集成测试；实际桌面二进制应创建 `ResidentRuntime` 并持有
/// `ResidentRuntimeHandle`，以便接入剪切板监听线程
///
/// @param shell 已组装的常驻壳
/// @return 托盘退出后返回常驻循环的处理报告
/// @throws NativeHostStartupError 窗口创建失败或宿主未报告就退出时返回
pub fn run_native(
    shell: GpuiResidentShell,
) -> Result<ResidentRuntimeReport, NativeHostStartupError> {
    let (runtime, _handle) = ResidentRuntime::channel(shell);
    run_native_runtime(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Localizer, PointerInput};
    use lumaclip_application::{
        fakes::{
            FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey,
            FakeHistory,
        },
        ApplicationService,
    };

    /// 验证采样配置默认值与全部边界值
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn native_benchmark_config_uses_defaults_and_accepts_bounds() {
        let defaults = NativeBenchmarkConfig::from_values(None, None, None, None)
            .expect("未设置环境变量时应使用默认配置");
        assert_eq!(defaults, NativeBenchmarkConfig::default());
        assert_eq!(defaults.records, 200);
        assert_eq!(defaults.scroll_steps, 60);
        assert_eq!(defaults.idle_ms, 1500);
        assert_eq!(defaults.startup_delay_ms, 250);

        let minimum =
            NativeBenchmarkConfig::from_values(Some("1"), Some("1"), Some("0"), Some("0"))
                .expect("最小边界值应被接受");
        assert_eq!(
            minimum,
            NativeBenchmarkConfig {
                records: 1,
                scroll_steps: 1,
                idle_ms: 0,
                startup_delay_ms: 0,
            }
        );

        let maximum = NativeBenchmarkConfig::from_values(
            Some("10000"),
            Some("1000"),
            Some("60000"),
            Some("5000"),
        )
        .expect("最大边界值应被接受");
        assert_eq!(
            maximum,
            NativeBenchmarkConfig {
                records: 10_000,
                scroll_steps: 1000,
                idle_ms: 60000,
                startup_delay_ms: 5000,
            }
        );
    }

    /// 验证采样配置拒绝非法值和越界值
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn native_benchmark_config_rejects_invalid_values() {
        let records = NativeBenchmarkConfig::from_values(Some("0"), None, None, None)
            .expect_err("零记录应被拒绝");
        assert!(records
            .to_string()
            .contains("LUMACLIP_NATIVE_BENCHMARK_RECORDS"));
        assert!(records.to_string().contains("1..=10000"));

        let records_over_max = NativeBenchmarkConfig::from_values(Some("10001"), None, None, None)
            .expect_err("记录数超过上限应被拒绝");
        assert!(records_over_max
            .to_string()
            .contains("LUMACLIP_NATIVE_BENCHMARK_RECORDS"));
        assert!(records_over_max.to_string().contains("1..=10000"));

        let scroll = NativeBenchmarkConfig::from_values(None, Some("1001"), None, None)
            .expect_err("滚动步数越界应被拒绝");
        assert!(scroll
            .to_string()
            .contains("LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS"));
        assert!(scroll.to_string().contains("1..=1000"));

        let idle = NativeBenchmarkConfig::from_values(None, None, Some("60001"), None)
            .expect_err("空闲等待越界应被拒绝");
        assert!(idle
            .to_string()
            .contains("LUMACLIP_NATIVE_BENCHMARK_IDLE_MS"));
        assert!(idle.to_string().contains("0..=60000"));

        let delay = NativeBenchmarkConfig::from_values(None, None, None, Some("5001"))
            .expect_err("启动延迟越界应被拒绝");
        assert!(delay
            .to_string()
            .contains("LUMACLIP_NATIVE_BENCHMARK_STARTUP_DELAY_MS"));
        assert!(delay.to_string().contains("0..=5000"));

        let non_numeric = NativeBenchmarkConfig::from_values(Some("abc"), None, None, None)
            .expect_err("非整数应被拒绝");
        assert!(non_numeric
            .to_string()
            .contains("LUMACLIP_NATIVE_BENCHMARK_RECORDS"));
        assert!(non_numeric.to_string().contains("1..=10000"));
    }

    /// 验证滚动耗时分位数与汇总统计
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn native_benchmark_percentiles_and_summary_are_stable() {
        assert_eq!(benchmark_percentile_ms(&mut [], 50), None);

        let mut samples = [40.0, 10.0, 30.0, 20.0];
        assert_eq!(benchmark_percentile_ms(&mut samples, 50), Some(20.0));
        assert_eq!(benchmark_percentile_ms(&mut samples, 95), Some(40.0));

        let summary = benchmark_scroll_summary(&samples).expect("非空样本应有汇总");
        assert_eq!(summary.count, 4);
        assert_eq!(summary.p50_ms, 20.0);
        assert_eq!(summary.p95_ms, 40.0);
        assert_eq!(summary.max_ms, 40.0);
        assert_eq!(summary.min_ms, 10.0);

        let mut twenty = (1..=20).map(|value| value as f64).collect::<Vec<_>>();
        assert_eq!(benchmark_percentile_ms(&mut twenty, 95), Some(19.0));
    }

    /// 验证采样状态机按顺序完成全部阶段
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn native_benchmark_state_machine_completes() {
        let start = Instant::now();
        let config = NativeBenchmarkConfig {
            records: 3,
            scroll_steps: 2,
            idle_ms: 50,
            startup_delay_ms: 5,
        };
        let mut state = NativeBenchmarkState::new(config, start);
        assert_eq!(state.phase, NativeBenchmarkPhase::WaitingStartup);
        assert!(!state.hotkey_due(start + Duration::from_millis(4)));
        assert!(state.hotkey_due(start + Duration::from_millis(5)));

        let hotkey_at = start + Duration::from_millis(5);
        assert!(state.mark_hotkey_dispatched(hotkey_at));
        assert!(!state.mark_hotkey_dispatched(hotkey_at + Duration::from_millis(1)));

        let render_ms = state
            .record_first_frame_render(hotkey_at + Duration::from_millis(2))
            .expect("首帧 render 应被记录");
        assert!((render_ms - 2.0).abs() < 1e-9);

        let presented_at = hotkey_at + Duration::from_millis(4);
        let first_frame = state
            .record_first_frame_presented(presented_at, true, 640.0, 480.0)
            .expect("首帧呈现回调应被记录");
        assert!((first_frame.render_ms - 2.0).abs() < 1e-9);
        assert!((first_frame.presented_ms - 4.0).abs() < 1e-9);
        assert!(first_frame.window_active);
        assert_eq!(first_frame.window_width_px, 640.0);
        assert_eq!(first_frame.window_height_px, 480.0);

        assert!(state.mark_search_ready());
        assert!(state.ready_to_start_scroll());
        assert!(state.begin_scroll(presented_at + Duration::from_millis(1), None));
        assert_eq!(
            state.complete_scroll_frame(presented_at + Duration::from_millis(4)),
            Some(NativeBenchmarkScrollProgress::DispatchNext(1))
        );
        assert!(state.mark_scroll_dispatched(presented_at + Duration::from_millis(4)));
        assert_eq!(
            state.complete_scroll_frame(presented_at + Duration::from_millis(7)),
            Some(NativeBenchmarkScrollProgress::Complete)
        );

        let summary = state.scroll_summary().expect("滚动完成应有汇总");
        assert_eq!(summary.count, 2);
        assert!((summary.p50_ms - 3.0).abs() < 1e-9);
        assert!((summary.p95_ms - 3.0).abs() < 1e-9);

        assert!(state.mark_escape_dispatched(presented_at + Duration::from_millis(7)));
        assert!(state.needs_window_active_check());
        let hidden_at = presented_at + Duration::from_millis(8);
        assert!(state.confirm_window_hidden(hidden_at));
        assert!(!state.idle_completed(hidden_at + Duration::from_millis(49)));
        assert!(state.idle_completed(hidden_at + Duration::from_millis(50)));
        assert!(state.complete());
        assert_eq!(state.phase, NativeBenchmarkPhase::Completed);
    }

    /// 验证首帧、搜索、滚动和窗口隐藏阶段均会稳定超时
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn native_benchmark_state_machine_reports_stage_timeouts() {
        let start = Instant::now();
        let config = NativeBenchmarkConfig {
            records: 3,
            scroll_steps: 1,
            idle_ms: 10,
            startup_delay_ms: 0,
        };

        let mut first_render = NativeBenchmarkState::new(config, start);
        assert!(first_render.mark_hotkey_dispatched(start));
        assert_eq!(
            first_render.timeout_code(start + Duration::from_secs(10)),
            Some("first_frame_render_timeout")
        );

        let mut first_presented = NativeBenchmarkState::new(config, start);
        assert!(first_presented.mark_hotkey_dispatched(start));
        assert!(first_presented
            .record_first_frame_render(start + Duration::from_millis(1))
            .is_some());
        assert_eq!(
            first_presented.timeout_code(start + Duration::from_secs(10)),
            Some("first_frame_present_timeout")
        );

        let mut search = NativeBenchmarkState::new(config, start);
        assert!(search.mark_hotkey_dispatched(start));
        assert!(search
            .record_first_frame_render(start + Duration::from_millis(1))
            .is_some());
        let presented_at = start + Duration::from_millis(2);
        assert!(search
            .record_first_frame_presented(presented_at, true, 640.0, 480.0)
            .is_some());
        assert_eq!(
            search.timeout_code(presented_at + Duration::from_secs(10)),
            Some("search_ready_timeout")
        );

        let mut scroll = NativeBenchmarkState::new(config, start);
        assert!(scroll.mark_hotkey_dispatched(start));
        assert!(scroll
            .record_first_frame_render(start + Duration::from_millis(1))
            .is_some());
        assert!(scroll
            .record_first_frame_presented(presented_at, true, 640.0, 480.0)
            .is_some());
        assert!(scroll.mark_search_ready());
        let scroll_at = presented_at + Duration::from_millis(1);
        assert!(scroll.begin_scroll(scroll_at, None));
        assert_eq!(
            scroll.timeout_code(scroll_at + Duration::from_secs(5)),
            Some("scroll_frame_timeout")
        );

        let mut hidden = NativeBenchmarkState::new(config, start);
        assert!(hidden.mark_hotkey_dispatched(start));
        assert!(hidden
            .record_first_frame_render(start + Duration::from_millis(1))
            .is_some());
        assert!(hidden
            .record_first_frame_presented(presented_at, true, 640.0, 480.0)
            .is_some());
        assert!(hidden.mark_search_ready());
        assert!(hidden.begin_scroll(scroll_at, None));
        assert_eq!(
            hidden.complete_scroll_frame(scroll_at + Duration::from_millis(1)),
            Some(NativeBenchmarkScrollProgress::Complete)
        );
        let escaped_at = scroll_at + Duration::from_millis(1);
        assert!(hidden.mark_escape_dispatched(escaped_at));
        assert_eq!(
            hidden.timeout_code(escaped_at + Duration::from_secs(5)),
            Some("window_hidden_timeout")
        );
    }

    /// 验证滚动焦点前进判定拒绝未移动的焦点
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn native_benchmark_requires_result_focus_to_advance() {
        assert!(scroll_focus_advanced(None, Some(0)));
        assert!(scroll_focus_advanced(Some(1), Some(2)));
        assert!(!scroll_focus_advanced(Some(2), Some(2)));
        assert!(!scroll_focus_advanced(Some(3), Some(2)));
        assert!(!scroll_focus_advanced(None, None));
    }

    /// 投影修订变化必须触发原生快照重建，空闲状态则跳过多余克隆
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn runtime_snapshot_rebuild_tracks_projection_and_thumbnail_revisions() {
        assert!(!runtime_snapshot_needs_rebuild(4, 4, 2, 2, 7, 7));
        assert!(runtime_snapshot_needs_rebuild(4, 5, 2, 2, 7, 7));
        assert!(runtime_snapshot_needs_rebuild(4, 4, 2, 3, 7, 7));
        assert!(runtime_snapshot_needs_rebuild(4, 4, 2, 2, 7, 8));
    }

    /// 自动粘贴失败后的失焦保护必须保留到下一次窗口失焦或重新激活
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn projection_outcome_guard_waits_for_deactivation_after_paste_failure() {
        let mut guard = PickerActivationGuard::default();
        guard.arm_restore_deactivation();
        guard.track_projection_outcome_events(
            &[UiEvent::PasteFailed {
                id: 1,
                reason: clipboard_domain::PasteFailureReason::AutoPasteFailed,
            }],
            true,
            false,
        );

        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );
    }

    /// 空闲轮询不得提前清除失焦保护，流程正常结束或恢复失败才可清除
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn projection_outcome_guard_clears_only_when_flow_resolves_or_restore_fails() {
        let mut idle_guard = PickerActivationGuard::default();
        idle_guard.arm_restore_deactivation();
        idle_guard.track_projection_outcome_events(&[], false, false);
        assert_eq!(
            idle_guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );

        let mut resolved_guard = PickerActivationGuard::default();
        resolved_guard.arm_restore_deactivation();
        resolved_guard.track_projection_outcome_events(&[], true, false);
        assert_eq!(
            resolved_guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let mut failed_guard = PickerActivationGuard::default();
        failed_guard.arm_restore_deactivation();
        failed_guard.track_projection_outcome_events(
            &[UiEvent::Error {
                code: clipboard_domain::ErrorCode::ForegroundRestoreFailed,
            }],
            true,
            false,
        );
        assert_eq!(
            failed_guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let mut restore_and_paste_failed_guard = PickerActivationGuard::default();
        restore_and_paste_failed_guard.arm_restore_deactivation();
        restore_and_paste_failed_guard.track_projection_outcome_events(
            &[
                UiEvent::Error {
                    code: clipboard_domain::ErrorCode::ForegroundRestoreFailed,
                },
                UiEvent::PasteFailed {
                    id: 1,
                    reason: clipboard_domain::PasteFailureReason::ForegroundRestoreFailed,
                },
            ],
            false,
            true,
        );
        assert_eq!(
            restore_and_paste_failed_guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );
    }

    /// 验证可激活控件只响应标准指针点击，并把键盘点击留给根节点统一处理
    #[test]
    fn click_activation_accepts_pointer_clicks_and_defers_keyboard_clicks() {
        let left_click = gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
            down: gpui::MouseDownEvent {
                button: gpui::MouseButton::Left,
                ..Default::default()
            },
            up: gpui::MouseUpEvent {
                button: gpui::MouseButton::Left,
                ..Default::default()
            },
        });
        let right_click = gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
            down: gpui::MouseDownEvent {
                button: gpui::MouseButton::Right,
                ..Default::default()
            },
            up: gpui::MouseUpEvent {
                button: gpui::MouseButton::Right,
                ..Default::default()
            },
        });
        let keyboard_enter = gpui::ClickEvent::Keyboard(gpui::KeyboardClickEvent {
            button: gpui::KeyboardButton::Enter,
            bounds: Bounds::default(),
        });
        let keyboard_space = gpui::ClickEvent::Keyboard(gpui::KeyboardClickEvent {
            button: gpui::KeyboardButton::Space,
            bounds: Bounds::default(),
        });

        assert!(click_activates_control(&left_click));
        assert!(!click_activates_control(&right_click));
        assert!(!click_activates_control(&keyboard_enter));
        assert!(!click_activates_control(&keyboard_space));
    }

    /// 验证快速选择器初始为搜索焦点且结果为空
    #[test]
    fn quick_picker_starts_with_search_focus_and_empty_state() {
        let picker = QuickPickerRoot::new(true, true);

        assert!(picker.is_visible());
        assert!(picker.is_empty());
        assert_eq!(picker.search_text(), "");
        assert_eq!(picker.result_count(), 0);
        assert_eq!(picker.focused(), FocusTarget::Search);
    }

    /// Library 预览面跟随结果或行级维护动作焦点，焦点在搜索框时不应猜条目
    #[test]
    fn library_preview_follows_result_focus_only() {
        let records = clipboard_domain::fixtures::generate_records(3);
        let selected = records[1].clone();

        assert_eq!(
            focused_library_record(&records, FocusTarget::Result(1)).map(|record| record.id),
            Some(selected.id)
        );
        assert_eq!(
            focused_library_record(
                &records,
                FocusTarget::LibraryAction(LibraryActionTarget::TogglePinned { index: 1 })
            )
            .map(|record| record.id),
            Some(selected.id)
        );
        assert!(focused_library_record(&records, FocusTarget::Search).is_none());
        assert!(focused_library_record(&records, FocusTarget::Result(9)).is_none());
        assert!(focused_library_record(
            &records,
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
        )
        .is_none());
    }

    /// 验证三个界面路由彼此独立
    #[test]
    fn surface_routes_are_explicit() {
        assert_ne!(UiSurface::QuickPicker, UiSurface::Library);
        assert_ne!(UiSurface::Library, UiSurface::Settings);
        assert_ne!(UiSurface::Settings, UiSurface::QuickPicker);
    }

    /// 验证显式唤起在逻辑可见状态未变化时仍要求重新激活窗口
    #[test]
    fn host_window_reactivates_when_already_visible_and_explicitly_woken() {
        let mut state = NativeWindowHostState::new(true);

        assert_eq!(state.sync(true), HostWindowAction::None);
        state.record_wake();
        assert_eq!(state.sync(true), HostWindowAction::Activate);
        assert_eq!(state.sync(true), HostWindowAction::None);
    }

    /// 验证 Esc 隐藏后的下一次显式唤起会重新激活已隐藏窗口
    #[test]
    fn host_window_hides_and_reactivates_on_next_wake() {
        let mut state = NativeWindowHostState::new(false);

        assert_eq!(state.sync(false), HostWindowAction::None);
        state.record_wake();
        assert_eq!(state.sync(true), HostWindowAction::Activate);
        assert_eq!(state.sync(false), HostWindowAction::Hide);
        state.record_wake();
        assert_eq!(state.sync(true), HostWindowAction::Activate);
    }

    /// 验证原生关闭拦截只隐藏窗口，且后续托盘或热键仍可恢复窗口
    #[test]
    fn host_window_intercepted_close_hides_and_stays_restorable() {
        let mut state = NativeWindowHostState::new(true);

        assert_eq!(state.record_intercepted_close(), HostWindowAction::Hide);
        assert_eq!(state.sync(false), HostWindowAction::None);
        state.record_wake();
        assert_eq!(state.sync(true), HostWindowAction::Activate);
    }

    /// 验证唤起请求被服务层拒绝且没有页面可见时不会显示隐藏窗口
    #[test]
    fn host_window_does_not_open_when_wake_leaves_all_surfaces_hidden() {
        let mut state = NativeWindowHostState::new(false);

        state.record_wake();
        assert_eq!(state.sync(false), HostWindowAction::None);
    }

    /// 验证已显示窗口在显式唤醒同轮变为隐藏时仍执行隐藏
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn host_window_hides_when_visibility_drops_with_pending_wake() {
        let mut state = NativeWindowHostState::new(false);

        state.record_wake();
        assert_eq!(state.sync(true), HostWindowAction::Activate);
        state.record_wake();
        assert_eq!(state.sync(false), HostWindowAction::Hide);
        assert_eq!(state.sync(false), HostWindowAction::None);
    }

    /// 验证自动粘贴失败请求的显式唤醒会在 Quick Picker 仍可见时重新激活窗口
    #[test]
    fn paste_failure_requests_host_reactivation_while_picker_stays_visible() {
        let record = clipboard_domain::fixtures::generate_records(1)
            .into_iter()
            .next()
            .expect("夹具应生成一条历史记录");
        let service = ApplicationService::new(
            FakeHistory::with_record(record),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::failing("auto_paste_failed", "权限不足"),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let (mut runtime, _handle) = ResidentRuntime::channel(shell);
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
        runtime.dispatch(ResidentEvent::Input(ShellInput::Key(
            crate::KeyInput::ArrowDown,
        )));

        // 模拟原生窗口当前已经显示 Quick Picker，仅比较 visible 布尔不会触发重新激活
        let mut host = NativeWindowHostState::new(true);
        assert_eq!(host.sync(true), HostWindowAction::None);

        let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(
            crate::KeyInput::Enter,
        )));
        assert!(events
            .iter()
            .any(|event| matches!(event, clipboard_domain::UiEvent::PasteFailed { .. })));
        assert!(runtime.view().quick_picker_visible);
        let visible = {
            let view = runtime.view();
            view.quick_picker_visible || view.library_visible || view.settings_visible
        };
        if runtime.take_host_wake_request() {
            host.record_wake();
        }
        assert_eq!(host.sync(visible), HostWindowAction::Activate);
        assert_eq!(host.sync(visible), HostWindowAction::None);
        assert!(!runtime.take_host_wake_request());
    }

    /// 验证创建的常驻窗口采用浮动工具窗口并禁用 GPUI 0.3.0 无法恢复的原生最小化
    #[test]
    fn host_window_options_use_tool_window_without_native_minimize() {
        let hidden =
            host_window_options(false, gpui::WindowBounds::Windowed(gpui::Bounds::default()));
        assert_eq!(hidden.kind, gpui::WindowKind::Floating);
        assert!(!hidden.is_minimizable);
        assert!(!hidden.show);
        assert!(!hidden.focus);

        let visible =
            host_window_options(true, gpui::WindowBounds::Windowed(gpui::Bounds::default()));
        assert!(visible.show);
        assert!(visible.focus);
    }

    /// 验证页面、焦点目标与设置索引会映射到独立焦点槽位
    #[test]
    fn focus_slot_maps_surfaces_and_focus_targets() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        let action_count = SETTINGS_ACTIONS.len();

        assert_eq!(
            focus_slot_for_view(shell.view(), action_count),
            FocusSlot::Root
        );

        shell.handle_tray(TrayCommand::OpenHistory);
        assert_eq!(
            focus_slot_for_view(shell.view(), action_count),
            FocusSlot::PickerSearch
        );

        let mut view = shell.view().clone();
        view.ui.picker.focused =
            FocusTarget::LibraryAction(LibraryActionTarget::TogglePinned { index: 0 });
        assert_eq!(focus_slot_for_view(&view, action_count), FocusSlot::Root);
        view.ui.picker.delete_undo_available = true;
        view.ui.picker.focused = FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete);
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::PickerUndoDelete
        );
        view.ui.picker.delete_undo_available = false;
        assert_eq!(focus_slot_for_view(&view, action_count), FocusSlot::Root);
        view.ui.picker.focused = FocusTarget::Result(2);
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::PickerList
        );
        view.ui.picker.focused = FocusTarget::Preview;
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::PickerPreview
        );

        view.quick_picker_visible = false;
        view.library_visible = true;
        view.ui.picker.focused = FocusTarget::Search;
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::LibrarySearch
        );
        view.ui.picker.focused = FocusTarget::Result(4);
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::LibraryList
        );
        view.ui.picker.focused = FocusTarget::Preview;
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::LibraryPreview
        );
        for action in [
            LibraryActionTarget::ToggleSelection { index: 2 },
            LibraryActionTarget::TogglePinned { index: 2 },
            LibraryActionTarget::DeleteResult { index: 2 },
            LibraryActionTarget::IgnoreSource { index: 2 },
            LibraryActionTarget::DeleteSelected,
            LibraryActionTarget::UndoDelete,
            LibraryActionTarget::ClearHistory,
            LibraryActionTarget::ClearAll,
            LibraryActionTarget::ConfirmClearAll,
            LibraryActionTarget::CancelClearAll,
            LibraryActionTarget::Close,
        ] {
            view.ui.picker.focused = FocusTarget::LibraryAction(action);
            assert_eq!(
                focus_slot_for_view(&view, action_count),
                FocusSlot::LibraryAction(action)
            );
        }

        view.library_visible = false;
        view.settings_visible = true;
        view.ui.settings_focus_index = 99;
        assert_eq!(
            focus_slot_for_view(&view, action_count),
            FocusSlot::SettingsButton(action_count - 1)
        );

        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(
            focus_slot_for_view(shell.view(), action_count),
            FocusSlot::LibrarySearch
        );
    }

    /// 验证 Library 维护动作各自绑定独立标准焦点句柄，行级动作复用同一语义句柄而非根回退
    #[test]
    fn library_maintenance_actions_bind_distinct_standard_focus_handles() {
        let mappings = [
            (
                LibraryActionTarget::ToggleSelection { index: 0 },
                FocusHandleSlot::LibraryRowSelection,
            ),
            (
                LibraryActionTarget::TogglePinned { index: 0 },
                FocusHandleSlot::LibraryRowPin,
            ),
            (
                LibraryActionTarget::DeleteResult { index: 0 },
                FocusHandleSlot::LibraryRowDelete,
            ),
            (
                LibraryActionTarget::IgnoreSource { index: 0 },
                FocusHandleSlot::LibraryRowIgnoreSource,
            ),
            (
                LibraryActionTarget::DeleteSelected,
                FocusHandleSlot::LibraryDeleteSelected,
            ),
            (
                LibraryActionTarget::UndoDelete,
                FocusHandleSlot::LibraryUndoDelete,
            ),
            (
                LibraryActionTarget::ClearHistory,
                FocusHandleSlot::LibraryClearHistory,
            ),
            (
                LibraryActionTarget::ClearAll,
                FocusHandleSlot::LibraryClearAll,
            ),
            (
                LibraryActionTarget::ConfirmClearAll,
                FocusHandleSlot::LibraryConfirmClearAll,
            ),
            (
                LibraryActionTarget::CancelClearAll,
                FocusHandleSlot::LibraryCancelClearAll,
            ),
            (LibraryActionTarget::Close, FocusHandleSlot::LibraryClose),
        ];
        let mut slots = Vec::new();

        for (action, expected) in mappings {
            let actual = FocusSlot::LibraryAction(action).handle_slot();
            assert_eq!(actual, expected);
            assert_ne!(actual, FocusHandleSlot::Root);
            slots.push(actual);
        }
        assert_eq!(slots.len(), 11);
        for (index, slot) in slots.iter().enumerate() {
            assert!(
                !slots[..index].contains(slot),
                "不同 Library 维护动作必须使用独立焦点句柄"
            );
        }
        assert_eq!(
            FocusSlot::LibraryAction(LibraryActionTarget::TogglePinned { index: 27 }).handle_slot(),
            FocusHandleSlot::LibraryRowPin,
            "虚拟列表切换活动行时应复用同一固定按钮句柄"
        );
    }

    /// 验证焦点同步只在槽位变化时触发，不在同一目标上反复抢占焦点
    #[test]
    fn focus_sync_runs_only_when_target_changes() {
        let mut state = FocusSyncState::default();

        assert!(state.needs_sync(FocusSlot::PickerSearch));
        assert!(!state.needs_sync(FocusSlot::PickerSearch));
        assert!(state.needs_sync(FocusSlot::PickerList));
        assert!(state.needs_sync(FocusSlot::Root));
        assert!(state.needs_sync(FocusSlot::LibrarySearch));

        state.reset();
        assert!(state.needs_sync(FocusSlot::LibrarySearch));
    }

    /// 验证可见页面的结果焦点会解析为对应列表滚动目标
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn focused_result_scroll_target_tracks_visible_results_only() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let records = clipboard_domain::fixtures::generate_records(6);
        let mut view = shell.view().clone();
        view.ui.picker.results = records.clone();
        view.library.results = records;
        view.ui.picker.focused = FocusTarget::Result(3);

        assert_eq!(focused_result_scroll_target(&view), None);

        view.quick_picker_visible = true;
        assert_eq!(
            focused_result_scroll_target(&view),
            Some(ResultScrollTarget {
                surface: UiSurface::QuickPicker,
                index: 3,
            })
        );
        view.ui.picker.focused = FocusTarget::Result(6);
        assert_eq!(focused_result_scroll_target(&view), None);
        view.ui.picker.focused = FocusTarget::Preview;
        assert_eq!(focused_result_scroll_target(&view), None);

        view.quick_picker_visible = false;
        view.library_visible = true;
        view.ui.picker.focused = FocusTarget::Result(5);
        assert_eq!(
            focused_result_scroll_target(&view),
            Some(ResultScrollTarget {
                surface: UiSurface::Library,
                index: 5,
            })
        );
        view.ui.picker.focused =
            FocusTarget::LibraryAction(LibraryActionTarget::DeleteResult { index: 5 });
        assert_eq!(
            focused_result_scroll_target(&view),
            Some(ResultScrollTarget {
                surface: UiSurface::Library,
                index: 5,
            })
        );
        view.ui.picker.focused = FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete);
        assert_eq!(focused_result_scroll_target(&view), None);
        view.ui.picker.focused = FocusTarget::Search;
        assert_eq!(focused_result_scroll_target(&view), None);

        view.library_visible = false;
        view.settings_visible = true;
        view.ui.picker.focused =
            FocusTarget::LibraryAction(LibraryActionTarget::TogglePinned { index: 5 });
        assert_eq!(focused_result_scroll_target(&view), None);
    }

    /// 验证列表滚动只在页面或焦点条目变化时请求一次
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn list_scroll_sync_requests_only_when_target_changes() {
        let mut state = ListScrollSyncState::default();
        let first = ResultScrollTarget {
            surface: UiSurface::QuickPicker,
            index: 2,
        };
        let second = ResultScrollTarget {
            surface: UiSurface::QuickPicker,
            index: 9,
        };
        let library = ResultScrollTarget {
            surface: UiSurface::Library,
            index: 2,
        };

        assert_eq!(state.next(None), None);
        assert_eq!(state.next(Some(first)), Some(first));
        assert_eq!(state.next(Some(first)), None);
        assert_eq!(state.next(Some(second)), Some(second));
        assert_eq!(state.next(None), None);
        assert_eq!(state.next(Some(second)), Some(second));
        assert_eq!(state.next(Some(library)), Some(library));

        state.reset();
        assert_eq!(state.next(Some(library)), Some(library));
    }

    /// 验证滚动请求只写入焦点所在页面的虚拟列表句柄
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn result_scroll_updates_only_the_target_list_handle() {
        let picker = UniformListScrollHandle::new();
        let library = UniformListScrollHandle::new();

        apply_result_scroll(
            &picker,
            &library,
            ResultScrollTarget {
                surface: UiSurface::QuickPicker,
                index: 12,
            },
        );

        let deferred = picker.0.borrow().deferred_scroll_to_item;
        assert_eq!(
            deferred.map(|item| (item.item_index, item.strategy)),
            Some((12, ScrollStrategy::Nearest))
        );
        assert!(library.0.borrow().deferred_scroll_to_item.is_none());

        apply_result_scroll(
            &picker,
            &library,
            ResultScrollTarget {
                surface: UiSurface::Library,
                index: 4,
            },
        );
        let deferred = library.0.borrow().deferred_scroll_to_item;
        assert_eq!(
            deferred.map(|item| (item.item_index, item.strategy)),
            Some((4, ScrollStrategy::Nearest))
        );
    }

    /// 验证键盘下移结果焦点后，快速选择器与 Library 都会生成对应滚动目标
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn keyboard_result_navigation_produces_scroll_targets() {
        let records = clipboard_domain::fixtures::generate_records(4);
        let service = ApplicationService::new(
            FakeHistory::with_records(records.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut picker = GpuiResidentShell::new(service);
        picker.handle_tray(TrayCommand::OpenHistory);
        assert_eq!(focused_result_scroll_target(picker.view()), None);
        picker.handle_input(ShellInput::Key(crate::KeyInput::ArrowDown));
        assert_eq!(
            focused_result_scroll_target(picker.view()),
            Some(ResultScrollTarget {
                surface: UiSurface::QuickPicker,
                index: 0,
            })
        );
        picker.handle_input(ShellInput::Key(crate::KeyInput::ArrowDown));
        assert_eq!(
            focused_result_scroll_target(picker.view()),
            Some(ResultScrollTarget {
                surface: UiSurface::QuickPicker,
                index: 1,
            })
        );

        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut library = GpuiResidentShell::new(service);
        library.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(focused_result_scroll_target(library.view()), None);
        library.handle_input(ShellInput::Key(crate::KeyInput::ArrowDown));
        assert_eq!(
            focused_result_scroll_target(library.view()),
            Some(ResultScrollTarget {
                surface: UiSurface::Library,
                index: 0,
            })
        );
        library.handle_input(ShellInput::Key(crate::KeyInput::ArrowDown));
        assert_eq!(
            focused_result_scroll_target(library.view()),
            Some(ResultScrollTarget {
                surface: UiSurface::Library,
                index: 1,
            })
        );
    }

    /// 验证真实 KeyDown 事件经壳层映射后，Tab/Shift+Tab 会切换标准焦点槽位并滚动活动结果行
    #[test]
    fn library_physical_keyboard_events_track_focus_handles_and_scroll_row_actions() {
        let records = clipboard_domain::fixtures::generate_records(40);
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        let action_count = SETTINGS_ACTIONS.len();
        let mut focus_sync = FocusSyncState::default();
        let initial_slot = focus_slot_for_view(shell.view(), action_count);
        assert_eq!(initial_slot, FocusSlot::LibrarySearch);
        assert_eq!(initial_slot.handle_slot(), FocusHandleSlot::LibrarySearch);
        assert!(focus_sync.needs_sync(initial_slot));

        let key_event = |key: &str, shift: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    shift,
                    ..Default::default()
                },
                key: key.to_owned(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        };
        let dispatch = |shell: &mut GpuiResidentShell, event: KeyDownEvent| {
            let input = shell_input_for_key_for_view(shell.view(), &event)
                .expect("真实键盘事件应映射为壳层输入");
            shell.handle_input(input);
        };

        for _ in 0..28 {
            dispatch(&mut shell, key_event("arrowdown", false));
        }
        assert_eq!(shell.view().ui.focus(), FocusTarget::Result(27));
        let result_slot = focus_slot_for_view(shell.view(), action_count);
        assert_eq!(result_slot, FocusSlot::LibraryList);
        assert_eq!(result_slot.handle_slot(), FocusHandleSlot::LibraryList);
        assert!(focus_sync.needs_sync(result_slot));

        let picker_scroll = UniformListScrollHandle::new();
        let library_scroll = UniformListScrollHandle::new();
        let mut scroll_sync = ListScrollSyncState::default();
        let target = focused_result_scroll_target(shell.view()).expect("结果焦点应生成滚动目标");
        assert_eq!(
            target,
            ResultScrollTarget {
                surface: UiSurface::Library,
                index: 27,
            }
        );
        assert_eq!(scroll_sync.next(Some(target)), Some(target));
        apply_result_scroll(&picker_scroll, &library_scroll, target);
        let deferred = library_scroll.0.borrow().deferred_scroll_to_item;
        assert_eq!(
            deferred.map(|item| (item.item_index, item.strategy)),
            Some((27, ScrollStrategy::Nearest))
        );
        assert!(picker_scroll.0.borrow().deferred_scroll_to_item.is_none());

        dispatch(&mut shell, key_event("tab", false));
        let selection_action = LibraryActionTarget::ToggleSelection { index: 27 };
        assert_eq!(
            shell.view().ui.focus(),
            FocusTarget::LibraryAction(selection_action)
        );
        let selection_slot = focus_slot_for_view(shell.view(), action_count);
        assert_eq!(selection_slot, FocusSlot::LibraryAction(selection_action));
        assert_eq!(
            selection_slot.handle_slot(),
            FocusHandleSlot::LibraryRowSelection
        );
        assert!(focus_sync.needs_sync(selection_slot));
        assert_eq!(
            scroll_sync.next(focused_result_scroll_target(shell.view())),
            None,
            "同一结果行内的维护动作切换不应重复滚动"
        );

        dispatch(&mut shell, key_event("arrowdown", false));
        let moved_selection = LibraryActionTarget::ToggleSelection { index: 28 };
        assert_eq!(
            shell.view().ui.focus(),
            FocusTarget::LibraryAction(moved_selection)
        );
        let moved_slot = focus_slot_for_view(shell.view(), action_count);
        assert_eq!(moved_slot, FocusSlot::LibraryAction(moved_selection));
        assert_eq!(
            moved_slot.handle_slot(),
            FocusHandleSlot::LibraryRowSelection
        );
        assert!(focus_sync.needs_sync(moved_slot));
        let moved_target =
            focused_result_scroll_target(shell.view()).expect("活动行移动应生成滚动目标");
        assert_eq!(
            moved_target,
            ResultScrollTarget {
                surface: UiSurface::Library,
                index: 28,
            }
        );
        assert_eq!(scroll_sync.next(Some(moved_target)), Some(moved_target));
        apply_result_scroll(&picker_scroll, &library_scroll, moved_target);
        let deferred = library_scroll.0.borrow().deferred_scroll_to_item;
        assert_eq!(
            deferred.map(|item| (item.item_index, item.strategy)),
            Some((28, ScrollStrategy::Nearest))
        );

        let expected_tab_targets = [
            (FocusTarget::Result(28), FocusHandleSlot::LibraryList),
            (
                FocusTarget::LibraryAction(LibraryActionTarget::Close),
                FocusHandleSlot::LibraryClose,
            ),
            (
                FocusTarget::LibraryAction(LibraryActionTarget::ClearAll),
                FocusHandleSlot::LibraryClearAll,
            ),
            (
                FocusTarget::LibraryAction(LibraryActionTarget::ClearHistory),
                FocusHandleSlot::LibraryClearHistory,
            ),
            (
                FocusTarget::LibraryAction(LibraryActionTarget::DeleteSelected),
                FocusHandleSlot::LibraryDeleteSelected,
            ),
            (FocusTarget::Search, FocusHandleSlot::LibrarySearch),
        ];
        for (expected_target, expected_handle) in expected_tab_targets {
            dispatch(&mut shell, key_event("tab", true));
            assert_eq!(shell.view().ui.focus(), expected_target);
            let slot = focus_slot_for_view(shell.view(), action_count);
            assert_eq!(slot.handle_slot(), expected_handle);
            assert!(focus_sync.needs_sync(slot));
        }

        let row_action_handles = [
            (
                LibraryActionTarget::ToggleSelection { index: 28 },
                FocusHandleSlot::LibraryRowSelection,
            ),
            (
                LibraryActionTarget::TogglePinned { index: 28 },
                FocusHandleSlot::LibraryRowPin,
            ),
            (
                LibraryActionTarget::DeleteResult { index: 28 },
                FocusHandleSlot::LibraryRowDelete,
            ),
            (
                LibraryActionTarget::IgnoreSource { index: 28 },
                FocusHandleSlot::LibraryRowIgnoreSource,
            ),
        ];
        for _ in 0..5 {
            dispatch(&mut shell, key_event("tab", false));
        }
        assert_eq!(shell.view().ui.focus(), FocusTarget::Result(28));
        let mut previous = focus_slot_for_view(shell.view(), action_count);
        assert_ne!(previous.handle_slot(), FocusHandleSlot::Root);
        for (action, expected_handle) in row_action_handles {
            dispatch(&mut shell, key_event("tab", false));
            assert_eq!(shell.view().ui.focus(), FocusTarget::LibraryAction(action));
            let slot = focus_slot_for_view(shell.view(), action_count);
            assert_ne!(slot, previous);
            assert_eq!(slot.handle_slot(), expected_handle);
            assert!(focus_sync.needs_sync(slot));
            previous = slot;
        }
    }

    /// 验证快速选择器撤销按钮绑定标准焦点句柄并进入 Tab 顺序
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn quick_picker_undo_delete_binds_standard_focus_handle_and_tab_order() {
        let records = clipboard_domain::fixtures::generate_records(3);
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenHistory);
        let action_count = SETTINGS_ACTIONS.len();
        assert_eq!(
            focus_slot_for_view(shell.view(), action_count),
            FocusSlot::PickerSearch
        );
        let key_event = |key: &str, shift: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    shift,
                    ..Default::default()
                },
                key: key.to_owned(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        };
        let dispatch = |shell: &mut GpuiResidentShell, event: KeyDownEvent| {
            let input = shell_input_for_key_for_view(shell.view(), &event)
                .expect("真实键盘事件应映射为壳层输入");
            shell.handle_input(input);
        };

        dispatch(&mut shell, key_event("arrowdown", false));
        dispatch(&mut shell, key_event("delete", false));
        assert!(shell.view().ui.picker.delete_undo_available);

        dispatch(&mut shell, key_event("tab", true));
        assert_eq!(
            shell.view().ui.focus(),
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
        );
        let slot = focus_slot_for_view(shell.view(), action_count);
        assert_eq!(slot, FocusSlot::PickerUndoDelete);
        assert_eq!(slot.handle_slot(), FocusHandleSlot::PickerUndoDelete);
        assert_ne!(slot.handle_slot(), FocusHandleSlot::Root);
        let mut focus_sync = FocusSyncState::default();
        assert!(focus_sync.needs_sync(slot));

        let events = shell.handle_input(ShellInput::Key(crate::KeyInput::Enter));
        assert!(events.iter().any(|event| matches!(
            event,
            clipboard_domain::UiEvent::DeleteUndoCompleted { count: 1 }
        )));
        assert!(!shell.view().ui.picker.delete_undo_available);

        assert!(quick_picker_undo_focused(
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete),
            false
        ));
        assert!(quick_picker_undo_focused(FocusTarget::Search, true));
        assert!(!quick_picker_undo_focused(FocusTarget::Search, false));
    }

    /// 搜索框聚焦时普通字符与退格应由 GPUI 输入法协议处理，控制键仍交给壳
    #[test]
    fn search_focused_keys_route_text_to_ime_and_keep_shell_controls() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(shell.view().ui.focus(), FocusTarget::Search);

        let key_event = |key: &str, key_char: Option<&str>, shift: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    shift,
                    ..Default::default()
                },
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        };
        let view = shell.view();

        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("n", Some("n"), false)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("space", Some(" "), false)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("backspace", Some("\u{7f}"), false)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("arrowdown", None, false)),
            Some(ShellInput::Key(crate::KeyInput::ArrowDown))
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("tab", None, true)),
            Some(ShellInput::Key(crate::KeyInput::ShiftTab))
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("enter", Some("\r"), false)),
            Some(ShellInput::Key(crate::KeyInput::Enter))
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event("escape", Some("\u{1b}"), false)),
            Some(ShellInput::Escape)
        );
    }

    /// 搜索框存在 IME 组合文本时，确认、取消、方向与删除键必须全部交还输入法
    #[test]
    fn composition_keys_never_submit_close_navigate_or_edit_the_shell() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenHistory);
        let view = shell.view();
        let key_event = |key: &str, key_char: Option<&str>, platform: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    platform,
                    ..Default::default()
                },
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        };

        for (key, key_char) in [
            ("enter", Some("\r")),
            ("escape", Some("\u{1b}")),
            ("arrowup", None),
            ("arrowdown", None),
            ("arrowleft", None),
            ("arrowright", None),
            ("backspace", Some("\u{7f}")),
            ("delete", None),
            ("space", Some(" ")),
        ] {
            assert_eq!(
                shell_input_for_key_for_view_with_composition(
                    view,
                    &key_event(key, key_char, false),
                    true
                ),
                None,
                "{key} 在组合期间不得落入壳层命令"
            );
        }
        assert_eq!(
            shell_input_for_key_for_view_with_composition(
                view,
                &key_event("l", Some("l"), true),
                true
            ),
            Some(ShellInput::ToggleQuickPickerLock)
        );
    }

    /// 验证 Library 搜索框组合输入期间，Tab/Shift+Tab、方向、确认与取消键都不会抢走焦点
    #[test]
    fn library_search_composition_keeps_search_focus_and_blocks_navigation() {
        let records = clipboard_domain::fixtures::generate_records(3);
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(shell.view().ui.focus(), FocusTarget::Search);
        assert_eq!(
            focus_slot_for_view(shell.view(), SETTINGS_ACTIONS.len()),
            FocusSlot::LibrarySearch
        );
        let key_event = |key: &str, key_char: Option<&str>, shift: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    shift,
                    ..Default::default()
                },
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        };

        for (key, key_char, shift) in [
            ("tab", None, false),
            ("tab", None, true),
            ("arrowup", None, false),
            ("arrowdown", None, false),
            ("arrowleft", None, false),
            ("arrowright", None, false),
            ("space", Some(" "), false),
            ("enter", Some("\r"), false),
            ("escape", Some("\u{1b}"), false),
        ] {
            let event = key_event(key, key_char, shift);
            assert_eq!(
                shell_input_for_key_for_view_with_composition(shell.view(), &event, true),
                None,
                "{key} 在 Library 搜索组合期间必须留给输入法"
            );
            assert_eq!(shell.view().ui.focus(), FocusTarget::Search);
            assert_eq!(
                focus_slot_for_view(shell.view(), SETTINGS_ACTIONS.len()),
                FocusSlot::LibrarySearch
            );
        }

        assert_eq!(
            shell_input_for_key_for_view(shell.view(), &key_event("tab", None, false)),
            Some(ShellInput::Key(crate::KeyInput::Tab)),
            "组合结束后 Tab 应恢复 Library 焦点遍历"
        );
        assert_eq!(
            shell_input_for_key_for_view(shell.view(), &key_event("tab", None, true)),
            Some(ShellInput::Key(crate::KeyInput::ShiftTab))
        );
    }

    /// 验证 Cmd/Ctrl+L 只在 Quick Picker 活跃时切换锁定，不干扰 Library 和 Settings
    #[test]
    fn quick_picker_lock_shortcut_routes_platform_or_control_l() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        let key_event = |control: bool, platform: bool, alt: bool, shift: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    control,
                    platform,
                    alt,
                    shift,
                    ..Default::default()
                },
                key: "l".to_owned(),
                key_char: Some("l".to_owned()),
            },
            is_held: false,
            prefer_character_input: false,
        };

        assert_eq!(
            shell_input_for_key_for_view(shell.view(), &key_event(false, true, false, false)),
            None
        );

        shell.handle_tray(TrayCommand::OpenHistory);
        let view = shell.view();
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(false, true, false, false)),
            Some(ShellInput::ToggleQuickPickerLock)
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(true, false, false, false)),
            Some(ShellInput::ToggleQuickPickerLock)
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(true, false, true, false)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(false, true, false, true)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(false, false, false, false)),
            None
        );

        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(
            shell_input_for_key_for_view(shell.view(), &key_event(false, true, false, false)),
            None
        );

        shell.handle_tray(TrayCommand::OpenSettings);
        assert_eq!(
            shell_input_for_key_for_view(shell.view(), &key_event(false, true, false, false)),
            None
        );
    }

    /// 删除撤销快捷键仅在槽可用时接管 Cmd/Ctrl+Z，并在搜索 IME 组合期间让出按键
    #[test]
    fn delete_undo_shortcut_routes_platform_or_control_z_and_respects_ime_composition() {
        let records = clipboard_domain::fixtures::generate_records(2);
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        let key_event = |control: bool, platform: bool, alt: bool, shift: bool| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers {
                    control,
                    platform,
                    alt,
                    shift,
                    ..Default::default()
                },
                key: "z".to_owned(),
                key_char: Some("z".to_owned()),
            },
            is_held: false,
            prefer_character_input: false,
        };

        assert_eq!(
            shell_input_for_key_for_view(shell.view(), &key_event(false, true, false, false)),
            None
        );
        shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert!(shell.ui_state().picker.delete_undo_available);
        let view = shell.view();
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(false, true, false, false)),
            Some(ShellInput::Key(crate::KeyInput::UndoDelete))
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(true, false, false, false)),
            Some(ShellInput::Key(crate::KeyInput::UndoDelete))
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(true, false, true, false)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view(view, &key_event(true, false, false, true)),
            None
        );
        assert_eq!(
            shell_input_for_key_for_view_with_composition(
                view,
                &key_event(false, true, false, false),
                true
            ),
            None
        );
    }

    /// Quick Picker 与 Library 原生根状态都反映撤销按钮可见性并接受撤销指针操作
    #[test]
    fn undo_availability_propagates_to_picker_and_library_roots() {
        let records = clipboard_domain::fixtures::generate_records(2);
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        let deleted =
            shell.handle_input(ShellInput::Pointer(PointerInput::DeleteResult { index: 0 }));
        assert!(deleted
            .iter()
            .any(|event| matches!(event, UiEvent::DeleteUndoAvailable { .. })));
        let available = ResidentRoot::from_shell(&shell);
        assert!(available.quick_picker.delete_undo_available);
        assert!(available.library.delete_undo_available);
        assert_eq!(available.quick_picker.delete_undo_count, 1);

        let restored = shell.handle_input(ShellInput::Pointer(PointerInput::UndoDelete));
        assert!(restored
            .iter()
            .any(|event| matches!(event, UiEvent::DeleteUndoCompleted { .. })));
        assert!(restored
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardRestored(_))));
        let unavailable = ResidentRoot::from_shell(&shell);
        assert!(!unavailable.quick_picker.delete_undo_available);
        assert!(!unavailable.library.delete_undo_available);
        assert_eq!(unavailable.library.delete_undo_count, 0);
    }

    /// 验证 Library 筛选状态完整传播到 LibraryRoot 视图快照
    #[test]
    fn library_root_propagates_kind_and_pinned_filters() {
        let records = clipboard_domain::fixtures::generate_records(4);
        let service = ApplicationService::new(
            FakeHistory::with_records(records),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Pointer(PointerInput::SetLibraryKindFilter(
            Some(ClipKind::Html),
        )));
        shell.handle_input(ShellInput::Pointer(PointerInput::SetLibraryPinnedFilter(
            PinnedFilter::PinnedOnly,
        )));

        let root = ResidentRoot::from_shell(&shell);
        assert_eq!(root.library.kind_filter(), Some(ClipKind::Html));
        assert_eq!(root.library.pinned_filter(), PinnedFilter::PinnedOnly);

        shell.handle_input(ShellInput::Pointer(PointerInput::ResetLibraryFilters));
        let reset = ResidentRoot::from_shell(&shell);
        assert_eq!(reset.library.kind_filter(), None);
        assert_eq!(reset.library.pinned_filter(), PinnedFilter::All);
    }

    /// 验证窗口激活守卫只关闭真实失焦且未锁定的可见 Quick Picker
    #[test]
    fn picker_activation_guard_routes_only_real_unlocked_picker_blur() {
        let mut guard = PickerActivationGuard::default();

        assert_eq!(
            guard.route_activation_change(false, false, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            guard.route_activation_change(false, true, true),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            guard.route_activation_change(true, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );
        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        guard.arm_restore_deactivation();
        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        guard.arm_restore_deactivation();
        assert_eq!(
            guard.route_activation_change(true, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            guard.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );
    }

    /// 验证启动隐藏、锁定、Library、Settings 和程序化关闭都不会被当作失焦关闭
    #[test]
    fn picker_activation_guard_ignores_non_blur_view_states() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        let mut guard = PickerActivationGuard::default();

        assert_eq!(
            guard.route_view_activation_change(false, shell.view()),
            WindowDeactivationRoute::None
        );

        shell.handle_tray(TrayCommand::OpenHistory);
        assert_eq!(
            guard.route_view_activation_change(false, shell.view()),
            WindowDeactivationRoute::CloseQuickPicker
        );

        shell.handle_input(ShellInput::ToggleQuickPickerLock);
        assert_eq!(
            guard.route_view_activation_change(false, shell.view()),
            WindowDeactivationRoute::None
        );

        shell.handle_tray(TrayCommand::OpenLibrary);
        assert_eq!(
            guard.route_view_activation_change(false, shell.view()),
            WindowDeactivationRoute::None
        );

        shell.handle_tray(TrayCommand::OpenSettings);
        assert_eq!(
            guard.route_view_activation_change(false, shell.view()),
            WindowDeactivationRoute::None
        );

        shell.handle_tray(TrayCommand::OpenHistory);
        assert!(shell.view().quick_picker_visible);
        shell.handle_input(ShellInput::Escape);
        assert_eq!(
            guard.route_view_activation_change(false, shell.view()),
            WindowDeactivationRoute::None
        );
    }

    /// 验证选择结果只在实际恢复前台后保留失焦抑制，避免失败恢复吞掉下一次真实失焦
    #[test]
    fn picker_activation_guard_tracks_restore_attempt_outcomes() {
        let written = [UiEvent::ClipboardWriteCompleted { id: 1 }];
        let mut restored = PickerActivationGuard::default();
        restored.arm_restore_deactivation();
        restored.track_selection_events(true, &written);
        assert_eq!(
            restored.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            restored.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let mut write_failed = PickerActivationGuard::default();
        write_failed.arm_restore_deactivation();
        write_failed.track_selection_events(true, &[]);
        assert_eq!(
            write_failed.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let restore_failed = [
            UiEvent::ClipboardWriteCompleted { id: 1 },
            UiEvent::Error {
                code: clipboard_domain::ErrorCode::ForegroundRestoreFailed,
            },
            UiEvent::PasteFailed {
                id: 1,
                reason: clipboard_domain::PasteFailureReason::ForegroundRestoreFailed,
            },
        ];
        let mut failed = PickerActivationGuard::default();
        failed.arm_restore_deactivation();
        failed.track_selection_events(true, &restore_failed);
        assert_eq!(
            failed.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let paste_failed = [
            UiEvent::ClipboardWriteCompleted { id: 1 },
            UiEvent::PasteFailed {
                id: 1,
                reason: clipboard_domain::PasteFailureReason::AutoPasteFailed,
            },
        ];
        let mut reactivated = PickerActivationGuard::default();
        reactivated.arm_restore_deactivation();
        reactivated.track_selection_events(true, &paste_failed);
        assert_eq!(
            reactivated.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            reactivated.route_activation_change(true, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            reactivated.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );
    }

    /// 验证挂起恢复完成时按最终结果校准失焦抑制，避免恢复失败吞掉下一次真实失焦
    #[test]
    fn picker_activation_guard_tracks_pending_restore_resolution() {
        let completed = [UiEvent::PasteCompleted { id: 1 }];
        let mut succeeded = PickerActivationGuard::default();
        succeeded.arm_restore_deactivation();
        succeeded.track_pending_restore_resolution(&completed);
        assert_eq!(
            succeeded.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let mut no_paste = PickerActivationGuard::default();
        no_paste.arm_restore_deactivation();
        no_paste.track_pending_restore_resolution(&[]);
        assert_eq!(
            no_paste.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let restore_failed = [
            UiEvent::Error {
                code: clipboard_domain::ErrorCode::ForegroundRestoreFailed,
            },
            UiEvent::PasteFailed {
                id: 1,
                reason: clipboard_domain::PasteFailureReason::ForegroundWindowGone,
            },
        ];
        let mut failed = PickerActivationGuard::default();
        failed.arm_restore_deactivation();
        failed.track_pending_restore_resolution(&restore_failed);
        assert_eq!(
            failed.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );

        let paste_failed = [UiEvent::PasteFailed {
            id: 1,
            reason: clipboard_domain::PasteFailureReason::AutoPasteFailed,
        }];
        let mut reactivated = PickerActivationGuard::default();
        reactivated.arm_restore_deactivation();
        // 目标应用激活造成的一次失焦已被抑制并消费
        assert_eq!(
            reactivated.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );
        reactivated.track_pending_restore_resolution(&paste_failed);
        // 自动粘贴失败后宿主重新激活窗口，期间再次失焦仍需被过滤
        assert_eq!(
            reactivated.route_activation_change(false, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            reactivated.route_activation_change(true, true, false),
            WindowDeactivationRoute::None
        );
        assert_eq!(
            reactivated.route_activation_change(false, true, false),
            WindowDeactivationRoute::CloseQuickPicker
        );
    }

    /// 搜索结果聚焦时继续保留原有字符键入到搜索框的快捷路径
    #[test]
    fn result_focused_printable_key_still_enters_search_mode() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenHistory);
        let mut view = shell.view().clone();
        view.ui.picker.focused = FocusTarget::Result(0);
        let event = KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: "n".to_owned(),
                key_char: Some("n".to_owned()),
            },
            is_held: false,
            prefer_character_input: false,
        };

        assert_eq!(
            shell_input_for_key_for_view(&view, &event),
            Some(ShellInput::TextInput("n".to_owned()))
        );
    }

    /// 搜索框编辑快捷键采用稳定映射，避免命令键落入文本输入路径
    #[test]
    fn search_edit_keys_map_to_cursor_and_delete_commands() {
        assert_eq!(
            search_key_command("arrowleft"),
            Some(SearchKeyCommand::MoveLeft)
        );
        assert_eq!(
            search_key_command("arrowright"),
            Some(SearchKeyCommand::MoveRight)
        );
        assert_eq!(
            search_key_command("backspace"),
            Some(SearchKeyCommand::Backspace)
        );
        assert_eq!(search_key_command("delete"), Some(SearchKeyCommand::Delete));
        assert_eq!(search_key_command("n"), None);
    }

    /// IME 候选框位置必须限制在搜索框内并随 UTF-16 光标范围单调移动
    #[test]
    fn search_cursor_bounds_stay_inside_the_search_field() {
        let element_bounds = gpui::Bounds::new(
            gpui::point(gpui::px(20.0), gpui::px(10.0)),
            gpui::size(gpui::px(200.0), gpui::px(32.0)),
        );
        let start = search_cursor_bounds(element_bounds, 4, 0..0);
        let emoji = search_cursor_bounds(element_bounds, 4, 1..3);
        let clamped = search_cursor_bounds(element_bounds, 4, 99..120);

        assert_eq!(start.origin.x, gpui::px(28.0));
        assert_eq!(emoji.origin.x, gpui::px(36.0));
        assert_eq!(clamped.origin.x, gpui::px(60.0));
        assert!(clamped.right() <= element_bounds.right() - gpui::px(8.0));
        assert!(emoji.size.width > gpui::px(0.0));
        assert!(start.size.height > gpui::px(0.0));
    }

    /// 验证缩略图快照会转换为 GPUI 图片源并传入两个列表页面
    #[test]
    fn image_thumbnail_snapshot_is_renderable_in_picker_and_library() {
        // 验证列表消费的是图片派生数据而不是图片文本标签
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let shell = GpuiResidentShell::new(service);
        let artifact = ThumbnailArtifact {
            mime_type: "image/png".into(),
            data: vec![137, 80, 78, 71],
            width: 1,
            height: 1,
        };
        let thumbnails = HashMap::from([(7, artifact.clone())]);
        let root = ResidentRoot::from_view_with_thumbnails(shell.view(), thumbnails);

        assert_eq!(root.quick_picker.thumbnails.get(&7), Some(&artifact));
        assert_eq!(root.library.thumbnails.get(&7), Some(&artifact));
        assert!(thumbnail_element(7, root.quick_picker.thumbnails.get(&7)).is_some());
    }

    /// 验证公共 GPUI 根节点跟随主题令牌和本地化状态
    #[test]
    fn public_roots_follow_theme_tokens_and_locale_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.set_theme_mode(ThemeMode::Dark);
        shell.set_locale(Locale::EnUs);
        shell.handle_tray(TrayCommand::OpenSettings);

        let root = ResidentRoot::from_shell(&shell);

        assert_eq!(root.quick_picker.visual_tokens().page_background, "#17181B");
        assert_eq!(root.library.visual_tokens().text_primary, "#F4F5F7");
        assert_eq!(root.settings.visual_tokens().panel_background, "#222428");
        assert_eq!(
            Localizer::new(Locale::EnUs).text(StringKey::Settings),
            "Settings"
        );
    }

    /// 托盘和窗口创建日志不得透传原始依赖错误中的路径或正文
    #[test]
    fn native_shell_logs_redact_dependency_errors() {
        let raw_error = String::from("failed /Users/secret/private/tray: clipboard-secret-body");

        let tray_log = tray_unavailable_log(&raw_error);
        assert!(tray_log.contains("tray_unavailable"));
        assert!(!tray_log.contains("/Users/secret"));
        assert!(!tray_log.contains("clipboard-secret-body"));

        let window_log = window_open_failed_log(&raw_error);
        assert!(window_log.contains("window_open_failed"));
        assert!(!window_log.contains("/Users/secret"));
        assert!(!window_log.contains("clipboard-secret-body"));
    }

    /// 验证模拟原生窗口创建失败时会请求退出并返回稳定脱敏错误
    #[test]
    fn native_host_window_open_failure_requests_quit_and_returns_redacted_error() {
        let quit_requested = std::sync::atomic::AtomicBool::new(false);
        let raw_error =
            "open_window failed for /Users/secret/private/window: clipboard-secret-body";

        let result = run_native_host(|outcome_sender| {
            let window_opened = settle_native_window_open::<(), _>(
                Err(raw_error.to_owned()),
                &outcome_sender,
                || {
                    quit_requested.store(true, std::sync::atomic::Ordering::SeqCst);
                },
            );
            assert!(!window_opened);
        });

        let error = result.expect_err("窗口创建失败必须返回稳定错误");
        assert!(quit_requested.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(error.code(), "window_open_failed");
        assert_eq!(
            error.to_string(),
            "native window open failed (window_open_failed)"
        );
        assert_eq!(
            format!("{error:?}"),
            "native window open failed (window_open_failed)"
        );
        assert!(!error.to_string().contains("/Users/secret"));
        assert!(!error.to_string().contains("clipboard-secret-body"));
    }

    /// 验证窗口创建成功时仍由事件泵发送正常报告且不会触发失败退出
    #[test]
    fn native_host_normal_exit_preserves_report_without_quit_request() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let (runtime, _handle) = ResidentRuntime::channel(GpuiResidentShell::new(service));
        let report = ResidentRuntimeReport {
            processed_events: 2,
            view: runtime.view().clone(),
        };
        let quit_requested = Cell::new(false);

        let result = run_native_host(|outcome_sender| {
            let window_opened =
                settle_native_window_open::<(), String>(Ok(()), &outcome_sender, || {
                    quit_requested.set(true)
                });
            assert!(window_opened);
            outcome_sender
                .send(Ok(report.clone()))
                .expect("正常报告应可发送");
        });

        assert_eq!(result, Ok(report));
        assert!(!quit_requested.get());
    }

    /// 验证宿主未发送报告就结束时调用方返回脱敏错误而非 panic
    #[test]
    fn native_host_missing_report_returns_redacted_error() {
        let result = run_native_host(drop);

        let error = result.expect_err("宿主缺少报告时必须返回错误");
        assert_eq!(error, NativeHostStartupError::HostExitedWithoutReport);
        assert_eq!(error.code(), "native_host_exited_without_report");
        assert_eq!(
            error.to_string(),
            "native host exited without report (native_host_exited_without_report)"
        );
    }

    /// 英文能力摘要不得直接显示平台返回的原始中文原因
    #[test]
    fn capability_summary_localizes_unavailable_reasons() {
        let capabilities = PlatformCapabilities {
            clipboard: CapabilityStatus::Available,
            global_hotkey: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
            },
            auto_paste: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::AutoPastePermissionUnavailable,
            },
            foreground_window: CapabilityStatus::Available,
        };

        let english = capability_summary(&capabilities, Locale::EnUs);
        assert!(english.contains("Clipboard: available"));
        assert!(english.contains("Accessibility permission is required"));
        assert!(english.contains("Automatic paste permission is unavailable"));
        assert!(!english.contains("未获得"));
        assert!(!english.contains("自动粘贴权限不可用"));

        let chinese = capability_summary(&capabilities, Locale::ZhCn);
        assert!(chinese.contains("未获得 macOS Accessibility 辅助功能权限"));
        assert!(chinese.contains("自动粘贴权限不可用"));

        let mut unknown = capabilities;
        unknown.clipboard = CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::Unknown,
        };
        let unknown_english = capability_summary(&unknown, Locale::EnUs);
        assert!(unknown_english.contains("reason unavailable"));
    }

    /// 能力摘要在未知原因下仅输出有界本地化通用说明，不泄露任何路径或正文
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn capability_summary_redacts_untrusted_reasons_in_both_locales() {
        let capabilities = PlatformCapabilities {
            clipboard: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::Unknown,
            },
            global_hotkey: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::Unknown,
            },
            auto_paste: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
            },
            foreground_window: CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::X11XselOnlyMissingXclip,
            },
        };

        let chinese = capability_summary(&capabilities, Locale::ZhCn);
        assert!(chinese.contains("剪切板: 原因不可用"));
        assert!(chinese.contains("全局快捷键: 原因不可用"));
        assert!(chinese.contains("未获得 macOS Accessibility 辅助功能权限"));
        assert!(chinese.contains("仅找到 xsel，无法可靠查询 X11 敏感声明，需要 xclip"));

        let english = capability_summary(&capabilities, Locale::EnUs);
        assert!(english.contains("Clipboard: reason unavailable"));
        assert!(english.contains("Global hotkey: reason unavailable"));
        assert!(english.contains("Accessibility permission is required"));
        assert!(english.contains(
            "Only xsel is available; xclip is required to check X11 sensitivity markers"
        ));
        assert!(!english.chars().any(|ch| {
            ('\u{3400}'..='\u{4DBF}').contains(&ch) || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        }));
    }

    /// 能力摘要的名称与状态必须从本地化资源读取且英文不出现中文
    #[test]
    fn capability_summary_uses_localized_names_without_cross_language_leak() {
        let capabilities = PlatformCapabilities::available();

        let english = capability_summary(&capabilities, Locale::EnUs);
        assert!(english.contains("Clipboard: available"));
        assert!(english.contains("Global hotkey: available"));
        assert!(english.contains("Automatic paste: available"));
        assert!(english.contains("Foreground restore: available"));
        assert!(!english.chars().any(|ch| {
            ('\u{3400}'..='\u{4DBF}').contains(&ch) || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        }));

        let chinese = capability_summary(&capabilities, Locale::ZhCn);
        assert!(chinese.contains("剪切板: 可用"));
        assert!(chinese.contains("全局快捷键: 可用"));
        assert!(chinese.contains("自动粘贴: 可用"));
        assert!(chinese.contains("前台窗口恢复: 可用"));
    }

    /// Library 预览快照应携带当前聚焦条目的表示信息以展示真实格式数量与大小
    #[test]
    fn library_preview_snapshot_carries_focused_record_representations() {
        use clipboard_domain::SourceApp;
        use lumaclip_application::{
            ClipboardObservation, ClipboardRepresentation, ClipboardRepresentations,
        };

        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("Hello".into()),
            ClipboardRepresentation::Html("<b>Hi</b>".into()),
        ]);
        let observation = ClipboardObservation::with_representations(
            representations.clone(),
            Some(SourceApp {
                process_name: "notes".into(),
                display_name: Some("Notes".into()),
            }),
            1_700_000_000_000,
        );
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_capture(observation);
        shell.handle_tray(TrayCommand::OpenLibrary);
        shell.handle_input(ShellInput::Key(crate::KeyInput::ArrowDown));

        let record = shell
            .view()
            .library
            .results
            .first()
            .cloned()
            .expect("Library 应包含刚捕获的历史条目");
        let mut runtime = ResidentRuntime::channel(shell).0;
        let preview_representations = runtime.library_preview_representations();
        assert_eq!(
            preview_representations.as_ref().map(|values| values.len()),
            Some(2)
        );

        let root = ResidentRoot::from_view_with_thumbnails_and_preview(
            runtime.view(),
            HashMap::new(),
            preview_representations,
        );
        let lines = crate::ui::library_preview_lines(
            &record,
            root.library.preview_representations.as_ref(),
            Locale::ZhCn,
        );
        assert!(lines.iter().any(|line| line == "来源: Notes"));
        assert!(lines
            .iter()
            .any(|line| line == "复制时间: 2023-11-14 22:13:20 UTC"));
        assert!(lines.iter().any(|line| line == "2 种格式"));
        assert!(lines.iter().any(|line| line == "大小: 14 B"));
    }

    /// 原生根视图应反映启动时加载的持久化设置与脱敏设置降级状态
    #[test]
    fn native_roots_reflect_persisted_settings_and_degradation() {
        use lumaclip_application::settings::{
            AppSettings, Locale as SettingsLocale, SettingsStore, ThemeMode as SettingsThemeMode,
        };
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let data_dir = std::env::temp_dir().join(format!(
            "lumaclip-native-settings-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data_dir).expect("创建测试数据目录失败");
        let store = SettingsStore::open_in_data_dir(&data_dir);
        store
            .save(&AppSettings {
                auto_paste_enabled: false,
                theme: SettingsThemeMode::Dark,
                locale: SettingsLocale::EnUs,
                reduced_motion: true,
                hotkey: Some("Ctrl+Alt+K".into()),
                auto_check_updates: false,
            })
            .expect("保存持久化设置失败");
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default())
        .with_settings(store);
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenSettings);

        let root = ResidentRoot::from_shell(&shell);

        assert!(root.settings.is_visible());
        assert!(!root.settings.auto_paste_enabled);
        assert_eq!(root.settings.theme, ThemeMode::Dark);
        assert_eq!(root.settings.locale, Locale::EnUs);
        assert!(root.settings.reduced_motion);
        assert_eq!(root.settings.visual_tokens().panel_background, "#222428");
        assert_eq!(root.quick_picker.visual_tokens().page_background, "#17181B");

        let degraded_dir = std::env::temp_dir().join(format!(
            "lumaclip-native-settings-degraded-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&degraded_dir).expect("创建测试数据目录失败");
        let degraded_store = SettingsStore::open_in_data_dir(&degraded_dir);
        std::fs::write(degraded_store.path(), "version=1\n").expect("写入损坏设置失败");
        let degraded_service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_settings(degraded_store);
        let degraded_root = ResidentRoot::from_shell(&GpuiResidentShell::new(degraded_service));
        assert!(!degraded_root.settings.auto_paste_enabled);
        let status = degraded_root
            .settings
            .status_message
            .clone()
            .unwrap_or_default();
        assert!(status.contains("settings_corrupt"), "{status}");
        assert!(!status.contains(&degraded_dir.to_string_lossy()[..]));

        std::fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
        std::fs::remove_dir_all(degraded_dir).expect("清理测试数据目录失败");
    }

    /// 系统外观变化应只在跟随系统主题时更新令牌，固定模式不得被覆盖
    #[test]
    fn observed_window_appearance_updates_tokens_only_in_system_mode() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let (mut runtime, _handle) = ResidentRuntime::channel(GpuiResidentShell::new(service));

        assert_eq!(runtime.view().ui.theme_mode, ThemeMode::System);
        assert_eq!(runtime.view().ui.system_scheme, ColorScheme::Light);
        assert_eq!(
            runtime.view().ui.tokens,
            VisualTokens::for_scheme(ColorScheme::Light)
        );

        assert!(apply_window_appearance(
            &mut runtime,
            WindowAppearance::Dark
        ));
        assert_eq!(runtime.view().ui.system_scheme, ColorScheme::Dark);
        assert_eq!(
            runtime.view().ui.tokens,
            VisualTokens::for_scheme(ColorScheme::Dark)
        );
        let dark_root = ResidentRoot::from_view_with_thumbnails(runtime.view(), HashMap::new());
        assert_eq!(
            dark_root.quick_picker.visual_tokens().page_background,
            "#17181B"
        );
        assert_eq!(
            dark_root.library.visual_tokens().panel_background,
            "#222428"
        );

        // 相同系统配色重复上报时不触发多余快照重建
        assert!(!apply_window_appearance(
            &mut runtime,
            WindowAppearance::VibrantDark
        ));

        assert!(apply_window_appearance(
            &mut runtime,
            WindowAppearance::Light
        ));
        assert_eq!(runtime.view().ui.system_scheme, ColorScheme::Light);
        assert_eq!(
            runtime.view().ui.tokens,
            VisualTokens::for_scheme(ColorScheme::Light)
        );

        // 固定深色模式：系统切到浅色时令牌保持深色，但系统配色快照继续更新
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetTheme(ThemeMode::Dark)));
        assert_eq!(runtime.view().ui.theme_mode, ThemeMode::Dark);
        assert!(!apply_window_appearance(
            &mut runtime,
            WindowAppearance::Light
        ));
        assert_eq!(runtime.view().ui.system_scheme, ColorScheme::Light);
        assert_eq!(
            runtime.view().ui.tokens,
            VisualTokens::for_scheme(ColorScheme::Dark)
        );
        let fixed_dark_root =
            ResidentRoot::from_view_with_thumbnails(runtime.view(), HashMap::new());
        assert_eq!(
            fixed_dark_root.settings.visual_tokens().panel_background,
            "#222428"
        );

        // 重新切回跟随系统时立即采用期间观察到的系统浅色
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetTheme(
            ThemeMode::System,
        )));
        assert_eq!(
            runtime.view().ui.tokens,
            VisualTokens::for_scheme(ColorScheme::Light)
        );

        // 固定浅色模式：系统切到深色也不覆盖固定令牌
        runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetTheme(ThemeMode::Light)));
        assert!(!apply_window_appearance(
            &mut runtime,
            WindowAppearance::Dark
        ));
        assert_eq!(runtime.view().ui.system_scheme, ColorScheme::Dark);
        assert_eq!(
            runtime.view().ui.tokens,
            VisualTokens::for_scheme(ColorScheme::Light)
        );
    }

    #[test]
    fn settings_root_and_key_routing_support_ignored_source_app_input() {
        let service = ApplicationService::new(
            FakeHistory::with_ignored_source_apps(["Zoom", "1Password"]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.handle_tray(TrayCommand::OpenSettings);
        let root = SettingsRoot::from_shell(&shell);
        assert_eq!(root.ignored_source_apps(), &["1password", "zoom"]);

        shell.handle_tray(TrayCommand::BeginIgnoredSourceAppInput);
        shell.handle_input(ShellInput::TextInput("Visual".to_owned()));
        let view = shell.view().clone();

        let key_event = |key: &str, key_char: Option<&str>| KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: key.to_owned(),
                key_char: key_char.map(str::to_owned),
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(
            shell_input_for_key_for_view(&view, &key_event("space", None)),
            Some(ShellInput::TextInput("Visual ".to_owned()))
        );
        assert_eq!(
            shell_input_for_key_for_view(&view, &key_event("s", Some("S"))),
            Some(ShellInput::TextInput("VisualS".to_owned()))
        );
        assert_eq!(
            shell_input_for_key_for_view(&view, &key_event("backspace", None)),
            Some(ShellInput::TextInput("Visua".to_owned()))
        );
        assert_eq!(
            shell_input_for_key_for_view(&view, &key_event("enter", None)),
            Some(ShellInput::Key(crate::KeyInput::Enter))
        );
        assert_eq!(
            shell_input_for_key_for_view(&view, &key_event("escape", None)),
            Some(ShellInput::Escape)
        );
    }

    #[test]
    fn release_url_helpers_gate_url_and_build_platform_open_commands() {
        use lumaclip_application::update::{UpdateAssetInfo, UpdateErrorCode, UpdateReleaseInfo};
        let url = "https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0";
        let release = UpdateReleaseInfo {
            version: "0.2.0".to_owned(),
            release_url: url.to_owned(),
            asset: UpdateAssetInfo {
                name: "pkg.tar.gz".to_owned(),
                download_url:
                    "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/pkg.tar.gz"
                        .to_owned(),
                size_bytes: Some(1024),
            },
            checksum_asset: UpdateAssetInfo {
                name: "pkg.tar.gz.sha256".to_owned(),
                download_url: "https://objects.githubusercontent.com/lumaclip/pkg.sha256"
                    .to_owned(),
                size_bytes: Some(96),
            },
        };

        assert_eq!(update_release_url(&UpdateState::Idle, true), None);
        assert_eq!(
            update_release_url(&UpdateState::Available(release.clone()), true),
            None
        );
        assert_eq!(
            update_release_url(&UpdateState::Available(release), false),
            Some(url)
        );
        assert_eq!(
            update_release_url(
                &UpdateState::Failed {
                    code: UpdateErrorCode::UnsupportedInstall,
                    release_url: Some(url.to_owned()),
                },
                true,
            ),
            Some(url)
        );

        assert_eq!(
            open_release_url_command("macos", url),
            Ok(("open", vec![url.to_owned()]))
        );
        assert_eq!(
            open_release_url_command("linux", url),
            Ok(("xdg-open", vec![url.to_owned()]))
        );
        assert_eq!(
            open_release_url_command("windows", url),
            Ok((
                "cmd",
                vec![
                    "/c".to_owned(),
                    "start".to_owned(),
                    String::new(),
                    url.to_owned(),
                ],
            ))
        );
        for bad in [
            "http://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0",
            "https://evil.example/releases/tag/v0.2.0",
            "https://github.com/kevinjoy89/LumaClipEvil/releases/tag/v0.2.0",
            "https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0&calc",
        ] {
            let expected = if bad.starts_with("http://") {
                UpdateErrorCode::InsecureUrl
            } else {
                UpdateErrorCode::HostDisallowed
            };
            assert_eq!(
                open_release_url_command("windows", bad),
                Err(expected),
                "should reject url: {bad}"
            );
        }
    }

    #[test]
    fn append_pasted_source_app_text_strips_control_characters() {
        assert_eq!(
            append_pasted_source_app_text("Code", " Helper\r\n\t.app\0"),
            "Code Helper.app"
        );
    }
}

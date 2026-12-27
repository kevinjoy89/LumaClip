//! 常驻入口共用的启动与退出辅助
//!
//! `lumaclip` 与 `lumaclip-native` 两个入口必须使用一致的历史恢复提示、采集线程退出等待
//! 和默认数据目录，否则同一份历史会在两个入口下走不同的恢复路径或落到不同目录

use crate::ui::stable_error_code;
use crate::{Locale, Localizer, StringKey};
use clipboard_domain::{ClipRecord, PasteMode};
use lumaclip_application::settings::{
    SETTINGS_CORRUPT_ERROR_CODE, SETTINGS_READ_FAILED_ERROR_CODE,
    SETTINGS_VERSION_UNSUPPORTED_ERROR_CODE, SETTINGS_WRITE_FAILED_ERROR_CODE,
};
#[cfg(target_os = "macos")]
use lumaclip_application::{macos::native::MacPasteboardWorkerClient, macos::MacTextCapture};
use lumaclip_application::{
    AutoPastePort, ClipboardObservation, ClipboardObservationPort, ClipboardPort,
    ForegroundWindowPort, PortError,
};
#[cfg(not(target_os = "macos"))]
use lumaclip_application::{CapabilityStatus, CapabilityUnavailableReason, PlatformCapabilities};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

/// 将外部传入的错误码收敛为可安全写入日志与提示的稳定标识
///
/// @param code 外部错误码
/// @return 合法稳定错误码，否则返回固定后备码 `unknown_error`
fn bounded_error_code(code: &str) -> &str {
    stable_error_code(code).unwrap_or("unknown_error")
}

/// 静默探测 macOS AppKit 粘贴板是否可用
///
/// 仅用于无桌面会话启动时阻止预期 panic 污染诊断输出，探测结果会在应用 crate 内缓存
#[cfg(target_os = "macos")]
pub fn probe_macos_pasteboard() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let _ = lumaclip_application::macos::native::probe_native_pasteboard();
    let _ = lumaclip_application::macos::native::probe_native_source_app_available();
    std::panic::set_hook(previous);
}

/// 剪切板观察不可用时的空闲采集兜底端口
///
/// 该模式无法安全读取密码管理器声明的敏感类型，采集能力必须保持不可用；
/// 端口返回空闲而不是伪造观察值或反复报错，避免后台线程借命令轮询绕过敏感排除
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Default)]
pub struct IdleObservationSource;

impl ClipboardObservationPort for IdleObservationSource {
    /// 保持采集端口空闲
    ///
    /// @return 始终返回 `None`，表示当前没有可采集的观察值
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        Ok(None)
    }
}

/// 未接入剪切板写回后端时的保守不可用兜底端口
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Default)]
pub struct IdleClipboard;

impl ClipboardPort for IdleClipboard {
    /// 明确拒绝写回请求而不伪造成功
    ///
    /// @param _record 待写回的条目
    /// @param _mode 写回模式
    /// @return 始终返回 `clipboard_unavailable` 错误
    /// @throws PortError 当前平台未接入剪切板后端时返回
    fn write(&mut self, _record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
        Err(PortError::new(
            "clipboard_unavailable",
            "当前平台未接入剪切板后端",
        ))
    }
}

/// 未接入前台窗口后端时的保守不可用兜底端口
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Default)]
pub struct IdleForeground;

impl ForegroundWindowPort for IdleForeground {
    /// 无前台窗口后端时跳过记录动作
    ///
    /// @return 始终返回 `Ok(())`
    fn remember_current(&mut self) -> Result<(), PortError> {
        Ok(())
    }

    /// 明确报告前台窗口恢复不可用而不伪造成功
    ///
    /// @return 始终返回 `foreground_unavailable` 错误
    /// @throws PortError 当前平台未接入前台窗口后端时返回
    fn restore_previous(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "foreground_unavailable",
            "当前平台未接入前台窗口后端",
        ))
    }
}

/// 未接入自动粘贴后端时的保守不可用兜底端口
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Default)]
pub struct IdleAutoPaste;

impl AutoPastePort for IdleAutoPaste {
    /// 明确报告自动粘贴不可用而不伪造成功
    ///
    /// @return 始终返回 `auto_paste_unavailable` 错误
    /// @throws PortError 当前平台未接入自动粘贴后端时返回
    fn paste(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "auto_paste_unavailable",
            "当前平台未接入自动粘贴后端",
        ))
    }
}

/// Wayland 会话缺少可靠前台窗口恢复能力时的端口实现
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct UnavailableForeground;

#[cfg(target_os = "linux")]
impl ForegroundWindowPort for UnavailableForeground {
    /// 明确报告 Wayland 会话无法恢复原前台窗口
    ///
    /// @return 始终返回 `foreground_restore_failed` 错误
    /// @throws PortError 当前 Wayland 会话缺少可靠前台窗口恢复能力时返回
    fn restore_previous(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "foreground_restore_failed",
            "当前 Wayland 会话未提供可靠的前台窗口恢复能力",
        ))
    }
}

/// Wayland 会话缺少可靠自动粘贴能力时的端口实现
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct UnavailableAutoPaste;

#[cfg(target_os = "linux")]
impl AutoPastePort for UnavailableAutoPaste {
    /// 明确报告 Wayland 会话无法执行自动粘贴
    ///
    /// @return 始终返回 `auto_paste_failed` 错误
    /// @throws PortError 当前 Wayland 会话缺少可靠自动粘贴能力时返回
    fn paste(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "auto_paste_failed",
            "当前 Wayland 会话未提供可靠的自动粘贴能力",
        ))
    }
}

/// 创建当前平台的剪切板写回端口
///
/// @return 平台剪切板写回端口，未支持平台返回保守不可用兜底端口
pub fn native_clipboard() -> Box<dyn ClipboardPort> {
    #[cfg(windows)]
    {
        return Box::new(
            lumaclip_application::windows::WindowsTextClipboardAdapter::new(
                lumaclip_application::windows::native::WindowsNativeBoundary::default(),
            ),
        );
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(lumaclip_application::macos::MacTextClipboardAdapter::new(
            lumaclip_application::macos::native::MacNativeBoundary::default(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(
                lumaclip_application::wayland::WaylandTextClipboardAdapter::new(
                    lumaclip_application::wayland::native::WaylandNativeBoundary::default(),
                ),
            );
        }
        return Box::new(lumaclip_application::x11::X11TextClipboardAdapter::new(
            lumaclip_application::x11::native::X11NativeBoundary::default(),
        ));
    }
    #[allow(unreachable_code)]
    Box::new(IdleClipboard)
}

/// 创建非 macOS 平台的剪切板观察端口
///
/// macOS 两个常驻入口分别使用主线程客户端或受监管 helper，通过各自的装配入口构造观察端口
///
/// @return 平台剪切板观察端口，未支持平台返回空闲兜底端口
#[cfg(not(target_os = "macos"))]
pub fn native_observation_source() -> Box<dyn ClipboardObservationPort> {
    #[cfg(windows)]
    {
        return Box::new(lumaclip_application::windows::WindowsTextCapture::new(
            lumaclip_application::windows::native::WindowsNativeBoundary::default(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(lumaclip_application::wayland::WaylandTextCapture::new(
                lumaclip_application::wayland::native::WaylandNativeBoundary::default(),
            ));
        }
        return Box::new(lumaclip_application::x11::X11TextCapture::new(
            lumaclip_application::x11::native::X11NativeBoundary::default(),
        ));
    }
    #[allow(unreachable_code)]
    Box::new(IdleObservationSource)
}

/// 创建当前平台的前台窗口端口
///
/// @return 平台前台窗口端口，Wayland 与未支持平台返回保守不可用兜底端口
pub fn native_foreground() -> Box<dyn ForegroundWindowPort> {
    #[cfg(windows)]
    {
        return Box::new(
            lumaclip_application::windows::native::WindowsCommandForeground::default(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(lumaclip_application::macos::native::MacCommandForeground::default());
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(UnavailableForeground);
        }
        return Box::new(lumaclip_application::x11::native::X11CommandForeground::default());
    }
    #[allow(unreachable_code)]
    Box::new(IdleForeground)
}

/// 创建当前平台的自动粘贴端口
///
/// @return 平台自动粘贴端口，Wayland 与未支持平台返回保守不可用兜底端口
pub fn native_auto_paste() -> Box<dyn AutoPastePort> {
    #[cfg(windows)]
    {
        return Box::new(lumaclip_application::windows::native::WindowsCommandAutoPaste);
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(lumaclip_application::macos::native::MacCommandAutoPaste);
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(UnavailableAutoPaste);
        }
        return Box::new(lumaclip_application::x11::native::X11CommandAutoPaste);
    }
    #[allow(unreachable_code)]
    Box::new(IdleAutoPaste)
}

/// 探测非 macOS 平台启动时的能力快照
///
/// 传入 `hotkey_override` 时使用宿主实时快捷键注册状态覆盖探测值（用于 native 入口），
/// 否则沿用平台边界自身探测结果（用于 CLI 入口）
///
/// @param hotkey_override 可选的全局快捷键能力状态覆盖值
/// @return 当前平台能力快照
#[cfg(not(target_os = "macos"))]
pub fn native_capabilities(hotkey_override: Option<CapabilityStatus>) -> PlatformCapabilities {
    #[cfg(windows)]
    {
        let mut capabilities =
            lumaclip_application::windows::native::WindowsCapabilities::from_environment()
                .platform_capabilities();
        if let Some(hotkey) = hotkey_override {
            capabilities.global_hotkey = hotkey;
        }
        return capabilities;
    }
    #[cfg(target_os = "linux")]
    {
        let mut capabilities = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            if let Some(hotkey) = hotkey_override.as_ref() {
                let detected = lumaclip_application::wayland::WaylandCapabilities::from_process();
                lumaclip_application::wayland::WaylandCapabilities::from_current_environment(
                    detected.data_control.clone(),
                    hotkey.clone(),
                )
                .platform_capabilities()
            } else {
                lumaclip_application::wayland::WaylandCapabilities::from_process()
                    .platform_capabilities()
            }
        } else {
            lumaclip_application::x11::X11Capabilities::from_environment().platform_capabilities()
        };
        if let Some(hotkey) = hotkey_override {
            capabilities.global_hotkey = hotkey;
        }
        return capabilities;
    }
    #[allow(unreachable_code)]
    PlatformCapabilities {
        clipboard: CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::ClipboardBoundaryNotConnected,
        },
        global_hotkey: hotkey_override.unwrap_or(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::GlobalHotkeyBoundaryNotConnected,
        }),
        auto_paste: CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::AutoPasteBoundaryNotConnected,
        },
        foreground_window: CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::ForegroundWindowBoundaryNotConnected,
        },
    }
}

/// 根据主线程边界初始化结果创建 macOS 剪切板观察端口
///
/// 主线程客户端可用时接入真实 `changeCount` 观察端口；初始化失败时说明采集能力不可用
/// 并保持空闲，不回退到无法读取敏感声明且会重复报错的 `pbpaste` 命令轮询
///
/// @author LumaClip Contributors
/// @since 2026-12-26
/// @param client_init AppKit 主线程客户端初始化结果
/// @return 真实监听端口或明确空闲的不可用采集端口
#[cfg(target_os = "macos")]
pub fn macos_observation_source(
    client_init: Result<MacPasteboardWorkerClient, PortError>,
) -> Box<dyn ClipboardObservationPort> {
    match client_init {
        Ok(client) => Box::new(MacTextCapture::new(client)),
        Err(error) => {
            eprintln!("{}", macos_listener_unavailable_log(&error));
            Box::new(IdleObservationSource)
        }
    }
}

/// 生成不包含文件路径的历史恢复提示
///
/// @param code 历史读取失败的稳定错误码
/// @return 可安全写入诊断日志的提示
pub fn history_recovery_notice(code: &str) -> String {
    history_recovery_notice_for(Locale::ZhCn, code)
}

/// 生成指定语言且不包含文件路径的历史恢复提示
///
/// @param locale 目标界面语言
/// @param code 历史读取失败的稳定错误码
/// @return 本地化且脱敏的历史恢复提示
pub fn history_recovery_notice_for(locale: Locale, code: &str) -> String {
    Localizer::new(locale).format_code(StringKey::HistoryRecoveryNotice, bounded_error_code(code))
}

/// 生成不包含文件路径的历史无法启动提示
///
/// @param code 恢复历史也失败的稳定错误码
/// @return 面向用户的错误说明
pub fn history_unavailable_notice(code: &str) -> String {
    history_unavailable_notice_for(Locale::ZhCn, code)
}

/// 生成指定语言且不包含文件路径的历史无法启动提示
///
/// @param locale 目标界面语言
/// @param code 恢复历史也失败的稳定错误码
/// @return 本地化且脱敏的历史不可用说明
pub fn history_unavailable_notice_for(locale: Locale, code: &str) -> String {
    Localizer::new(locale).format_code(
        StringKey::HistoryUnavailableNotice,
        bounded_error_code(code),
    )
}

/// 生成启动期保留清理或迁移失败时的降级提示
///
/// 该提示说明历史仍可读取，只是本次清理没有写盘
///
/// @param code 启动期可降级动作的稳定错误码
/// @return 面向用户的降级说明
pub fn retention_cleanup_notice(code: &str) -> String {
    retention_cleanup_notice_for(Locale::ZhCn, code)
}

/// 生成指定语言的启动期保留清理失败提示
///
/// @param locale 目标界面语言
/// @param code 启动期可降级动作的稳定错误码
/// @return 本地化且脱敏的保留清理降级说明
pub fn retention_cleanup_notice_for(locale: Locale, code: &str) -> String {
    Localizer::new(locale).format_code(StringKey::RetentionCleanupNotice, bounded_error_code(code))
}

/// 生成启动期降级提示
///
/// 主存储读取失败与保留清理写入失败的原因不同，不能共用同一条文案
///
/// @param code 启动期降级错误码
/// @return 面向用户的降级说明
pub fn startup_degradation_notice(code: &str) -> String {
    startup_degradation_notice_for(Locale::ZhCn, code)
}

/// 生成指定语言的启动期降级提示
///
/// 主存储读取失败与保留清理写入失败的原因不同，不能共用同一条文案
///
/// @param locale 目标界面语言
/// @param code 启动期降级错误码
/// @return 本地化且脱敏的启动期降级说明
pub fn startup_degradation_notice_for(locale: Locale, code: &str) -> String {
    if code == "history_recovered" {
        Localizer::new(locale).format_code(
            StringKey::StartupHistoryRecoveredNotice,
            bounded_error_code(code),
        )
    } else if code == "history_read_failed" {
        Localizer::new(locale).format_code(
            StringKey::StartupHistoryReadFailedNotice,
            bounded_error_code(code),
        )
    } else {
        retention_cleanup_notice_for(locale, code)
    }
}

/// 返回启动注册应优先使用的快捷键文本
///
/// 已持久化配置非空时使用持久化值，仅在未配置时回退到默认快捷键
///
/// @author LumaClip Contributors
/// @since 2026-12-26
/// @param persisted 已持久化的快捷键配置
/// @param default_hotkey 未配置时使用的默认快捷键
/// @return 启动时应注册的快捷键文本
pub fn preferred_startup_hotkey(persisted: Option<&str>, default_hotkey: &str) -> String {
    persisted
        .map(str::trim)
        .filter(|shortcut| !shortcut.is_empty())
        .unwrap_or(default_hotkey)
        .to_owned()
}

/// 生成设置加载降级时的脱敏提示
///
/// 只包含稳定错误码和固定说明，不包含设置文件路径或原始内容
///
/// @author LumaClip Contributors
/// @since 2026-12-26
/// @param code 设置加载降级的稳定错误码
/// @return 面向用户的脱敏设置降级说明
pub fn settings_degradation_notice(code: &str) -> String {
    settings_degradation_notice_for(Locale::ZhCn, code)
}

/// 生成指定语言的设置加载降级脱敏提示
///
/// 通过 `StringKey` 可翻译资源渲染，不包含设置文件路径或原始内容
///
/// @param locale 目标界面语言
/// @param code 设置加载降级的稳定错误码
/// @return 本地化且脱敏的设置降级说明
pub fn settings_degradation_notice_for(locale: Locale, code: &str) -> String {
    let key = match code {
        SETTINGS_CORRUPT_ERROR_CODE => StringKey::ErrorSettingsCorrupt,
        SETTINGS_VERSION_UNSUPPORTED_ERROR_CODE => StringKey::ErrorSettingsVersionUnsupported,
        SETTINGS_READ_FAILED_ERROR_CODE => StringKey::ErrorSettingsReadFailed,
        SETTINGS_WRITE_FAILED_ERROR_CODE => StringKey::ErrorSettingsWriteFailed,
        _ => StringKey::SettingsDegradationFallback,
    };
    Localizer::new(locale).text(key).to_owned()
}

/// 生成剪贴板观察器不可用时的脱敏日志
///
/// 底层端口错误说明可能包含路径或剪贴板正文，日志只保留稳定错误码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 剪贴板观察端口返回的错误
/// @return 可用于诊断输出的固定脱敏文案
pub fn clipboard_observer_log(error: &PortError) -> String {
    format!(
        "clipboard observer unavailable ({})",
        bounded_error_code(&error.code)
    )
}

/// 生成 macOS AppKit 监听器不可用时的脱敏日志
///
/// AppKit 不可用时无法安全读取敏感声明，采集保持停用，日志不得声称仍会回退采集
///
/// @author LumaClip Contributors
/// @since 2026-12-26
/// @param error 原生监听器初始化错误
/// @return 仅含稳定错误码的固定脱敏文案
pub fn macos_listener_unavailable_log(error: &PortError) -> String {
    format!(
        "native pasteboard listener unavailable ({}); clipboard capture disabled",
        bounded_error_code(&error.code)
    )
}

/// 生成全局快捷键冲突时的脱敏日志
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 全局快捷键注册端口错误
/// @return 仅含稳定错误码的固定脱敏文案
pub fn hotkey_conflict_log(error: &PortError) -> String {
    format!(
        "global hotkey conflict ({})",
        bounded_error_code(&error.code)
    )
}

/// 生成全局快捷键不可用时的脱敏日志
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 全局快捷键注册端口错误
/// @return 仅含稳定错误码的固定脱敏文案
pub fn hotkey_unavailable_log(error: &PortError) -> String {
    format!(
        "global hotkey unavailable ({})",
        bounded_error_code(&error.code)
    )
}

/// 生成全局快捷键冲突的本地化用户提示
///
/// 界面只显示固定文案与稳定错误码，不透传原始依赖错误
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 全局快捷键注册端口错误
/// @return 可交给界面事件的固定本地化提示
pub fn hotkey_conflict_notice(error: &PortError) -> String {
    hotkey_conflict_notice_for(Locale::ZhCn, error)
}

/// 生成指定语言的全局快捷键冲突提示
///
/// 界面只显示固定文案与稳定错误码，不透传原始依赖错误
///
/// @author LumaClip Contributors
/// @since 2026-12-25
/// @param locale 目标界面语言
/// @param error 全局快捷键注册端口错误
/// @return 本地化且脱敏的快捷键冲突提示
pub fn hotkey_conflict_notice_for(locale: Locale, error: &PortError) -> String {
    Localizer::new(locale).format_code(
        StringKey::HotkeyConflictNotice,
        bounded_error_code(&error.code),
    )
}

/// 生成全局快捷键不可用的本地化能力说明
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 全局快捷键注册端口错误
/// @return 可交给平台能力快照的固定本地化说明
pub fn hotkey_unavailable_notice(error: &PortError) -> String {
    hotkey_unavailable_notice_for(Locale::ZhCn, error)
}

/// 生成指定语言的全局快捷键不可用说明
///
/// @author LumaClip Contributors
/// @since 2026-12-25
/// @param locale 目标界面语言
/// @param error 全局快捷键注册端口错误
/// @return 本地化且脱敏的快捷键不可用说明
pub fn hotkey_unavailable_notice_for(locale: Locale, error: &PortError) -> String {
    Localizer::new(locale).format_code(
        StringKey::HotkeyUnavailableNotice,
        bounded_error_code(&error.code),
    )
}

/// 生成 stdin 读取失败时的脱敏日志
///
/// 原始 I/O 错误可能携带系统路径或本地化详情，日志只保留稳定错误码
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param _error 原始 stdin 读取错误
/// @return 固定脱敏文案
pub fn stdin_read_failed_log(_error: &std::io::Error) -> String {
    "stdin read failed (stdin_read_failed)".to_owned()
}

/// 生成未知 stdin 命令的固定提示
///
/// 原始输入可能是剪贴板正文或路径，提示不得回显输入内容
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param _input 无法识别的原始命令文本
/// @return 仅含稳定错误码与支持命令列表的固定提示
pub fn unknown_command_notice(_input: &str) -> String {
    unknown_command_notice_for(Locale::ZhCn)
}

/// 生成指定语言的未知命令提示
///
/// 提示不得回显原始输入内容
///
/// @author LumaClip Contributors
/// @since 2026-12-25
/// @param locale 目标界面语言
/// @return 仅含稳定错误码与支持命令列表的本地化固定提示
pub fn unknown_command_notice_for(locale: Locale) -> String {
    Localizer::new(locale)
        .text(StringKey::UnknownCommandNotice)
        .to_owned()
}

/// 在限定时间内等待采集线程结束，避免平台同步等待永久阻塞退出
///
/// 平台监听器可能阻塞在下一次剪切板变化上；主线程返回后整个进程会终止，
/// 因此超时只记录一条脱敏提示，不继续无界等待
///
/// @param handle 后台采集线程句柄
/// @param timeout 最长等待时间
pub fn stop_capture_thread(handle: thread::JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if handle.is_finished() {
        let _ = handle.join();
    } else {
        eprintln!("clipboard observer stop timed out; exiting process");
    }
}

/// 返回当前平台的默认历史文件路径
///
/// @return 平台数据目录下的历史文件路径
pub fn default_history_path() -> PathBuf {
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(root).join("LumaClip").join("history");
    }
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".lumaclip")
            .join("data")
            .join("history");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("LumaClip")
            .join("history");
    }
    #[cfg(target_os = "linux")]
    if let Some(root) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    {
        return root.join("LumaClip").join("history");
    }
    PathBuf::from("lumaclip.history")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 历史提示应包含稳定错误码，但不得携带任何文件路径
    #[test]
    fn history_notices_include_code_without_paths() {
        for (notice, code) in [
            (
                history_recovery_notice("history_decode_failed"),
                "history_decode_failed",
            ),
            (
                history_unavailable_notice("history_read_failed"),
                "history_read_failed",
            ),
            (
                retention_cleanup_notice("history_write_failed"),
                "history_write_failed",
            ),
            (
                startup_degradation_notice("history_read_failed"),
                "history_read_failed",
            ),
            (
                startup_degradation_notice("history_recovered"),
                "history_recovered",
            ),
            (
                startup_degradation_notice("history_write_failed"),
                "history_write_failed",
            ),
        ] {
            assert!(notice.contains(code));
            assert!(!notice.contains('/') && !notice.contains('\\'));
        }
        let read_failure = startup_degradation_notice("history_read_failed");
        assert!(read_failure.contains("主存储"));
        assert!(!read_failure.contains("保留清理"));
        let recovered = startup_degradation_notice("history_recovered");
        assert!(recovered.contains("恢复历史"));
        assert!(!recovered.contains("保留清理"));
    }

    /// 历史恢复状态应使用独立本地化提示而不是保留清理失败文案
    #[test]
    fn recovered_history_uses_dedicated_localized_notice() {
        let notice = startup_degradation_notice("history_recovered");

        assert!(notice.contains("history_recovered"));
        assert!(notice.contains("恢复历史"));
        assert!(notice.contains("主"));
        assert!(!notice.contains("保留清理"));
        assert!(!notice.contains('/') && !notice.contains('\\'));
    }

    /// 历史恢复与降级提示即使收到带敏感消息的端口错误也只展示稳定错误码
    #[test]
    fn history_notices_ignore_raw_port_error_messages() {
        let raw_message = "open /Users/secret/private/history.sqlite failed: clipboard-secret-body";
        let read_error = PortError::new("history_read_failed", raw_message);
        let decode_error = PortError::new("history_decode_failed", raw_message);
        let write_error = PortError::new("history_write_failed", raw_message);
        let notices = [
            history_recovery_notice(&decode_error.code),
            history_unavailable_notice(&read_error.code),
            startup_degradation_notice(&read_error.code),
            startup_degradation_notice("history_recovered"),
            retention_cleanup_notice(&write_error.code),
            startup_degradation_notice(&write_error.code),
        ];

        for notice in notices {
            assert!(!notice.contains("/Users/secret"));
            assert!(!notice.contains("clipboard-secret-body"));
            assert!(!notice.contains(raw_message));
        }
    }

    /// 原始端口错误中的路径与正文不得进入脱敏日志
    #[test]
    fn port_error_logs_only_keep_stable_codes() {
        let raw_message =
            "failed to read /Users/secret/private/history.sqlite: clipboard-secret-body";
        let observer_error = PortError::new("clipboard_read_failed", raw_message);
        let listener_error = PortError::new("native_clipboard_unavailable", raw_message);
        let conflict_error = PortError::new("hotkey_conflict", raw_message);
        let unavailable_error = PortError::new("hotkey_unavailable", raw_message);
        let logs = [
            (
                clipboard_observer_log(&observer_error),
                "clipboard_read_failed",
            ),
            (
                macos_listener_unavailable_log(&listener_error),
                "native_clipboard_unavailable",
            ),
            (hotkey_conflict_log(&conflict_error), "hotkey_conflict"),
            (
                hotkey_unavailable_log(&unavailable_error),
                "hotkey_unavailable",
            ),
        ];

        for (log, code) in logs {
            assert!(log.contains(code));
            assert!(!log.contains("/Users/secret"));
            assert!(!log.contains("clipboard-secret-body"));
            assert!(!log.contains(raw_message));
        }
    }

    /// 面向用户的快捷键提示只包含稳定错误码与固定本地化文案
    #[test]
    fn hotkey_notices_redact_raw_error_messages() {
        let raw_message = "register /Users/secret/private/hotkey: clipboard-secret-body";
        let conflict = PortError::new("hotkey_conflict", raw_message);
        let unavailable = PortError::new("hotkey_unavailable", raw_message);

        let conflict_notice = hotkey_conflict_notice(&conflict);
        assert!(conflict_notice.contains("hotkey_conflict"));
        assert!(conflict_notice.contains("请在设置中重新配置"));
        assert!(!conflict_notice.contains("/Users/secret"));
        assert!(!conflict_notice.contains("clipboard-secret-body"));

        let unavailable_notice = hotkey_unavailable_notice(&unavailable);
        assert!(unavailable_notice.contains("hotkey_unavailable"));
        assert!(unavailable_notice.contains("其他功能仍可使用"));
        assert!(!unavailable_notice.contains("/Users/secret"));
        assert!(!unavailable_notice.contains("clipboard-secret-body"));
    }

    /// 未知 stdin 输入与读取错误不得回显原始文本
    #[test]
    fn stdin_diagnostics_never_echo_input_or_io_error() {
        let raw_input = "/Users/secret/private/clip.txt clipboard-secret-body";
        let notice = unknown_command_notice(raw_input);
        assert!(notice.contains("unknown_command"));
        assert!(notice.contains("search <text>"));
        assert!(!notice.contains("/Users/secret"));
        assert!(!notice.contains("clipboard-secret-body"));

        let raw_error =
            std::io::Error::other("read /Users/secret/private/stdin failed: clipboard-secret-body");
        let log = stdin_read_failed_log(&raw_error);
        assert!(log.contains("stdin_read_failed"));
        assert!(!log.contains("/Users/secret"));
        assert!(!log.contains("clipboard-secret-body"));
    }

    /// 平台监听线程长时间阻塞时，退出流程也应在限定时间内返回
    #[test]
    fn stop_capture_thread_returns_within_timeout_for_blocked_worker() {
        let blocked = thread::spawn(|| thread::sleep(Duration::from_millis(600)));
        let started = Instant::now();
        stop_capture_thread(blocked, Duration::from_millis(80));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// 启动快捷键应优先使用持久化值，仅在未配置或为空白时回退默认值
    #[test]
    fn preferred_startup_hotkey_prefers_persisted_then_default() {
        assert_eq!(
            preferred_startup_hotkey(Some("Ctrl+Alt+K"), "CmdOrCtrl+Shift+V"),
            "Ctrl+Alt+K"
        );
        assert_eq!(
            preferred_startup_hotkey(None, "CmdOrCtrl+Shift+V"),
            "CmdOrCtrl+Shift+V"
        );
        assert_eq!(
            preferred_startup_hotkey(Some("   "), "CmdOrCtrl+Shift+V"),
            "CmdOrCtrl+Shift+V"
        );
    }

    /// 设置降级提示应包含稳定错误码且不携带路径或设置原文
    #[test]
    fn settings_degradation_notice_includes_code_without_paths() {
        for code in [
            SETTINGS_CORRUPT_ERROR_CODE,
            SETTINGS_VERSION_UNSUPPORTED_ERROR_CODE,
            SETTINGS_READ_FAILED_ERROR_CODE,
            SETTINGS_WRITE_FAILED_ERROR_CODE,
        ] {
            let notice = settings_degradation_notice(code);
            assert!(notice.contains(code), "缺少稳定错误码：{notice}");
            assert!(!notice.contains('/') && !notice.contains('\\'), "{notice}");
            assert!(!notice.contains("hotkey="), "{notice}");
        }
        let raw_secret = settings_degradation_notice("clipboard-secret-body");
        assert!(!raw_secret.contains("clipboard-secret-body"));
        assert!(!raw_secret.contains("hotkey="));
        let raw_path = settings_degradation_notice("/Users/private/secret/clip.txt");
        assert!(!raw_path.contains("/Users/private"));
        assert!(raw_path.contains("安全默认值"));
    }

    /// AppKit 监听器不可用时采集端口必须保持空闲且日志不泄露内容
    #[cfg(target_os = "macos")]
    #[test]
    fn unavailable_macos_listener_stays_idle_without_fake_observations_or_leaks() {
        let raw_message =
            "NSPasteboard /Users/secret/private/clipboard failed: clipboard-secret-body";
        let mut source = macos_observation_source(Err(PortError::new(
            "native_clipboard_unavailable",
            raw_message,
        )));

        for _ in 0..3 {
            assert!(
                source
                    .next_observation()
                    .expect("不可用采集端口不应反复返回错误")
                    .is_none(),
                "不可用采集端口不得伪造观察内容"
            );
        }

        let log = macos_listener_unavailable_log(&PortError::new(
            "native_clipboard_unavailable",
            raw_message,
        ));
        assert!(log.contains("native_clipboard_unavailable"));
        assert!(log.contains("clipboard capture disabled"));
        assert!(!log.contains("pbpaste"));
        assert!(!log.contains("command polling"));
        assert!(!log.contains("/Users/secret"));
        assert!(!log.contains("clipboard-secret-body"));
    }

    /// 判断文本中是否仍包含中文字符
    ///
    /// @param text 待检查文本
    /// @return 包含中文字符时返回 `true`
    fn contains_han(text: &str) -> bool {
        text.chars().any(|ch| {
            ('\u{3400}'..='\u{4DBF}').contains(&ch) || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        })
    }

    /// 英文界面提示不得混入中文，且中英文都保留稳定错误码并脱敏原始输入
    #[test]
    fn resident_notices_localize_english_and_chinese_without_leaking_raw_errors() {
        let raw_message = "open /Users/secret/private/history.sqlite failed: clipboard-secret-body";
        let conflict = PortError::new("hotkey_conflict", raw_message);
        let unavailable = PortError::new("hotkey_unavailable", raw_message);
        let raw_input = "/Users/secret/private/clip.txt clipboard-secret-body";

        let english = [
            (
                history_recovery_notice_for(Locale::EnUs, "history_decode_failed"),
                "history_decode_failed",
                "recovery history",
            ),
            (
                history_unavailable_notice_for(Locale::EnUs, "history_read_failed"),
                "history_read_failed",
                "could not be created",
            ),
            (
                retention_cleanup_notice_for(Locale::EnUs, "history_write_failed"),
                "history_write_failed",
                "retention cleanup",
            ),
            (
                startup_degradation_notice_for(Locale::EnUs, "history_recovered"),
                "history_recovered",
                "corrupted",
            ),
            (
                startup_degradation_notice_for(Locale::EnUs, "history_read_failed"),
                "history_read_failed",
                "backup history",
            ),
            (
                hotkey_conflict_notice_for(Locale::EnUs, &conflict),
                "hotkey_conflict",
                "already in use",
            ),
            (
                hotkey_unavailable_notice_for(Locale::EnUs, &unavailable),
                "hotkey_unavailable",
                "temporarily unavailable",
            ),
            (
                unknown_command_notice_for(Locale::EnUs),
                "unknown_command",
                "Available commands",
            ),
        ];

        for (notice, code, fragment) in english {
            assert!(notice.contains(code), "缺少稳定错误码：{notice}");
            assert!(notice.contains(fragment), "缺少英文文案：{notice}");
            assert!(!contains_han(&notice), "英文提示混入中文：{notice}");
            assert!(!notice.contains("/Users/secret"));
            assert!(!notice.contains("clipboard-secret-body"));
            assert!(!notice.contains(raw_message));
        }

        let chinese_recovery = history_recovery_notice_for(Locale::ZhCn, "history_decode_failed");
        assert!(chinese_recovery.contains("恢复历史"));
        assert!(chinese_recovery.contains("history_decode_failed"));
        let chinese_conflict = hotkey_conflict_notice_for(Locale::ZhCn, &conflict);
        assert!(chinese_conflict.contains("请在设置中重新配置"));
        assert!(chinese_conflict.contains("hotkey_conflict"));
        let chinese_unknown = unknown_command_notice_for(Locale::ZhCn);
        assert!(chinese_unknown.contains("无法识别的命令"));
        assert!(!chinese_unknown.contains(raw_input));
    }

    /// 未通过稳定标识校验的错误码不得进入诊断日志或用户提示
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn untrusted_error_codes_are_redacted_from_logs_and_notices() {
        let raw_code = "/Users/private/secret/clipboard-secret-body";
        let error = PortError::new(raw_code, "open /Users/private/secret failed");

        let logs = [
            clipboard_observer_log(&error),
            macos_listener_unavailable_log(&error),
            hotkey_conflict_log(&error),
            hotkey_unavailable_log(&error),
        ];
        for log in logs {
            assert!(log.contains("unknown_error"), "日志缺少稳定后备码：{log}");
            assert!(!log.contains("/Users/private"), "日志泄露路径：{log}");
            assert!(
                !log.contains("clipboard-secret-body"),
                "日志泄露正文：{log}"
            );
        }

        let notices = [
            history_recovery_notice(&error.code),
            history_unavailable_notice(&error.code),
            retention_cleanup_notice(&error.code),
            startup_degradation_notice(&error.code),
            hotkey_conflict_notice(&error),
            hotkey_unavailable_notice(&error),
        ];
        for notice in notices {
            assert!(
                notice.contains("unknown_error"),
                "提示缺少稳定后备码：{notice}"
            );
            assert!(!notice.contains("/Users/private"), "提示泄露路径：{notice}");
            assert!(
                !notice.contains("clipboard-secret-body"),
                "提示泄露正文：{notice}"
            );
        }
    }

    /// 共享兜底端口桩必须保持空闲或返回明确不可用错误，不得伪造成功
    #[test]
    fn idle_fallback_ports_report_unavailable_instead_of_faking_success() {
        let mut observer = IdleObservationSource;
        assert!(observer
            .next_observation()
            .expect("空闲观察端口不应报错")
            .is_none());

        let record = ClipRecord {
            id: 1,
            kind: clipboard_domain::ClipKind::Text,
            preview: "sample".into(),
            plain_text: Some("sample".into()),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: clipboard_domain::SensitiveState::Normal,
        };
        let mut clipboard = IdleClipboard;
        let clipboard_error = clipboard
            .write(&record, PasteMode::Default)
            .expect_err("兜底剪切板端口不得伪造写回成功");
        assert_eq!(clipboard_error.code, "clipboard_unavailable");

        let mut foreground = IdleForeground;
        assert!(foreground.remember_current().is_ok());
        let foreground_error = foreground
            .restore_previous()
            .expect_err("兜底前台窗口端口不得伪造恢复成功");
        assert_eq!(foreground_error.code, "foreground_unavailable");

        let mut auto_paste = IdleAutoPaste;
        let paste_error = auto_paste
            .paste()
            .expect_err("兜底自动粘贴端口不得伪造粘贴成功");
        assert_eq!(paste_error.code, "auto_paste_unavailable");
    }

    /// Wayland 不可用端口桩必须返回稳定的前台恢复与自动粘贴失败码
    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_unavailable_ports_return_stable_failure_codes() {
        let mut foreground = UnavailableForeground;
        let foreground_error = foreground
            .restore_previous()
            .expect_err("Wayland 不可用前台端口必须失败");
        assert_eq!(foreground_error.code, "foreground_restore_failed");

        let mut auto_paste = UnavailableAutoPaste;
        let paste_error = auto_paste
            .paste()
            .expect_err("Wayland 不可用自动粘贴端口必须失败");
        assert_eq!(paste_error.code, "auto_paste_failed");
    }
}

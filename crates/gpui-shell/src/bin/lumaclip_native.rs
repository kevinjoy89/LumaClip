//! 运行真实 GPUI 宿主的最小常驻入口

use clipboard_domain::{ClipRecord, PasteMode};
use lumaclip_application::history::PersistentHistory;
use lumaclip_application::{
    ApplicationService, AutoPastePort, CapabilityStatus, ClipboardObservationPort, ClipboardPort,
    ForegroundWindowPort, GlobalHotkeyPort, PlatformCapabilities, PortError, StaticCapabilities,
};
use lumaclip_gpui_shell::{run_native_runtime, GpuiResidentShell, ResidentEvent, ResidentRuntime};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

const DEFAULT_GLOBAL_HOTKEY: &str = "CmdOrCtrl+Shift+V";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("--version") | Some("-V") => {
            println!("lumaclip-native {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help") | Some("-h") => {
            println!("用法：lumaclip-native [--version|--help]");
            return Ok(());
        }
        _ => {}
    }
    let history_path = std::env::var_os("LUMACLIP_HISTORY")
        .map(PathBuf::from)
        .unwrap_or_else(default_history_path);
    let history = PersistentHistory::open(&history_path)
        .or_else(|error| {
            let recovery_path = history_path.with_extension("recovery");
            eprintln!(
                "history unavailable ({}): {}; starting recovery history at {}",
                error.code,
                error.message,
                recovery_path.display()
            );
            PersistentHistory::open(recovery_path)
        })
        .map_err(|error| format!("unable to open history ({}): {}", error.code, error.message))?;
    let mut hotkey = native_hotkey();
    let hotkey_status = match hotkey.register(DEFAULT_GLOBAL_HOTKEY) {
        Ok(()) => CapabilityStatus::Available,
        Err(error) => {
            eprintln!(
                "global hotkey unavailable ({}): {}",
                error.code, error.message
            );
            CapabilityStatus::Unavailable {
                reason: error.message,
            }
        }
    };
    let service = ApplicationService::new(
        history,
        native_clipboard(),
        native_foreground(),
        native_auto_paste(),
        StaticCapabilities::new(native_capabilities(hotkey_status)),
    )
    .with_hotkey(hotkey);
    let (runtime, handle) = ResidentRuntime::channel(GpuiResidentShell::new(service));
    let capture_running = Arc::new(AtomicBool::new(true));
    let capture_running_thread = Arc::clone(&capture_running);
    let capture_thread = thread::spawn(move || {
        let mut source = native_observation_source();
        let mut last_error: Option<(String, String)> = None;
        while capture_running_thread.load(Ordering::Relaxed) {
            match source.next_observation() {
                Ok(Some(observation)) => {
                    last_error = None;
                    if handle.send(ResidentEvent::Capture(observation)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    last_error = None;
                    thread::sleep(Duration::from_millis(100));
                }
                Err(error) => {
                    let error_key = (error.code.clone(), error.message.clone());
                    if last_error.as_ref() != Some(&error_key) {
                        eprintln!(
                            "clipboard observer unavailable ({}): {}",
                            error.code, error.message
                        );
                        last_error = Some(error_key);
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }
    });
    let _report = run_native_runtime(runtime);
    capture_running.store(false, Ordering::Relaxed);
    capture_thread
        .join()
        .map_err(|_| "clipboard observer thread panicked")?;
    Ok(())
}

/// 创建当前平台的剪切板端口
///
/// @return 平台剪切板端口
fn native_clipboard() -> Box<dyn ClipboardPort> {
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

/// 创建当前平台的前台窗口端口
///
/// @return 平台前台窗口端口
fn native_foreground() -> Box<dyn ForegroundWindowPort> {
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
/// @return 平台自动粘贴端口
fn native_auto_paste() -> Box<dyn AutoPastePort> {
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

/// 创建当前平台的原生剪切板变化监听器。
fn native_observation_source() -> Box<dyn ClipboardObservationPort> {
    #[cfg(windows)]
    {
        return Box::new(lumaclip_application::windows::WindowsTextCapture::new(
            lumaclip_application::windows::native::WindowsNativeBoundary::default(),
        ));
    }
    #[cfg(target_os = "macos")]
    {
        return match lumaclip_application::macos::native::MacPasteboardChangeListener::new() {
            Ok(listener) => Box::new(lumaclip_application::macos::MacTextCapture::new(listener)),
            Err(error) => {
                eprintln!(
                    "native pasteboard listener unavailable ({}): {}; falling back to command polling",
                    error.code, error.message
                );
                Box::new(lumaclip_application::macos::MacTextCapture::new(
                    lumaclip_application::macos::native::MacNativeBoundary::default(),
                ))
            }
        };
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

/// 创建当前平台的全局快捷键端口
///
/// 纯 Wayland 会话优先使用 XDG GlobalShortcuts portal，其他平台继续使用系统快捷键库
///
/// @return 全局快捷键端口
fn native_hotkey() -> NativeHotkeyPort {
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return NativeHotkeyPort::new(
            lumaclip_application::wayland::native::WaylandPortalGlobalHotkey::default(),
        );
    }
    NativeHotkeyPort::new(lumaclip_application::native_hotkey::NativeGlobalHotkey::new())
}

/// 统一包装不同平台的全局快捷键实现
///
/// @author LumaClip Contributors
/// @since 2026-12-23
struct NativeHotkeyPort {
    inner: Box<dyn GlobalHotkeyPort>,
}

impl NativeHotkeyPort {
    /// 包装一个平台全局快捷键端口
    ///
    /// @param inner 平台全局快捷键端口
    /// @return 可交给应用服务的快捷键端口
    fn new(inner: impl GlobalHotkeyPort + 'static) -> Self {
        Self {
            inner: Box::new(inner),
        }
    }
}

impl GlobalHotkeyPort for NativeHotkeyPort {
    fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
        self.inner.register(shortcut)
    }
}

#[derive(Default)]
struct IdleObservationSource;

impl ClipboardObservationPort for IdleObservationSource {
    fn next_observation(
        &mut self,
    ) -> Result<Option<lumaclip_application::ClipboardObservation>, PortError> {
        Ok(None)
    }
}

/// 返回当前平台的历史文件路径
///
/// @return 历史文件路径
fn default_history_path() -> PathBuf {
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(root).join("LumaClip").join("history");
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

/// 探测 native GPUI 宿主启动时的平台能力。
///
/// 全局快捷键状态由启动阶段的真实注册结果覆盖；其他能力沿用各平台边界的探测结果。
///
/// @param hotkey 全局快捷键注册结果
/// @return 当前平台能力快照
fn native_capabilities(hotkey: CapabilityStatus) -> PlatformCapabilities {
    #[cfg(windows)]
    {
        let mut capabilities =
            lumaclip_application::windows::WindowsCapabilities::from_environment()
                .platform_capabilities();
        capabilities.global_hotkey = hotkey;
        return capabilities;
    }
    #[cfg(target_os = "macos")]
    {
        return lumaclip_application::macos::native::MacCommandClipboard
            .capabilities()
            .platform_capabilities_with_hotkey(hotkey);
    }
    #[cfg(target_os = "linux")]
    {
        let mut capabilities = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let detected = lumaclip_application::wayland::WaylandCapabilities::from_process();
            lumaclip_application::wayland::WaylandCapabilities::from_current_environment(
                detected.data_control.clone(),
                hotkey.clone(),
            )
            .platform_capabilities()
        } else {
            lumaclip_application::x11::X11Capabilities::from_environment().platform_capabilities()
        };
        capabilities.global_hotkey = hotkey;
        return capabilities;
    }
    #[allow(unreachable_code)]
    PlatformCapabilities {
        clipboard: CapabilityStatus::Unavailable {
            reason: "当前平台未接入剪切板边界".into(),
        },
        global_hotkey: hotkey,
        auto_paste: CapabilityStatus::Unavailable {
            reason: "当前平台未接入自动粘贴边界".into(),
        },
        foreground_window: CapabilityStatus::Unavailable {
            reason: "当前平台未接入前台窗口边界".into(),
        },
    }
}

#[derive(Default)]
struct IdleClipboard;

impl ClipboardPort for IdleClipboard {
    fn write(&mut self, _record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
        Err(PortError::new(
            "clipboard_unavailable",
            "当前平台未接入剪切板后端",
        ))
    }
}

#[derive(Default)]
struct IdleForeground;

impl ForegroundWindowPort for IdleForeground {
    fn remember_current(&mut self) -> Result<(), PortError> {
        Ok(())
    }

    fn restore_previous(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "foreground_unavailable",
            "当前平台未接入前台窗口后端",
        ))
    }
}

#[derive(Default)]
struct IdleAutoPaste;

impl AutoPastePort for IdleAutoPaste {
    fn paste(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "auto_paste_unavailable",
            "当前平台未接入自动粘贴后端",
        ))
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct UnavailableForeground;

#[cfg(target_os = "linux")]
impl ForegroundWindowPort for UnavailableForeground {
    fn restore_previous(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "foreground_restore_failed",
            "当前 Wayland 会话未提供可靠的前台窗口恢复能力",
        ))
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct UnavailableAutoPaste;

#[cfg(target_os = "linux")]
impl AutoPastePort for UnavailableAutoPaste {
    fn paste(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "auto_paste_failed",
            "当前 Wayland 会话未提供可靠的自动粘贴能力",
        ))
    }
}

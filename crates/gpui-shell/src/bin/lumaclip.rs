//! 可执行的常驻壳事件循环适配器。
//!
//! 该二进制使用 stdin 作为平台事件源，验证 GPUI/托盘/剪切板监听器应接入的统一事件
//! 边界，常驻事件循环在主线程运行，使 AppKit 与 Accessibility 调用始终位于主线程；
//! stdin 阻塞读取在工作线程解析事件并通过 `ResidentRuntimeHandle` 投递

#[cfg(target_os = "macos")]
use lumaclip_application::macos::native::{
    MacPasteboardMainThread, MacPasteboardWorkerClient, MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE,
};
use lumaclip_application::{
    fakes::{FakeAutoPaste, FakeClipboard, FakeForeground},
    history::PersistentHistory,
    settings::SettingsStore,
    ApplicationService, AutoPastePort, CapabilitiesPort, ClipboardObservationPort, ClipboardPort,
    ForegroundWindowPort, GlobalHotkeyPort, PortError, UnavailableGlobalHotkey,
};
#[cfg(not(target_os = "macos"))]
use lumaclip_application::{PlatformCapabilities, StaticCapabilities};
#[cfg(target_os = "macos")]
use lumaclip_gpui_shell::resident_support::{macos_observation_source, probe_macos_pasteboard};
use lumaclip_gpui_shell::{
    resident_support::{
        clipboard_observer_log, default_history_path, history_recovery_notice,
        history_unavailable_notice, settings_degradation_notice, startup_degradation_notice,
        stdin_read_failed_log, stop_capture_thread, unknown_command_notice,
    },
    CapturePollOutcome, CaptureRelay, GpuiResidentShell, ResidentEvent, ResidentRuntime,
    ShellInput, TrayCommand,
};
#[cfg(target_os = "macos")]
use lumaclip_gpui_shell::{HotkeyCapabilityHandle, MacCapabilitiesPort};
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::Duration;

/// macOS 主线程粘贴板客户端初始化结果
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[cfg(target_os = "macos")]
type CaptureBootstrap = Result<MacPasteboardWorkerClient, PortError>;
/// 非 macOS 平台不携带初始化结果的占位类型
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[cfg(not(target_os = "macos"))]
type CaptureBootstrap = ();

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(argument) = std::env::args().nth(1) {
        match argument.as_str() {
            "--version" | "-V" => {
                println!("LumaClip {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!("LumaClip resident shell\n\nstdin commands: open, library, search <text>, pause, settings, clear, confirm, cancel, hotkey, escape, quit");
                return Ok(());
            }
            _ => {}
        }
    }
    // 无桌面会话时先在主线程静默完成 AppKit 探测，避免后台采集线程反复输出 panic
    #[cfg(target_os = "macos")]
    probe_macos_pasteboard();
    let history_path = std::env::var_os("LUMACLIP_HISTORY")
        .map(PathBuf::from)
        .unwrap_or_else(default_history_path);
    let settings_store = SettingsStore::alongside_history(&history_path);
    let history = match PersistentHistory::open(&history_path) {
        Ok(history) => history,
        Err(error) => {
            let recovery_path = history_path.with_extension("recovery");
            eprintln!("{}", history_recovery_notice(&error.code));
            PersistentHistory::open(&recovery_path)
                .map_err(|recovery_error| history_unavailable_notice(&recovery_error.code))?
        }
    };
    if let Some(code) = history.startup_degradation() {
        eprintln!("{}", startup_degradation_notice(code));
    }
    let service = ApplicationService::new(
        history,
        native_clipboard(),
        native_foreground(),
        native_auto_paste(),
        native_capabilities_port(),
    )
    .with_hotkey(native_hotkey())
    .with_settings(settings_store);
    if let Some(degradation) = service.settings_degradation() {
        eprintln!("{}", settings_degradation_notice(&degradation.code));
    }
    let shell = GpuiResidentShell::new(service);
    #[cfg(target_os = "macos")]
    let (pasteboard_server, capture_bootstrap) = match MacPasteboardMainThread::new() {
        Ok(server) => {
            let client = server.client();
            (Some(server), Ok(client))
        }
        Err(error) => (None, Err(error)),
    };
    #[cfg(not(target_os = "macos"))]
    let capture_bootstrap = ();
    #[cfg(target_os = "macos")]
    let (mut runtime, handle) = ResidentRuntime::channel(shell);
    #[cfg(not(target_os = "macos"))]
    let (runtime, handle) = ResidentRuntime::channel(shell);
    #[cfg(target_os = "macos")]
    if let Some(mut server) = pasteboard_server {
        runtime.set_main_thread_tick(move || server.service_pending());
    }
    let capture_running = Arc::new(AtomicBool::new(true));
    let capture_running_thread = Arc::clone(&capture_running);
    let mut capture_relay = CaptureRelay::new(handle.capture_gate(), handle.clone());
    let capture_thread = thread::spawn(move || {
        let mut source = native_observation_source(capture_bootstrap);
        let mut last_error: Option<String> = None;
        while capture_running_thread.load(Ordering::Relaxed) {
            match capture_relay.poll_once(source.as_mut()) {
                Ok(
                    CapturePollOutcome::Idle
                    | CapturePollOutcome::Discarded
                    | CapturePollOutcome::Dropped
                    | CapturePollOutcome::Forwarded,
                ) => {
                    last_error = None;
                    thread::sleep(Duration::from_millis(100));
                }
                Ok(CapturePollOutcome::Closed) => break,
                Err(error) => {
                    #[cfg(target_os = "macos")]
                    if error.code == MAIN_THREAD_CLIPBOARD_CLOSED_ERROR_CODE {
                        break;
                    }
                    let error_code = error.code.clone();
                    if last_error.as_deref() != Some(error_code.as_str()) {
                        eprintln!("{}", clipboard_observer_log(&error));
                        last_error = Some(error_code);
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }
    });
    let input_error = Arc::new(Mutex::new(None::<io::Error>));
    let input_error_thread = Arc::clone(&input_error);
    let stdin_handle = handle.clone();
    let stdin_thread = thread::spawn(move || {
        for line_result in io::stdin().lock().lines() {
            let line = match line_result {
                Ok(line) => line,
                Err(error) => {
                    let notice = stdin_read_failed_log(&error);
                    eprintln!("{notice}");
                    *input_error_thread
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                        Some(io::Error::new(error.kind(), notice));
                    let _ = stdin_handle.send(ResidentEvent::Tray(TrayCommand::Quit));
                    return;
                }
            };
            let Some(event) = parse_event(&line) else {
                eprintln!("{}", unknown_command_notice(&line));
                continue;
            };
            let is_quit = line.trim() == "quit";
            if stdin_handle.send(event).is_err() {
                return;
            }
            if is_quit {
                return;
            }
        }
        // stdin 正常结束时关闭常驻运行时，与原有 EOF 退出语义一致
        let _ = stdin_handle.send(ResidentEvent::Tray(TrayCommand::Quit));
    });

    // 常驻事件循环必须在进程主线程运行，确保 AppKit/Accessibility 不在后台线程调用
    let report = runtime.run();
    capture_running.store(false, Ordering::Relaxed);
    drop(handle);
    if stdin_thread.join().is_err() {
        return Err("resident stdin thread panicked".into());
    }
    stop_capture_thread(capture_thread, Duration::from_millis(800));
    let input_error = input_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(error) = input_error {
        return Err(error.into());
    }
    eprintln!(
        "LumaClip resident runtime stopped after {} events (running={})",
        report.processed_events, report.view.running
    );
    Ok(())
}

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
    Box::new(FakeClipboard::default())
}

/// 创建当前平台的平台能力端口
///
/// macOS 每次读取快照都会重新探测剪切板与权限状态；其他平台沿用启动快照
///
/// @return 可交给应用服务的平台能力端口
fn native_capabilities_port() -> Box<dyn CapabilitiesPort> {
    #[cfg(target_os = "macos")]
    {
        let hotkey =
            HotkeyCapabilityHandle::new(lumaclip_application::CapabilityStatus::Unavailable {
                reason:
                    lumaclip_application::CapabilityUnavailableReason::MacosHotkeyLoopNotConnected,
            });
        Box::new(MacCapabilitiesPort::new(hotkey))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Box::new(StaticCapabilities::new(native_capabilities()))
    }
}

/// 探测非 macOS 平台启动时的能力快照
///
/// @return 当前平台能力快照
#[cfg(not(target_os = "macos"))]
fn native_capabilities() -> PlatformCapabilities {
    #[cfg(windows)]
    {
        return lumaclip_application::windows::native::WindowsCapabilities::from_environment()
            .platform_capabilities();
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return lumaclip_application::wayland::WaylandCapabilities::from_process()
                .platform_capabilities();
        }
        return lumaclip_application::x11::X11Capabilities::from_environment()
            .platform_capabilities();
    }
    #[allow(unreachable_code)]
    PlatformCapabilities {
        clipboard: lumaclip_application::CapabilityStatus::Unavailable {
            reason: lumaclip_application::CapabilityUnavailableReason::ClipboardBoundaryNotConnected,
        },
        global_hotkey: lumaclip_application::CapabilityStatus::Unavailable {
            reason: lumaclip_application::CapabilityUnavailableReason::GlobalHotkeyBoundaryNotConnected,
        },
        auto_paste: lumaclip_application::CapabilityStatus::Unavailable {
            reason: lumaclip_application::CapabilityUnavailableReason::AutoPasteBoundaryNotConnected,
        },
        foreground_window: lumaclip_application::CapabilityStatus::Unavailable {
            reason: lumaclip_application::CapabilityUnavailableReason::ForegroundWindowBoundaryNotConnected,
        },
    }
}

fn native_hotkey() -> Box<dyn GlobalHotkeyPort> {
    #[cfg(windows)]
    {
        return Box::new(lumaclip_application::windows::native::WindowsCommandGlobalHotkey);
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(lumaclip_application::macos::native::MacCommandGlobalHotkey);
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(lumaclip_application::wayland::native::WaylandUnavailableGlobalHotkey);
        }
        return Box::new(lumaclip_application::x11::native::X11CommandGlobalHotkey);
    }
    #[allow(unreachable_code)]
    Box::new(UnavailableGlobalHotkey)
}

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
    Box::new(FakeForeground::default())
}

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
    Box::new(FakeAutoPaste::default())
}

/// 创建当前平台的剪切板观察端口
///
/// @param bootstrap macOS 主线程粘贴板客户端初始化结果，其他平台忽略该占位值
/// @return 可交给采集线程轮询的观察端口
fn native_observation_source(_bootstrap: CaptureBootstrap) -> Box<dyn ClipboardObservationPort> {
    #[cfg(windows)]
    {
        return Box::new(lumaclip_application::windows::WindowsTextCapture::new(
            lumaclip_application::windows::native::WindowsNativeBoundary::default(),
        ));
    }
    #[cfg(target_os = "macos")]
    {
        return macos_observation_source(_bootstrap);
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

#[derive(Default)]
struct IdleObservationSource;

impl ClipboardObservationPort for IdleObservationSource {
    fn next_observation(
        &mut self,
    ) -> Result<Option<lumaclip_application::ClipboardObservation>, PortError> {
        Ok(None)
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

fn parse_event(line: &str) -> Option<ResidentEvent> {
    let trimmed = line.trim();
    let event = match trimmed {
        "open" => ResidentEvent::Tray(TrayCommand::OpenHistory),
        "library" => ResidentEvent::Tray(TrayCommand::OpenLibrary),
        "pause" => ResidentEvent::Tray(TrayCommand::PauseCapture),
        "settings" => ResidentEvent::Tray(TrayCommand::OpenSettings),
        "clear" => ResidentEvent::Tray(TrayCommand::RequestClearAll),
        "confirm" => ResidentEvent::Tray(TrayCommand::ConfirmClearAll),
        "cancel" => ResidentEvent::Tray(TrayCommand::CancelClearAll),
        "quit" => ResidentEvent::Tray(TrayCommand::Quit),
        "hotkey" => ResidentEvent::Input(ShellInput::GlobalHotkey),
        "escape" => ResidentEvent::Input(ShellInput::Escape),
        value if value.starts_with("search ") => {
            ResidentEvent::Input(ShellInput::TextInput(value[7..].to_owned()))
        }
        _ => return None,
    };
    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 原有 stdin 命令映射保持不变
    #[test]
    fn parse_event_keeps_supported_commands() {
        assert_eq!(
            parse_event("open"),
            Some(ResidentEvent::Tray(TrayCommand::OpenHistory))
        );
        assert_eq!(
            parse_event("library"),
            Some(ResidentEvent::Tray(TrayCommand::OpenLibrary))
        );
        assert_eq!(
            parse_event("pause"),
            Some(ResidentEvent::Tray(TrayCommand::PauseCapture))
        );
        assert_eq!(
            parse_event("settings"),
            Some(ResidentEvent::Tray(TrayCommand::OpenSettings))
        );
        assert_eq!(
            parse_event("clear"),
            Some(ResidentEvent::Tray(TrayCommand::RequestClearAll))
        );
        assert_eq!(
            parse_event("confirm"),
            Some(ResidentEvent::Tray(TrayCommand::ConfirmClearAll))
        );
        assert_eq!(
            parse_event("cancel"),
            Some(ResidentEvent::Tray(TrayCommand::CancelClearAll))
        );
        assert_eq!(
            parse_event("hotkey"),
            Some(ResidentEvent::Input(ShellInput::GlobalHotkey))
        );
        assert_eq!(
            parse_event("escape"),
            Some(ResidentEvent::Input(ShellInput::Escape))
        );
        assert_eq!(
            parse_event("search needle"),
            Some(ResidentEvent::Input(ShellInput::TextInput(
                "needle".to_owned()
            )))
        );
        assert_eq!(
            parse_event("search with spaces"),
            Some(ResidentEvent::Input(ShellInput::TextInput(
                "with spaces".to_owned()
            )))
        );
        assert_eq!(
            parse_event("quit"),
            Some(ResidentEvent::Tray(TrayCommand::Quit))
        );
    }

    /// 未知 stdin 命令只输出稳定错误码，不得回显路径或正文
    #[test]
    fn unknown_stdin_command_is_redacted() {
        let raw_input = "/Users/secret/private/clip.txt clipboard-secret-body";
        assert!(parse_event(raw_input).is_none());

        let notice = unknown_command_notice(raw_input);
        assert!(notice.contains("unknown_command"));
        assert!(!notice.contains("/Users/secret"));
        assert!(!notice.contains("clipboard-secret-body"));
    }

    /// stdin 读取失败日志不得透传原始 I/O 错误文本
    #[test]
    fn stdin_read_failure_is_redacted() {
        let raw_error =
            std::io::Error::other("read /Users/secret/private/stdin failed: clipboard-secret-body");
        let log = stdin_read_failed_log(&raw_error);
        assert!(log.contains("stdin_read_failed"));
        assert!(!log.contains("/Users/secret"));
        assert!(!log.contains("clipboard-secret-body"));
    }
}

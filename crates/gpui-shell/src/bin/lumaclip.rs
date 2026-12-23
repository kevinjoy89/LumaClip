//! 可执行的常驻壳事件循环适配器。
//!
//! 该二进制使用 stdin 作为平台事件源，验证 GPUI/托盘/剪切板监听器应接入的统一事件
//! 边界。真实桌面集成只需要把同样的 `ResidentEvent` 投递给 `ResidentRuntimeHandle`。

use lumaclip_application::{
    fakes::{FakeAutoPaste, FakeClipboard, FakeForeground},
    history::PersistentHistory,
    ApplicationService, AutoPastePort, ClipboardObservationPort, ClipboardPort,
    ForegroundWindowPort, GlobalHotkeyPort, PlatformCapabilities, PortError, StaticCapabilities,
    UnavailableGlobalHotkey,
};
use lumaclip_gpui_shell::{
    GpuiResidentShell, ResidentEvent, ResidentRuntime, ShellInput, TrayCommand,
};
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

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
    let history_path = std::env::var_os("LUMACLIP_HISTORY")
        .map(PathBuf::from)
        .unwrap_or_else(default_history_path);
    let history = match PersistentHistory::open(&history_path) {
        Ok(history) => history,
        Err(error) => {
            let recovery_path = history_path.with_extension("recovery");
            eprintln!(
                "history unavailable ({}): {}; starting recovery history at {}",
                error.code,
                error.message,
                recovery_path.display()
            );
            PersistentHistory::open(&recovery_path).map_err(|recovery_error| {
                format!(
                    "unable to open recovery history ({}): {}",
                    recovery_error.code, recovery_error.message
                )
            })?
        }
    };
    let service = ApplicationService::new(
        history,
        native_clipboard(),
        native_foreground(),
        native_auto_paste(),
        StaticCapabilities::new(native_capabilities()),
    )
    .with_hotkey(native_hotkey());
    let shell = GpuiResidentShell::new(service);
    let (runtime, handle) = ResidentRuntime::channel(shell);
    let capture_handle = handle.clone();
    let capture_running = Arc::new(AtomicBool::new(true));
    let capture_running_thread = Arc::clone(&capture_running);
    let capture_thread = thread::spawn(move || {
        let mut source = native_observation_source();
        let mut last_error: Option<(String, String)> = None;
        while capture_running_thread.load(Ordering::Relaxed) {
            match source.next_observation() {
                Ok(Some(observation)) => {
                    last_error = None;
                    if capture_handle
                        .send(ResidentEvent::Capture(observation))
                        .is_err()
                    {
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
    let runtime_thread = thread::spawn(move || runtime.run());

    let mut quit_requested = false;
    let mut input_error = None;
    for line_result in io::stdin().lock().lines() {
        let line = match line_result {
            Ok(line) => line,
            Err(error) => {
                eprintln!("stdin read failed: {}", error);
                input_error = Some(error);
                break;
            }
        };
        let Some(event) = parse_event(&line) else {
            eprintln!("unknown command: {}", line.trim());
            continue;
        };
        if handle.send(event).is_err() {
            break;
        }
        if line.trim() == "quit" {
            quit_requested = true;
            break;
        }
    }
    if !quit_requested {
        let _ = handle.send(ResidentEvent::Tray(TrayCommand::Quit));
    }
    drop(handle);
    capture_running.store(false, Ordering::Relaxed);

    let report = runtime_thread
        .join()
        .map_err(|_| "resident runtime thread panicked")?;
    capture_thread
        .join()
        .map_err(|_| "clipboard observer thread panicked")?;
    if let Some(error) = input_error {
        return Err(error.into());
    }
    eprintln!(
        "LumaClip resident runtime stopped after {} events (running={})",
        report.processed_events, report.view.running
    );
    Ok(())
}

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
    {
        let root = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            });
        if let Some(root) = root {
            return root.join("LumaClip").join("history");
        }
    }
    PathBuf::from("lumaclip.history")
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

fn native_capabilities() -> PlatformCapabilities {
    #[cfg(windows)]
    {
        return lumaclip_application::windows::native::WindowsCapabilities::from_environment()
            .platform_capabilities();
    }
    #[cfg(target_os = "macos")]
    {
        let clipboard = lumaclip_application::macos::native::MacNativeBoundary::default();
        return clipboard.capabilities().platform_capabilities_with_hotkey(
            lumaclip_application::CapabilityStatus::Unavailable {
                reason: "macOS 原生热键端口等待宿主消息循环接入".into(),
            },
        );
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
            reason: "当前平台未接入剪切板边界".into(),
        },
        global_hotkey: lumaclip_application::CapabilityStatus::Unavailable {
            reason: "当前平台未接入全局快捷键边界".into(),
        },
        auto_paste: lumaclip_application::CapabilityStatus::Unavailable {
            reason: "当前平台未接入自动粘贴边界".into(),
        },
        foreground_window: lumaclip_application::CapabilityStatus::Unavailable {
            reason: "当前平台未接入前台窗口边界".into(),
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
            Ok(listener) => Box::new(lumaclip_application::macos::MacTextCapture::new(listener))
                as Box<dyn ClipboardObservationPort>,
            Err(error) => {
                eprintln!(
                    "macOS AppKit clipboard listener unavailable ({}): {}; using pbpaste polling fallback",
                    error.code, error.message
                );
                Box::new(lumaclip_application::macos::MacTextCapture::new(
                    lumaclip_application::macos::native::MacNativeBoundary::default(),
                )) as Box<dyn ClipboardObservationPort>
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

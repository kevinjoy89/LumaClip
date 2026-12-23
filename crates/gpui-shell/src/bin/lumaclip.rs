//! 可执行的常驻壳事件循环适配器。
//!
//! 该二进制使用 stdin 作为平台事件源，验证 GPUI/托盘/剪切板监听器应接入的统一事件
//! 边界。真实桌面集成只需要把同样的 `ResidentEvent` 投递给 `ResidentRuntimeHandle`。

#[cfg(target_os = "linux")]
use lumaclip_application::PortError;
use lumaclip_application::{
    fakes::{FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground},
    history::PersistentHistory,
    ApplicationService, AutoPastePort, ClipboardPort, ForegroundWindowPort,
};
use lumaclip_gpui_shell::{
    GpuiResidentShell, ResidentEvent, ResidentRuntime, ShellInput, TrayCommand,
};
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::thread;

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
        FakeCapabilities::available(),
    );
    let shell = GpuiResidentShell::new(service);
    let (runtime, handle) = ResidentRuntime::channel(shell);
    let runtime_thread = thread::spawn(move || runtime.run());

    for line in io::stdin().lock().lines() {
        let line = line?;
        let Some(event) = parse_event(&line) else {
            eprintln!("unknown command: {}", line.trim());
            continue;
        };
        if handle.send(event).is_err() {
            break;
        }
        if line.trim() == "quit" {
            break;
        }
    }
    drop(handle);

    let report = runtime_thread
        .join()
        .map_err(|_| "resident runtime thread panicked")?;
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

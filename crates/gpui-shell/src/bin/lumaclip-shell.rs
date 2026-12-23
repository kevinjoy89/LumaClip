//! 可执行的常驻壳事件循环适配器。
//!
//! 该二进制使用 stdin 作为平台事件源，验证 GPUI/托盘/剪切板监听器应接入的统一事件
//! 边界。真实桌面集成只需要把同样的 `ResidentEvent` 投递给 `ResidentRuntimeHandle`。

use lumaclip_application::{
    fakes::FakeAutoPaste, fakes::FakeCapabilities, fakes::FakeClipboard, fakes::FakeForeground,
    history::PersistentHistory, ApplicationService,
};
use lumaclip_gpui_shell::{
    GpuiResidentShell, ResidentEvent, ResidentRuntime, ShellInput, TrayCommand,
};
use std::io::{self, BufRead};
use std::path::PathBuf;
use std::thread;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let history_path = std::env::var_os("LUMACLIP_HISTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("lumaclip.history"));
    let history = PersistentHistory::open(history_path)
        .map_err(|error| format!("unable to open history ({}): {}", error.code, error.message))?;
    let service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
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

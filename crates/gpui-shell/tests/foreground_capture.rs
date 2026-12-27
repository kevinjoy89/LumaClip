//! 显式唤起 Quick Picker 与 Library 时的前台窗口捕获回归测试

use clipboard_domain::{ClipKind, ClipRecord, ErrorCode, SensitiveState, SourceApp, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::{
    ApplicationService, ClipboardObservation, ForegroundWindowPort, PortError,
};
use lumaclip_gpui_shell::{GpuiResidentShell, KeyInput, ShellInput, TrayCommand};
use std::sync::{Arc, Mutex};

/// 记录捕获与恢复目标的共享状态
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct ForegroundProbeState {
    current_app: String,
    captured_apps: Vec<String>,
    restored_apps: Vec<String>,
    last_captured_app: Option<String>,
    next_capture_failure: Option<PortError>,
    next_restore_failure: Option<PortError>,
    fake: FakeForeground,
}

/// 可在测试中切换当前前台应用并观察目标更新的前台端口 fake
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone)]
struct ForegroundProbe {
    state: Arc<Mutex<ForegroundProbeState>>,
}

impl ForegroundProbe {
    /// 创建从指定当前前台应用开始的前台端口 fake
    ///
    /// @param current_app 初始前台应用标识
    /// @return 可注入应用服务并共享观察状态的前台端口
    fn new(current_app: impl Into<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ForegroundProbeState {
                current_app: current_app.into(),
                captured_apps: Vec::new(),
                restored_apps: Vec::new(),
                last_captured_app: None,
                next_capture_failure: None,
                next_restore_failure: None,
                fake: FakeForeground::default(),
            })),
        }
    }

    /// 切换模拟的当前前台应用
    ///
    /// @param current_app 新的前台应用标识
    fn set_current_app(&self, current_app: impl Into<String>) {
        self.state
            .lock()
            .expect("前台 fake 锁不应 Poison")
            .current_app = current_app.into();
    }

    /// 让下一次前台捕获返回指定错误
    ///
    /// @param error 下一次捕获失败时返回的端口错误
    fn fail_next_capture(&self, error: PortError) {
        self.state
            .lock()
            .expect("前台 fake 锁不应 Poison")
            .next_capture_failure = Some(error);
    }

    /// 读取前台捕获期间记录的应用序列
    ///
    /// @return 每次成功捕获时记录的前台应用标识
    fn captured_apps(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("前台 fake 锁不应 Poison")
            .captured_apps
            .clone()
    }

    /// 读取前台恢复期间记录的应用序列
    ///
    /// @return 每次成功恢复时记录的前台应用标识
    fn restored_apps(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("前台 fake 锁不应 Poison")
            .restored_apps
            .clone()
    }
}

impl ForegroundWindowPort for ForegroundProbe {
    /// 捕获当前模拟前台应用并记录目标
    ///
    /// @return 下一次预置失败错误或捕获成功
    fn capture_current(&mut self) -> Result<(), PortError> {
        let mut state = self.state.lock().expect("前台 fake 锁不应 Poison");
        state.fake.capture_result = state.next_capture_failure.take().map_or(Ok(()), Err);
        let result = state.fake.capture_current();
        if result.is_ok() {
            let app = state.current_app.clone();
            state.captured_apps.push(app.clone());
            state.last_captured_app = Some(app);
        }
        result
    }

    /// 恢复最近一次成功捕获的模拟前台应用
    ///
    /// @return 预置恢复错误、未捕获目标错误或恢复成功
    fn restore_previous(&mut self) -> Result<(), PortError> {
        let mut state = self.state.lock().expect("前台 fake 锁不应 Poison");
        state.fake.next_result = match state.next_restore_failure.take() {
            Some(error) => Err(error),
            None if state.last_captured_app.is_none() => Err(PortError::new(
                "foreground_restore_failed",
                "原前台窗口不可用",
            )),
            None => Ok(()),
        };
        let result = state.fake.restore_previous();
        if result.is_ok() {
            let app = state
                .last_captured_app
                .clone()
                .expect("恢复成功时此前必须捕获过前台应用");
            state.restored_apps.push(app);
        }
        result
    }
}

/// 创建普通文本历史条目
///
/// @param id 条目标识
/// @param text 条目正文
/// @return 可放入历史 fake 的记录
fn clip_record(id: i64, text: &str) -> ClipRecord {
    ClipRecord {
        id,
        kind: ClipKind::Text,
        preview: text.into(),
        plain_text: Some(text.into()),
        source_app: Some(SourceApp {
            process_name: "editor".into(),
            display_name: Some("编辑器".into()),
        }),
        created_at_ms: 100,
        last_used_at_ms: None,
        pinned: false,
        sensitive: SensitiveState::Normal,
    }
}

/// 创建接入前台探针与单条历史的常驻壳
///
/// @param foreground 前台窗口端口 fake
/// @return 可执行显式唤起流程的常驻壳
fn shell_with_foreground(foreground: ForegroundProbe) -> GpuiResidentShell {
    let service = ApplicationService::new(
        FakeHistory::with_record(clip_record(1, "target")),
        FakeClipboard::default(),
        foreground,
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    GpuiResidentShell::new(service)
}

/// 重复全局热键在 Quick Picker 逻辑可见时仍捕获新的前台目标
#[test]
fn repeated_hotkey_while_quick_picker_visible_updates_foreground_target() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    assert_eq!(foreground.captured_apps(), ["editor"]);

    foreground.set_current_app("browser");
    shell.handle_input(ShellInput::GlobalHotkey);

    assert!(shell.view().quick_picker_visible);
    assert_eq!(foreground.captured_apps(), ["editor", "browser"]);

    shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
    let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteCompleted { .. })));
    assert_eq!(foreground.restored_apps(), ["browser"]);
}

/// 重复托盘打开历史在 Quick Picker 已可见时仍捕获新的前台目标
#[test]
fn repeated_tray_open_history_updates_foreground_target() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_tray(TrayCommand::OpenHistory);
    foreground.set_current_app("terminal");
    shell.handle_tray(TrayCommand::OpenHistory);

    assert!(shell.view().quick_picker_visible);
    assert_eq!(foreground.captured_apps(), ["editor", "terminal"]);
}

/// 托盘打开 Library 后记录目标并让选择流程完成自动粘贴
#[test]
fn tray_open_library_records_foreground_for_automatic_paste() {
    let foreground = ForegroundProbe::new("notes");
    let mut shell = shell_with_foreground(foreground.clone());

    let open_events = shell.handle_tray(TrayCommand::OpenLibrary);
    assert!(open_events
        .iter()
        .all(|event| !matches!(event, UiEvent::Error { .. })));
    assert_eq!(foreground.captured_apps(), ["notes"]);

    shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
    let events = shell.handle_input(ShellInput::Key(KeyInput::Enter));

    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. })));
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteCompleted { .. })));
    assert_eq!(foreground.restored_apps(), ["notes"]);
    assert!(!shell.view().library_visible);
    assert!(!shell.view().quick_picker_visible);
}

/// Library 捕获前台目标失败时保持打开并把本地化错误显示给用户
#[test]
fn tray_open_library_capture_failure_is_visible() {
    let foreground = ForegroundProbe::new("notes");
    foreground.fail_next_capture(PortError::new(
        "foreground_capture_failed",
        "无法读取当前前台窗口",
    ));
    let mut shell = shell_with_foreground(foreground);

    let events = shell.handle_tray(TrayCommand::OpenLibrary);

    assert!(shell.view().library_visible);
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code } if *code == ErrorCode::ForegroundCaptureFailed
    )));
    assert_eq!(
        shell.ui_state().status_message.as_deref(),
        Some("无法记录原前台窗口")
    );

    shell.handle_input(ShellInput::Key(KeyInput::ArrowDown));
    let selection_events = shell.handle_input(ShellInput::Key(KeyInput::Enter));
    assert!(selection_events
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardWriteCompleted { .. })));
    assert!(selection_events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
    assert!(!shell.view().library_visible);
    assert!(shell.view().quick_picker_visible);

    let close_events = shell.handle_input(ShellInput::Escape);
    assert!(close_events.iter().any(
        |event| matches!(event, UiEvent::Error { code } if *code == ErrorCode::ForegroundRestoreFailed)
    ));
    assert!(!shell.view().quick_picker_visible);
}

/// 后台采集触发的内部刷新不得被误当成显式唤起重新捕获前台目标
#[test]
fn internal_capture_refresh_does_not_recapture_foreground() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    let capture_events = shell.handle_capture(ClipboardObservation::new("new item", None, 200));
    shell.handle_maintenance();

    assert!(capture_events
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardAdded(_))));
    assert!(shell.view().quick_picker_visible);
    assert_eq!(foreground.captured_apps(), ["editor"]);
}

/// 重复显式唤起后关闭仍恢复最新捕获的前台目标
#[test]
fn escape_after_repeated_wake_restores_latest_foreground_target() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    foreground.set_current_app("browser");
    shell.handle_input(ShellInput::GlobalHotkey);
    let events = shell.handle_input(ShellInput::Escape);

    assert!(events.is_empty());
    assert!(!shell.view().quick_picker_visible);
    assert_eq!(foreground.captured_apps(), ["editor", "browser"]);
    assert_eq!(foreground.restored_apps(), ["browser"]);
}

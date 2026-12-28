//! Quick Picker 锁定状态、失焦关闭与显式重开重置的确定性回归测试

use clipboard_domain::{ClipKind, ClipRecord, ErrorCode, SensitiveState, SourceApp, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::{ApplicationService, ForegroundWindowPort, PortError};
use lumaclip_gpui_shell::{
    FocusTarget, GpuiResidentShell, KeyInput, PickerAction, PointerInput, ShellInput, TrayCommand,
};
use std::sync::{Arc, Mutex};

/// 前台窗口探针的共享状态
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct ForegroundState {
    current_app: String,
    captured_apps: Vec<String>,
    restored_apps: Vec<String>,
    last_captured_app: Option<String>,
    next_restore_failure: Option<PortError>,
    fake: FakeForeground,
}

/// 记录捕获与恢复顺序的前台窗口端口
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone)]
struct ForegroundProbe {
    state: Arc<Mutex<ForegroundState>>,
}

impl ForegroundProbe {
    /// 创建指定当前前台应用的探针
    ///
    /// @param current_app 初始前台应用标识
    /// @return 可注入应用服务并共享观察状态的前台窗口端口
    fn new(current_app: impl Into<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ForegroundState {
                current_app: current_app.into(),
                captured_apps: Vec::new(),
                restored_apps: Vec::new(),
                last_captured_app: None,
                next_restore_failure: None,
                fake: FakeForeground::default(),
            })),
        }
    }

    /// 切换模拟的当前前台应用
    ///
    /// @param current_app 新的前台应用标识
    fn set_current_app(&self, current_app: impl Into<String>) {
        self.state.lock().expect("前台探针锁不应中毒").current_app = current_app.into();
    }

    /// 让下一次恢复原前台窗口返回指定错误
    ///
    /// @param error 下一次恢复失败时返回的端口错误
    fn fail_next_restore(&self, error: PortError) {
        self.state
            .lock()
            .expect("前台探针锁不应中毒")
            .next_restore_failure = Some(error);
    }

    /// 读取捕获过的前台应用序列
    ///
    /// @return 每次成功捕获时记录的前台应用标识
    fn captured_apps(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("前台探针锁不应中毒")
            .captured_apps
            .clone()
    }

    /// 读取恢复过的前台应用序列
    ///
    /// @return 每次成功恢复时记录的前台应用标识
    fn restored_apps(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("前台探针锁不应中毒")
            .restored_apps
            .clone()
    }
}

impl ForegroundWindowPort for ForegroundProbe {
    fn capture_current(&mut self) -> Result<(), PortError> {
        let mut state = self.state.lock().expect("前台探针锁不应中毒");
        let result = state.fake.capture_current();
        if result.is_ok() {
            let app = state.current_app.clone();
            state.captured_apps.push(app.clone());
            state.last_captured_app = Some(app);
        }
        result
    }

    fn restore_previous(&mut self) -> Result<(), PortError> {
        let mut state = self.state.lock().expect("前台探针锁不应中毒");
        if let Some(error) = state.next_restore_failure.take() {
            state.fake.next_result = Err(error);
        }
        let result = state.fake.restore_previous();
        if result.is_ok() {
            let app = state
                .last_captured_app
                .clone()
                .expect("恢复成功前必须已捕获前台应用");
            state.restored_apps.push(app);
        }
        result
    }
}

/// 创建一条普通文本历史条目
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

/// 创建接入前台探针的常驻壳
///
/// @param foreground 前台窗口端口 fake
/// @return 可执行显式唤起与失焦流程的常驻壳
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

/// 显式打开新选择器默认解锁，失焦时走 ClosePicker 恢复原前台并隐藏
#[test]
fn unlocked_picker_closes_on_window_deactivation_and_restores_foreground() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    assert!(shell.view().quick_picker_visible);
    assert!(!shell.ui_state().picker.is_locked());
    assert_eq!(foreground.captured_apps(), ["editor"]);

    let events = shell.handle_input(ShellInput::WindowDeactivated);

    assert!(events.is_empty());
    assert!(!shell.view().quick_picker_visible);
    assert_eq!(foreground.restored_apps(), ["editor"]);
    assert_eq!(foreground.captured_apps(), ["editor"]);
}

/// 锁定后失焦保持打开，并停止重复打开对原前台目标的改写
#[test]
fn locked_picker_stays_open_on_blur_and_ignores_repeated_open_target_capture() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    assert!(shell.ui_state().picker.is_locked());
    foreground.set_current_app("browser");

    shell.handle_input(ShellInput::WindowDeactivated);
    assert!(shell.view().quick_picker_visible);
    assert!(shell.ui_state().picker.is_locked());
    assert!(foreground.restored_apps().is_empty());

    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_tray(TrayCommand::OpenHistory);
    assert!(shell.view().quick_picker_visible);
    assert_eq!(foreground.captured_apps(), ["editor"]);
    assert!(foreground.restored_apps().is_empty());
}

/// 锁定保持后解锁，再次失焦仍关闭并恢复最初记录的前台目标
#[test]
fn unlocking_restores_blur_close_behavior_for_original_foreground_target() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    shell.handle_input(ShellInput::WindowDeactivated);
    assert!(shell.view().quick_picker_visible);

    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    assert!(!shell.ui_state().picker.is_locked());
    let events = shell.handle_input(ShellInput::WindowDeactivated);

    assert!(events.is_empty());
    assert!(!shell.view().quick_picker_visible);
    assert_eq!(foreground.restored_apps(), ["editor"]);
}

/// 显式重新打开会创建默认解锁的新选择器并重新捕获前台目标
#[test]
fn closing_and_explicitly_reopening_picker_resets_lock() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    shell.handle_input(ShellInput::Escape);
    assert!(!shell.view().quick_picker_visible);
    assert!(!shell.ui_state().picker.is_locked());

    foreground.set_current_app("terminal");
    shell.handle_input(ShellInput::GlobalHotkey);

    assert!(shell.view().quick_picker_visible);
    assert!(!shell.ui_state().picker.is_locked());
    assert_eq!(foreground.captured_apps(), ["editor", "terminal"]);
}

/// 前台恢复失败只产生稳定错误事件，不会阻塞失焦隐藏
#[test]
fn foreground_restore_failure_does_not_block_blur_close() {
    let foreground = ForegroundProbe::new("editor");
    foreground.fail_next_restore(PortError::new(
        "foreground_restore_failed",
        "无法恢复原前台窗口",
    ));
    let mut shell = shell_with_foreground(foreground);

    shell.handle_input(ShellInput::GlobalHotkey);
    let events = shell.handle_input(ShellInput::WindowDeactivated);

    assert!(!shell.view().quick_picker_visible);
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code } if *code == ErrorCode::ForegroundRestoreFailed
    )));
}

/// Library 与 Settings 失焦不触发 Quick Picker 关闭或前台恢复
#[test]
fn library_and_settings_ignore_window_deactivation_and_lock_command() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    shell.handle_tray(TrayCommand::OpenLibrary);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    shell.handle_input(ShellInput::WindowDeactivated);
    assert!(shell.view().library_visible);
    assert!(!shell.ui_state().picker.is_locked());
    assert!(foreground.restored_apps().is_empty());

    shell.handle_input(ShellInput::Escape);
    shell.handle_tray(TrayCommand::OpenSettings);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    shell.handle_input(ShellInput::WindowDeactivated);
    assert!(shell.view().settings_visible);
    assert!(!shell.ui_state().picker.is_locked());
    assert!(foreground.restored_apps().is_empty());
}

/// 键盘快捷键与指针锁定命令在纯 UI 状态层保持一致
#[test]
fn ui_lock_commands_toggle_and_focus_lock_button() {
    let mut ui = lumaclip_gpui_shell::UiState::default();
    let mut picker = lumaclip_gpui_shell::QuickPickerState::default();

    assert_eq!(
        ui.handle_key(KeyInput::ToggleLock),
        PickerAction::ToggleLock { locked: true }
    );
    assert!(ui.picker.is_locked());
    assert_eq!(
        picker.handle_pointer(PointerInput::ToggleLock),
        PickerAction::ToggleLock { locked: true }
    );
    assert_eq!(picker.focus(), FocusTarget::Lock);
    assert!(picker.focus_is_visible());
}

/// 快速选择器锁定仅在当前会话生效，在成功选择、切换视图或退出后自动清除
#[test]
fn picker_lock_is_session_only_and_clears_on_selection_view_switch_and_quit() {
    let foreground = ForegroundProbe::new("editor");
    let mut shell = shell_with_foreground(foreground.clone());

    // 成功选择后自动关闭并清除锁
    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    assert!(shell.ui_state().picker.is_locked());
    shell.handle_input(ShellInput::Pointer(PointerInput::SelectResult { index: 0 }));
    assert!(!shell.view().quick_picker_visible);
    assert!(!shell.ui_state().picker.is_locked());

    // 切换到 Library 清除锁
    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    assert!(shell.ui_state().picker.is_locked());
    shell.handle_tray(TrayCommand::OpenLibrary);
    assert!(!shell.ui_state().picker.is_locked());

    // 切换到 Settings 清除锁
    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    assert!(shell.ui_state().picker.is_locked());
    shell.handle_tray(TrayCommand::OpenSettings);
    assert!(!shell.ui_state().picker.is_locked());

    // 退出应用清除锁，新建会话（模拟重启）默认未锁定
    shell.handle_input(ShellInput::GlobalHotkey);
    shell.handle_input(ShellInput::ToggleQuickPickerLock);
    assert!(shell.ui_state().picker.is_locked());
    shell.handle_tray(TrayCommand::Quit);
    assert!(!shell.ui_state().picker.is_locked());

    let restarted = shell_with_foreground(foreground);
    assert!(!restarted.ui_state().picker.is_locked());
}

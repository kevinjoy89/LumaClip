//! Library 键盘焦点、维护动作激活与输入法保护回归测试
//!
//! 通过常驻壳公开输入接口验证打开 Library 时的预设焦点、Tab/Shift+Tab
//! 遍历路径、行级与全局维护动作激活，以及焦点可见性保持

use clipboard_domain::{ClipKind, ClipRecord, SensitiveState, SourceApp, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::ApplicationService;
use lumaclip_gpui_shell::{
    FocusTarget, GpuiResidentShell, KeyInput, LibraryActionTarget, ShellInput, TrayCommand,
};

/// 创建带来源应用的确定性历史条目
///
/// @param id 条目标识
/// @param preview 预览文本
/// @param created_at_ms 创建时间
/// @return 可直接放入假历史端口的历史条目
fn clip_record(id: i64, preview: &str, created_at_ms: i64) -> ClipRecord {
    ClipRecord {
        id,
        kind: ClipKind::Text,
        preview: preview.into(),
        plain_text: Some(preview.into()),
        source_app: Some(SourceApp {
            process_name: "editor".into(),
            display_name: Some("编辑器".into()),
        }),
        created_at_ms,
        last_used_at_ms: None,
        pinned: false,
        sensitive: SensitiveState::Normal,
    }
}

/// 创建带指定历史条目的常驻壳
///
/// @param records 初始历史条目
/// @return 可直接驱动键盘输入与托盘命令的常驻壳
fn shell_with_records(records: Vec<ClipRecord>) -> GpuiResidentShell {
    let service = ApplicationService::new(
        FakeHistory::with_records(records),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    GpuiResidentShell::new(service)
}

/// 读取当前 Library 逻辑焦点目标
///
/// @param shell 常驻壳
/// @return 当前焦点目标
fn focus(shell: &GpuiResidentShell) -> FocusTarget {
    shell.view().ui.focus()
}

/// 将维护动作包装为 Library 焦点目标
///
/// @param action 维护动作
/// @return 对应的焦点目标
fn library_action(action: LibraryActionTarget) -> FocusTarget {
    FocusTarget::LibraryAction(action)
}

/// 从当前焦点按 Tab 前进，直到到达指定目标
///
/// @param shell 常驻壳
/// @param target 期望到达的焦点目标
fn tab_until(shell: &mut GpuiResidentShell, target: FocusTarget) {
    for _ in 0..24 {
        if focus(shell) == target {
            return;
        }
        shell.handle_input(ShellInput::Key(KeyInput::Tab));
        assert!(shell.view().ui.focus_is_visible());
    }
    assert_eq!(focus(shell), target, "Tab 循环未能到达目标焦点");
}

/// 触发一次键盘输入
///
/// @param shell 常驻壳
/// @param key 键盘按键
/// @return 应用服务产生的事件
fn press(shell: &mut GpuiResidentShell, key: KeyInput) -> Vec<UiEvent> {
    shell.handle_input(ShellInput::Key(key))
}

/// 打开 Library 应预设搜索焦点，Tab 与 Shift+Tab 应覆盖标准控件和行级维护动作
#[test]
fn library_open_presets_search_and_tab_traverses_maintenance_targets() {
    let mut shell = shell_with_records(vec![
        clip_record(1, "first", 10),
        clip_record(2, "second", 20),
        clip_record(3, "third", 30),
    ]);

    shell.handle_tray(TrayCommand::OpenHistory);
    press(&mut shell, KeyInput::ArrowDown);
    assert_eq!(focus(&shell), FocusTarget::Result(0));

    shell.handle_tray(TrayCommand::OpenLibrary);
    assert_eq!(focus(&shell), FocusTarget::Search);
    assert!(shell.view().ui.focus_is_visible());

    let forward = [
        library_action(LibraryActionTarget::DeleteSelected),
        library_action(LibraryActionTarget::ClearHistory),
        library_action(LibraryActionTarget::ClearAll),
        library_action(LibraryActionTarget::Close),
        FocusTarget::Result(0),
        library_action(LibraryActionTarget::ToggleSelection { index: 0 }),
        library_action(LibraryActionTarget::TogglePinned { index: 0 }),
        library_action(LibraryActionTarget::DeleteResult { index: 0 }),
        library_action(LibraryActionTarget::IgnoreSource { index: 0 }),
        FocusTarget::Preview,
        FocusTarget::Search,
    ];
    for expected in forward {
        press(&mut shell, KeyInput::Tab);
        assert_eq!(focus(&shell), expected);
        assert!(shell.view().ui.focus_is_visible());
    }

    let backward = [
        FocusTarget::Preview,
        library_action(LibraryActionTarget::IgnoreSource { index: 0 }),
        library_action(LibraryActionTarget::DeleteResult { index: 0 }),
        library_action(LibraryActionTarget::TogglePinned { index: 0 }),
        library_action(LibraryActionTarget::ToggleSelection { index: 0 }),
        FocusTarget::Result(0),
        library_action(LibraryActionTarget::Close),
        library_action(LibraryActionTarget::ClearAll),
        library_action(LibraryActionTarget::ClearHistory),
        library_action(LibraryActionTarget::DeleteSelected),
        FocusTarget::Search,
    ];
    for expected in backward {
        press(&mut shell, KeyInput::ShiftTab);
        assert_eq!(focus(&shell), expected);
        assert!(shell.view().ui.focus_is_visible());
    }

    press(&mut shell, KeyInput::ArrowDown);
    press(&mut shell, KeyInput::ArrowDown);
    assert_eq!(focus(&shell), FocusTarget::Result(1));
    press(&mut shell, KeyInput::Tab);
    assert_eq!(
        focus(&shell),
        library_action(LibraryActionTarget::ToggleSelection { index: 1 })
    );
    press(&mut shell, KeyInput::Tab);
    assert_eq!(
        focus(&shell),
        library_action(LibraryActionTarget::TogglePinned { index: 1 })
    );
    press(&mut shell, KeyInput::ArrowDown);
    assert_eq!(
        focus(&shell),
        library_action(LibraryActionTarget::TogglePinned { index: 2 })
    );
    assert!(shell.view().ui.focus_is_visible());
}

/// 键盘应能激活固定、选择、忽略来源、删除、撤销和批量删除动作
#[test]
fn keyboard_activates_library_row_and_history_maintenance_actions() {
    let mut shell = shell_with_records(vec![
        clip_record(1, "first", 10),
        clip_record(2, "second", 20),
    ]);
    shell.handle_tray(TrayCommand::OpenLibrary);
    let first_id = shell.view().library.results[0].id;

    let pin = library_action(LibraryActionTarget::TogglePinned { index: 0 });
    tab_until(&mut shell, pin);
    assert!(shell.view().ui.focus_is_visible());
    press(&mut shell, KeyInput::Enter);
    assert!(shell
        .view()
        .library
        .results
        .iter()
        .find(|record| record.id == first_id)
        .is_some_and(|record| record.pinned));
    assert_eq!(focus(&shell), pin);
    assert!(shell.view().ui.focus_is_visible());

    let selection = library_action(LibraryActionTarget::ToggleSelection { index: 0 });
    tab_until(&mut shell, selection);
    press(&mut shell, KeyInput::Space);
    assert_eq!(shell.view().library.selected_ids, vec![first_id]);
    assert_eq!(focus(&shell), selection);
    assert!(shell.view().ui.focus_is_visible());

    let ignore = library_action(LibraryActionTarget::IgnoreSource { index: 0 });
    tab_until(&mut shell, ignore);
    let ignored = press(&mut shell, KeyInput::Enter);
    assert!(ignored.iter().any(|event| matches!(
        event,
        UiEvent::SourceAppIgnoreChanged { process_name, ignored: true }
            if process_name == "editor"
    )));
    assert_eq!(focus(&shell), ignore);
    assert!(shell.view().ui.focus_is_visible());

    let delete = library_action(LibraryActionTarget::DeleteResult { index: 0 });
    tab_until(&mut shell, delete);
    let deleted = press(&mut shell, KeyInput::Enter);
    assert!(deleted
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardDeleted { id } if *id == first_id)));
    assert!(!shell
        .view()
        .library
        .results
        .iter()
        .any(|record| record.id == first_id));
    assert!(shell.view().ui.focus_is_visible());

    let undo = library_action(LibraryActionTarget::UndoDelete);
    tab_until(&mut shell, undo);
    let restored = press(&mut shell, KeyInput::Enter);
    assert!(restored
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardRestored(record) if record.id == first_id)));
    assert_ne!(focus(&shell), undo);
    assert!(shell.view().ui.focus_is_visible());

    tab_until(&mut shell, FocusTarget::Result(0));
    press(&mut shell, KeyInput::Space);
    let selected_ids = shell.view().library.selected_ids.clone();
    assert!(!selected_ids.is_empty());
    tab_until(
        &mut shell,
        library_action(LibraryActionTarget::DeleteSelected),
    );
    let batch_deleted = press(&mut shell, KeyInput::Space);
    assert!(batch_deleted
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. })));
    assert!(shell.view().library.selected_ids.is_empty());
    assert!(shell.view().ui.focus_is_visible());
}

/// 键盘应覆盖清空确认、取消和关闭等 Library 全局动作
#[test]
fn keyboard_activates_library_clear_confirmation_and_close_actions() {
    let mut shell = shell_with_records(vec![
        clip_record(1, "first", 10),
        clip_record(2, "second", 20),
    ]);
    shell.handle_tray(TrayCommand::OpenLibrary);

    tab_until(&mut shell, library_action(LibraryActionTarget::ClearAll));
    let confirmation = press(&mut shell, KeyInput::Enter);
    assert_eq!(confirmation, vec![UiEvent::ClearAllConfirmationRequired]);
    assert!(shell.view().library.clear_all_confirmation_pending);

    tab_until(
        &mut shell,
        library_action(LibraryActionTarget::ConfirmClearAll),
    );
    assert!(shell.view().ui.focus_is_visible());
    press(&mut shell, KeyInput::Space);
    assert!(!shell.view().library.clear_all_confirmation_pending);
    assert!(shell.view().library.results.is_empty());
    assert!(shell.view().ui.focus_is_visible());

    let mut cancel_shell = shell_with_records(vec![
        clip_record(3, "third", 30),
        clip_record(4, "fourth", 40),
    ]);
    cancel_shell.handle_tray(TrayCommand::OpenLibrary);
    tab_until(
        &mut cancel_shell,
        library_action(LibraryActionTarget::ClearAll),
    );
    press(&mut cancel_shell, KeyInput::Enter);
    assert!(cancel_shell.view().library.clear_all_confirmation_pending);
    tab_until(
        &mut cancel_shell,
        library_action(LibraryActionTarget::CancelClearAll),
    );
    press(&mut cancel_shell, KeyInput::Space);
    assert!(!cancel_shell.view().library.clear_all_confirmation_pending);
    assert!(!cancel_shell.view().library.results.is_empty());
    assert!(cancel_shell.view().ui.focus_is_visible());

    let mut close_shell = shell_with_records(vec![clip_record(5, "fifth", 50)]);
    close_shell.handle_tray(TrayCommand::OpenLibrary);
    tab_until(&mut close_shell, library_action(LibraryActionTarget::Close));
    press(&mut close_shell, KeyInput::Enter);
    assert!(!close_shell.view().library_visible);
    assert!(close_shell.view().library.selected_ids.is_empty());

    let mut clear_history_shell = shell_with_records(vec![
        clip_record(6, "sixth", 60),
        clip_record(7, "seventh", 70),
    ]);
    clear_history_shell.handle_tray(TrayCommand::OpenLibrary);
    tab_until(
        &mut clear_history_shell,
        library_action(LibraryActionTarget::ClearHistory),
    );
    let cleared = press(&mut clear_history_shell, KeyInput::Space);
    assert!(cleared
        .iter()
        .any(|event| matches!(event, UiEvent::ClipboardDeleted { .. })));
    assert!(clear_history_shell.view().library.results.is_empty());
    assert!(clear_history_shell.view().ui.focus_is_visible());
}

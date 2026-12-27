//! 自动粘贴失败的窗口可见性与列表刷新回归测试
//!
//! 验证自动粘贴失败后 Quick Picker 保持可见并刷新最近使用排序与状态，
//! 同时请求原生宿主显式唤醒窗口，成功选择与 Esc 关闭语义保持不变

use clipboard_domain::{ClipKind, ClipRecord, SensitiveState, SourceApp, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDeferredForeground, FakeForeground,
    FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::{ApplicationService, AutoPastePort, PortError};
use lumaclip_gpui_shell::{
    FocusTarget, GpuiResidentShell, KeyInput, PointerInput, ResidentEvent, ResidentRuntime,
    ShellInput, TrayCommand,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

/// 记录自动粘贴调用次数并可预置结果的测试端口
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone)]
struct CountingAutoPaste {
    calls: Arc<AtomicUsize>,
    result: Result<(), PortError>,
}

impl CountingAutoPaste {
    /// 创建默认成功的自动粘贴测试端口
    ///
    /// @return 可克隆并读取调用次数的自动粘贴端口
    fn succeeding() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            result: Ok(()),
        }
    }

    /// 返回当前已经发生的自动粘贴调用次数
    ///
    /// @return 自动粘贴调用次数
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AutoPastePort for CountingAutoPaste {
    /// 记录一次自动粘贴调用并返回预置结果
    ///
    /// @return 预置的自动粘贴结果
    fn paste(&mut self) -> Result<(), PortError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

/// 创建用于验证排序刷新的普通文本历史条目
///
/// @param id 条目标识
/// @param preview 条目预览文本
/// @param created_at_ms 创建时间
/// @return 可直接放入 FakeHistory 的普通文本条目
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

/// 创建带两条同时间戳记录的自动粘贴失败运行时
///
/// @return 常驻运行时
fn failing_runtime() -> ResidentRuntime {
    let service = ApplicationService::new(
        FakeHistory::with_records([clip_record(1, "first", 10), clip_record(2, "second", 10)]),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::failing("auto_paste_failed", "权限不足"),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    ResidentRuntime::channel(GpuiResidentShell::new(service)).0
}

/// 创建带两条同时间戳记录的成功选择运行时
///
/// @return 常驻运行时
fn successful_runtime() -> ResidentRuntime {
    let service = ApplicationService::new(
        FakeHistory::with_records([clip_record(1, "first", 10), clip_record(2, "second", 10)]),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    ResidentRuntime::channel(GpuiResidentShell::new(service)).0
}

/// 创建剪切板写回失败的常驻运行时
///
/// @param code 写回错误的稳定代码
/// @param message 写回错误的说明
/// @return 常驻运行时、可观察的前台端口与自动粘贴端口
fn writeback_failure_runtime(
    code: &str,
    message: &str,
) -> (ResidentRuntime, FakeDeferredForeground, CountingAutoPaste) {
    let foreground = FakeDeferredForeground::new("editor");
    let auto_paste = CountingAutoPaste::succeeding();
    let service = ApplicationService::new(
        FakeHistory::with_records([clip_record(1, "first", 10), clip_record(2, "second", 10)]),
        FakeClipboard {
            next_result: Err(PortError::new(code, message)),
            ..FakeClipboard::default()
        },
        foreground.clone(),
        auto_paste.clone(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    (
        ResidentRuntime::channel(GpuiResidentShell::new(service)).0,
        foreground,
        auto_paste,
    )
}

/// 读取快速选择器当前结果标识序列
///
/// @param runtime 常驻运行时
/// @return 按当前排序排列的条目标识
fn result_ids(runtime: &ResidentRuntime) -> Vec<i64> {
    runtime
        .view()
        .ui
        .picker
        .results
        .iter()
        .map(|record| record.id)
        .collect()
}

/// 打开快速选择器并把焦点移到第二条记录
///
/// @param runtime 常驻运行时
fn focus_second_picker_result(runtime: &mut ResidentRuntime) {
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
}

/// 自动粘贴失败后保留 Quick Picker、刷新最近使用排序并请求原生宿主显式唤醒
#[test]
fn paste_failure_refreshes_order_status_and_requests_host_wake() {
    let mut runtime = failing_runtime();
    focus_second_picker_result(&mut runtime);
    assert_eq!(result_ids(&runtime), vec![1, 2]);
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(1));

    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { id, .. } if *id == 2)));
    assert!(runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);

    // mark_used 后最近使用时间更新，当前页重新排序并把选中条目置顶
    assert_eq!(result_ids(&runtime), vec![2, 1]);
    assert_eq!(
        runtime.view().ui.picker.results[0].last_used_at_ms,
        Some(11)
    );
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(0));
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("剪切板已写回，自动粘贴失败：权限不足")
    );
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
}

/// 自动粘贴失败时必须保持 Quick Picker 打开且保留原有的锁定状态
#[test]
fn auto_paste_failure_preserves_quick_picker_lock() {
    let mut runtime = failing_runtime();
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::ToggleQuickPickerLock));
    assert!(runtime.view().ui.picker.is_locked());

    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));

    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
    assert!(runtime.view().quick_picker_visible);
    assert!(runtime.view().ui.picker.is_locked());
    // 失败后仍锁定，失焦不得自动隐藏
    runtime.dispatch(ResidentEvent::Input(ShellInput::WindowDeactivated));
    assert!(runtime.view().quick_picker_visible);
}

/// 自动粘贴失败后 Esc 仍能关闭保留的 Quick Picker 且不会请求窗口唤醒
#[test]
fn escape_closes_picker_kept_visible_by_paste_failure() {
    let mut runtime = failing_runtime();
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
    assert!(runtime.view().quick_picker_visible);
    assert!(runtime.take_host_wake_request());

    let close_events = runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));
    assert!(close_events.is_empty());
    assert!(!runtime.view().quick_picker_visible);
    assert!(!runtime.take_host_wake_request());
}

/// 自动粘贴成功时仍按原语义隐藏快速选择器且不请求额外唤醒
#[test]
fn successful_selection_still_hides_picker_without_host_wake() {
    let mut runtime = successful_runtime();
    focus_second_picker_result(&mut runtime);
    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteCompleted { id } if *id == 2)));
    assert!(!runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);
    assert!(!runtime.take_host_wake_request());
}

/// 从 Library 选择后自动粘贴失败也会刷新保留 Quick Picker 的排序与状态
#[test]
fn library_selection_paste_failure_refreshes_retained_picker() {
    let mut runtime = failing_runtime();
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenLibrary));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));

    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { id, .. } if *id == 2)));
    assert!(!runtime.view().library_visible);
    assert!(runtime.view().quick_picker_visible);
    assert_eq!(result_ids(&runtime), vec![2, 1]);
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(0));
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("剪切板已写回，自动粘贴失败：权限不足")
    );
    assert!(runtime.take_host_wake_request());
}

/// 快速选择器写回失败时保留原表面、选择状态和稳定错误，不尝试恢复或自动粘贴
#[test]
fn quick_picker_writeback_failure_keeps_surface_and_skips_restore() {
    let (mut runtime, foreground, auto_paste) =
        writeback_failure_runtime("clipboard_write_failed", "系统剪切板不可用");
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::ToggleQuickPickerLock));
    let before_ids = result_ids(&runtime);
    let selected_id = runtime.view().ui.picker.results[1].id;

    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));

    assert_eq!(
        events,
        vec![UiEvent::Error {
            code: "clipboard_write_failed".into(),
            message: "系统剪切板不可用".into(),
        }]
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        UiEvent::ClipboardWriteCompleted { .. }
            | UiEvent::PasteCompleted { .. }
            | UiEvent::PasteFailed { .. }
    )));
    assert!(runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);
    assert!(runtime.view().ui.picker.is_locked());
    assert_eq!(result_ids(&runtime), before_ids);
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(1));
    assert_eq!(
        runtime
            .view()
            .ui
            .picker
            .results
            .iter()
            .find(|record| record.id == selected_id)
            .and_then(|record| record.last_used_at_ms),
        None
    );
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("剪切板写入失败")
    );
    assert_eq!(foreground.begin_calls(), 0);
    assert_eq!(foreground.drive_calls(), 0);
    assert_eq!(foreground.pending_target(), None);
    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(auto_paste.calls(), 0);
    assert!(!runtime.take_host_wake_request());
}

/// Library 写回失败时保留 Library 表面与已有选择状态，不尝试恢复或自动粘贴
#[test]
fn library_writeback_failure_keeps_surface_and_skips_restore() {
    let (mut runtime, foreground, auto_paste) =
        writeback_failure_runtime("plain_text_unavailable", "该条目没有可用的纯文本回退");
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenLibrary));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::ArrowDown)));
    let selected_id = runtime
        .view()
        .library
        .results
        .get(1)
        .expect("Library 应有第二个可聚焦条目")
        .id;
    runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Space)));
    let before_ids = runtime
        .view()
        .library
        .results
        .iter()
        .map(|record| record.id)
        .collect::<Vec<_>>();

    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Key(KeyInput::Enter)));

    assert_eq!(
        events,
        vec![UiEvent::Error {
            code: "plain_text_unavailable".into(),
            message: "该条目没有可用的纯文本回退".into(),
        }]
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        UiEvent::ClipboardWriteCompleted { .. }
            | UiEvent::PasteCompleted { .. }
            | UiEvent::PasteFailed { .. }
    )));
    assert!(runtime.view().library_visible);
    assert!(!runtime.view().quick_picker_visible);
    assert_eq!(runtime.view().library.selected_ids, vec![selected_id]);
    assert_eq!(
        runtime
            .view()
            .library
            .results
            .iter()
            .map(|record| record.id)
            .collect::<Vec<_>>(),
        before_ids
    );
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(1));
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("该条目没有可用的纯文本回退")
    );
    assert_eq!(foreground.begin_calls(), 0);
    assert_eq!(foreground.drive_calls(), 0);
    assert_eq!(foreground.pending_target(), None);
    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(auto_paste.calls(), 0);
    assert!(!runtime.take_host_wake_request());
}

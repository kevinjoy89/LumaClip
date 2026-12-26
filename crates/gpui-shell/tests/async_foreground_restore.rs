//! 挂起原前台恢复的两阶段宿主回归测试
//!
//! 验证选择流程先提交恢复请求、宿主在释放界面借用后驱动主循环、再于后续回合轮询结果，
//! 并覆盖成功、粘贴失败、恢复失败、取消、退出与阻塞式运行循环

use clipboard_domain::{ClipKind, ClipRecord, SensitiveState, SourceApp, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDeferredForeground, FakeForeground,
    FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::{ApplicationService, AutoPastePort, PortError};
use lumaclip_gpui_shell::{
    FocusTarget, GpuiResidentShell, PointerInput, ResidentEvent, ResidentRuntime, ShellInput,
    TrayCommand,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

/// 记录自动粘贴调用次数并可预置失败结果的测试端口
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone)]
struct CountingAutoPaste {
    calls: Arc<AtomicUsize>,
    result: Result<(), PortError>,
}

impl CountingAutoPaste {
    /// 创建下一次自动粘贴固定失败的测试端口
    ///
    /// @param code 自动粘贴失败的稳定错误代码
    /// @param message 自动粘贴失败的说明
    /// @return 可克隆并读取调用次数的自动粘贴端口
    fn failing(code: &str, message: &str) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            result: Err(PortError::new(code, message)),
        }
    }

    /// 返回当前已经发生的自动粘贴调用次数
    ///
    /// @return 自动粘贴调用次数
    fn paste_calls(&self) -> usize {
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

/// 创建用于验证选择与恢复的普通文本历史条目
///
/// @param id 条目标识
/// @param preview 条目预览文本
/// @param created_at_ms 创建时间
/// @return 可直接放入 FakeHistory 的普通文本条目
/// @author LumaClip Contributors
/// @since 2026-12-26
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

/// 创建使用延迟激活前台端口与指定自动粘贴端口的常驻运行时
///
/// @param records 初始历史条目
/// @param foreground 共享观察状态的异步前台端口
/// @param auto_paste 自动粘贴端口
/// @return 常驻运行时
/// @author LumaClip Contributors
/// @since 2026-12-26
fn deferred_runtime<A>(
    records: Vec<ClipRecord>,
    foreground: FakeDeferredForeground,
    auto_paste: A,
) -> ResidentRuntime
where
    A: AutoPastePort + 'static,
{
    let service = ApplicationService::new(
        FakeHistory::with_records(records),
        FakeClipboard::default(),
        foreground,
        auto_paste,
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    ResidentRuntime::channel(GpuiResidentShell::new(service)).0
}

/// 验证挂起选择必须由宿主顶层驱动后再轮询完成，成功时才隐藏选择器
#[test]
fn pending_selection_drives_then_polls_before_hiding_picker() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10), clip_record(2, "second", 20)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[1].id;
    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));

    assert_eq!(
        events,
        vec![UiEvent::ClipboardWriteCompleted { id: selected_id }]
    );
    assert_eq!(foreground.capture_calls(), 1);
    assert_eq!(foreground.begin_calls(), 1);
    assert_eq!(foreground.pending_target().as_deref(), Some("editor"));
    assert_eq!(foreground.drive_calls(), 0);
    assert!(runtime.has_pending_foreground_restore());
    assert!(runtime.view().quick_picker_visible);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);

    // 模拟原生事件泵：取得独立驱动请求并在实体借用之外驱动主循环
    let request = runtime
        .pending_foreground_restore_drive()
        .expect("挂起恢复应提供顶层主循环驱动请求");
    let generation = request.generation();
    assert_eq!(request.drive(), Ok(()));
    assert_eq!(foreground.drive_calls(), 1);
    assert_eq!(
        runtime.apply_foreground_restore_drive_result(generation, Ok(())),
        None
    );
    let completed = runtime
        .poll_pending_foreground_restore()
        .expect("目标激活后轮询应完成挂起恢复");

    assert_eq!(completed, vec![UiEvent::PasteCompleted { id: selected_id }]);
    assert!(!runtime.has_pending_foreground_restore());
    assert!(!runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);
    assert!(!runtime.take_host_wake_request());
}

/// 验证挂起恢复后的自动粘贴失败保留选择器、刷新排序并请求重新唤醒窗口
#[test]
fn pending_selection_paste_failure_keeps_picker_visible_and_wakes_host() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10), clip_record(2, "second", 10)],
        foreground.clone(),
        FakeAutoPaste::failing("auto_paste_failed", "权限不足"),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[1].id;
    let initial = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));
    assert_eq!(
        initial,
        vec![UiEvent::ClipboardWriteCompleted { id: selected_id }]
    );
    assert!(runtime.view().quick_picker_visible);

    assert_eq!(runtime.drive_pending_foreground_restore(), None);
    let events = runtime
        .poll_pending_foreground_restore()
        .expect("驱动激活后轮询应完成挂起恢复");

    assert_eq!(
        events,
        vec![UiEvent::PasteFailed {
            id: selected_id,
            reason: "权限不足".into(),
        }]
    );
    assert!(runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);
    assert_eq!(
        runtime.view().ui.picker.results[0].id,
        selected_id,
        "自动粘贴失败后应刷新最近使用排序"
    );
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(0));
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("剪切板已写回，自动粘贴失败：权限不足")
    );
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
}

/// 验证挂起恢复失败保留选择器与失败提示，且不会执行自动粘贴
#[test]
fn pending_restore_failure_keeps_picker_with_reason_and_wakes_host() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[0].id;
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    foreground.fail_next_poll(PortError::new(
        "foreground_restore_failed",
        "原前台窗口已关闭",
    ));

    let events = runtime
        .poll_pending_foreground_restore()
        .expect("恢复失败也应在轮询回合完成挂起流程");

    assert_eq!(
        events,
        vec![
            UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: "原前台窗口已关闭".into(),
            },
            UiEvent::PasteFailed {
                id: selected_id,
                reason: "原前台窗口已关闭".into(),
            },
        ]
    );
    assert!(!runtime.has_pending_foreground_restore());
    assert!(runtime.view().quick_picker_visible);
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("剪切板已写回，自动粘贴失败：原前台窗口已关闭")
    );
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
}

/// 验证顶层主循环驱动失败会结束挂起恢复、跳过自动粘贴并唤醒窗口提示失败
#[test]
fn pending_restore_drive_failure_fails_closed_and_wakes_host() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[0].id;
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    foreground.fail_next_drive(PortError::new(
        "foreground_restore_failed",
        "无法驱动主运行循环",
    ));

    assert_eq!(
        runtime.drive_pending_foreground_restore(),
        Some(vec![
            UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: "无法驱动主运行循环".into(),
            },
            UiEvent::PasteFailed {
                id: selected_id,
                reason: "无法驱动主运行循环".into(),
            },
        ])
    );
    assert_eq!(foreground.drive_calls(), 1);
    assert!(!runtime.has_pending_foreground_restore());
    assert!(runtime.view().quick_picker_visible);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
}

/// 验证关闭自动粘贴后同步恢复失败保留写回、保留选择器、唤醒宿主且显示恢复失败
#[test]
fn disabled_auto_paste_sync_restore_failure_keeps_picker_and_wakes_host() {
    let auto_paste = CountingAutoPaste::failing("auto_paste_failed", "权限不足");
    let service = ApplicationService::new(
        FakeHistory::with_records([clip_record(1, "first", 10), clip_record(2, "second", 10)]),
        FakeClipboard::default(),
        FakeForeground {
            next_result: Err(PortError::new(
                "foreground_restore_failed",
                "原前台窗口已关闭",
            )),
            ..FakeForeground::default()
        },
        auto_paste.clone(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    let mut runtime = ResidentRuntime::channel(GpuiResidentShell::new(service)).0;
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[1].id;

    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));

    assert_eq!(
        events,
        vec![
            UiEvent::ClipboardWriteCompleted { id: selected_id },
            UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: "原前台窗口已关闭".into(),
            },
        ]
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
    assert!(runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("无法恢复原前台窗口")
    );
    assert_eq!(auto_paste.paste_calls(), 0);
    assert!(!runtime.has_pending_foreground_restore());
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
    assert!(!runtime.view().auto_paste_enabled);
}

/// 验证关闭自动粘贴后轮询恢复失败仍保留写回、保留选择器并请求宿主唤醒
#[test]
fn disabled_auto_paste_poll_restore_failure_keeps_picker_and_wakes_host() {
    let foreground = FakeDeferredForeground::new("editor");
    let auto_paste = CountingAutoPaste::failing("auto_paste_failed", "权限不足");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10), clip_record(2, "second", 10)],
        foreground.clone(),
        auto_paste.clone(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));
    assert!(!runtime.view().auto_paste_enabled);
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[1].id;
    let initial = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));
    assert_eq!(
        initial,
        vec![UiEvent::ClipboardWriteCompleted { id: selected_id }]
    );
    assert!(runtime.has_pending_foreground_restore());
    assert!(runtime.view().quick_picker_visible);
    assert_eq!(runtime.drive_pending_foreground_restore(), None);
    foreground.fail_next_poll(PortError::new(
        "foreground_restore_failed",
        "原前台窗口已关闭",
    ));

    let events = runtime
        .poll_pending_foreground_restore()
        .expect("恢复失败也应在轮询回合完成挂起流程");

    assert_eq!(
        events,
        vec![UiEvent::Error {
            code: "foreground_restore_failed".into(),
            message: "原前台窗口已关闭".into(),
        }]
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event, UiEvent::PasteFailed { .. })));
    assert!(!runtime.has_pending_foreground_restore());
    assert!(runtime.view().quick_picker_visible);
    assert!(!runtime.view().library_visible);
    assert_eq!(runtime.view().ui.picker.results[0].id, selected_id);
    assert_eq!(runtime.view().ui.focus(), FocusTarget::Result(0));
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("无法恢复原前台窗口")
    );
    assert_eq!(auto_paste.paste_calls(), 0);
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
    assert!(!runtime.view().auto_paste_enabled);
}

/// 验证关闭自动粘贴后顶层驱动恢复失败仍保留写回、保留选择器并请求宿主唤醒
#[test]
fn disabled_auto_paste_drive_restore_failure_keeps_picker_and_wakes_host() {
    let foreground = FakeDeferredForeground::new("editor");
    let auto_paste = CountingAutoPaste::failing("auto_paste_failed", "权限不足");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10), clip_record(2, "second", 10)],
        foreground.clone(),
        auto_paste.clone(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let selected_id = runtime.view().ui.picker.results[1].id;
    let initial = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));
    assert_eq!(
        initial,
        vec![UiEvent::ClipboardWriteCompleted { id: selected_id }]
    );
    foreground.fail_next_drive(PortError::new(
        "foreground_restore_failed",
        "无法驱动主运行循环",
    ));

    assert_eq!(
        runtime.drive_pending_foreground_restore(),
        Some(vec![UiEvent::Error {
            code: "foreground_restore_failed".into(),
            message: "无法驱动主运行循环".into(),
        }])
    );
    assert_eq!(foreground.drive_calls(), 1);
    assert!(!runtime.has_pending_foreground_restore());
    assert!(runtime.view().quick_picker_visible);
    assert_eq!(runtime.view().ui.picker.results[0].id, selected_id);
    assert_eq!(
        runtime.view().ui.status_message.as_deref(),
        Some("无法恢复原前台窗口")
    );
    assert_eq!(auto_paste.paste_calls(), 0);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(runtime.take_host_wake_request());
    assert!(!runtime.take_host_wake_request());
    assert!(!runtime.view().auto_paste_enabled);
}

/// 验证关闭自动粘贴后关闭流程恢复失败只发普通错误且不保留选择器或唤醒宿主
#[test]
fn disabled_auto_paste_close_restore_failure_stays_plain_error_without_wake() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    assert_eq!(
        runtime.dispatch(ResidentEvent::Input(ShellInput::Escape)),
        Vec::new()
    );
    assert!(!runtime.view().quick_picker_visible);
    assert!(runtime.has_pending_foreground_restore());
    foreground.fail_next_poll(PortError::new(
        "foreground_restore_failed",
        "原前台窗口已关闭",
    ));

    let events = runtime
        .poll_pending_foreground_restore()
        .expect("关闭流程恢复失败也应结束挂起");

    assert_eq!(
        events,
        vec![UiEvent::Error {
            code: "foreground_restore_failed".into(),
            message: "原前台窗口已关闭".into(),
        }]
    );
    assert!(!runtime.has_pending_foreground_restore());
    assert!(!runtime.view().quick_picker_visible);
    assert!(!runtime.take_host_wake_request());
}

/// 验证同步关闭流程恢复失败只报告普通错误、不保留选择器也不唤醒宿主
#[test]
fn disabled_auto_paste_sync_close_restore_failure_stays_plain_error_without_wake() {
    let service = ApplicationService::new(
        FakeHistory::with_record(clip_record(1, "first", 10)),
        FakeClipboard::default(),
        FakeForeground {
            next_result: Err(PortError::new(
                "foreground_restore_failed",
                "原前台窗口已关闭",
            )),
            ..FakeForeground::default()
        },
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    let mut runtime = ResidentRuntime::channel(GpuiResidentShell::new(service)).0;
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));

    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));

    assert_eq!(
        events,
        vec![UiEvent::Error {
            code: "foreground_restore_failed".into(),
            message: "原前台窗口已关闭".into(),
        }]
    );
    assert!(!runtime.view().quick_picker_visible);
    assert!(!runtime.has_pending_foreground_restore());
    assert!(!runtime.take_host_wake_request());
}

/// 验证挂起期间按 Esc 会取消选择恢复并只保留关闭恢复，不会迟到粘贴
#[test]
fn escape_during_pending_selection_cancels_restore_without_paste() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    assert!(runtime.has_pending_foreground_restore());

    let close_events = runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));

    assert!(close_events.is_empty());
    assert!(!runtime.view().quick_picker_visible);
    assert_eq!(foreground.cancel_calls(), 1);
    assert_eq!(foreground.begin_calls(), 2);
    assert_eq!(foreground.pending_target().as_deref(), Some("editor"));
    assert!(runtime.has_pending_foreground_restore());

    assert_eq!(runtime.drive_pending_foreground_restore(), None);
    let completed = runtime
        .poll_pending_foreground_restore()
        .expect("关闭后的恢复应在激活后完成");
    assert!(completed.is_empty(), "关闭流程绝不产生自动粘贴事件");
    assert!(!runtime.has_pending_foreground_restore());
    assert!(!runtime.view().quick_picker_visible);
    assert!(!runtime.take_host_wake_request());
}

/// 验证挂起期间的新选择替换旧目标，只对最新条目完成一次自动粘贴
#[test]
fn new_selection_during_pending_restore_only_pastes_latest_item() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10), clip_record(2, "second", 20)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    let first_id = runtime.view().ui.picker.results[0].id;
    let second_id = runtime.view().ui.picker.results[1].id;
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    let replacement = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 1 },
    )));

    assert_eq!(
        replacement,
        vec![UiEvent::ClipboardWriteCompleted { id: second_id }]
    );
    assert_eq!(foreground.cancel_calls(), 1);
    assert_eq!(foreground.begin_calls(), 2);
    assert_ne!(first_id, second_id);
    assert_eq!(runtime.drive_pending_foreground_restore(), None);
    assert_eq!(
        runtime.poll_pending_foreground_restore(),
        Some(vec![UiEvent::PasteCompleted { id: second_id }])
    );
    assert_eq!(foreground.drive_calls(), 1);
    assert!(!runtime.view().quick_picker_visible);
}

/// 验证挂起期间退出程序会取消端口等待状态且不再唤醒窗口
#[test]
fn quit_during_pending_restore_cancels_port_state() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::Quit));

    assert!(!runtime.view().running);
    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(foreground.cancel_calls(), 1);
    assert_eq!(foreground.pending_target(), None);
    assert!(runtime.pending_foreground_restore_drive().is_none());
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(!runtime.take_host_wake_request());
}

/// 验证挂起期间关闭自动粘贴与打开设置都会取消旧恢复且不产生粘贴
#[test]
fn pending_selection_cancelled_by_auto_paste_toggle_or_settings() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenHistory));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));

    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(foreground.cancel_calls(), 1);
    assert_eq!(foreground.pending_target(), None);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(runtime.view().quick_picker_visible);

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: true,
    }));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    assert!(runtime.has_pending_foreground_restore());
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenSettings));

    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(foreground.cancel_calls(), 2);
    assert_eq!(foreground.pending_target(), None);
    assert!(runtime.view().settings_visible);
    assert!(!runtime.view().quick_picker_visible);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(!runtime.take_host_wake_request());
}

/// 验证阻塞式运行循环在等待事件时驱动主循环并轮询完成挂起恢复
#[test]
fn blocking_run_drives_and_completes_pending_restore() {
    let foreground = FakeDeferredForeground::new("editor");
    let service = ApplicationService::new(
        FakeHistory::with_record(clip_record(1, "first", 10)),
        FakeClipboard::default(),
        foreground.clone(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(FakeGlobalHotkey::default());
    let (runtime, handle) = ResidentRuntime::channel(GpuiResidentShell::new(service));
    let runner = thread::spawn(move || runtime.run());

    handle
        .send(ResidentEvent::Tray(TrayCommand::OpenHistory))
        .expect("运行循环应接收打开事件");
    handle
        .send(ResidentEvent::Input(ShellInput::Pointer(
            PointerInput::SelectResult { index: 0 },
        )))
        .expect("运行循环应接收选择事件");
    let deadline = Instant::now() + Duration::from_secs(2);
    while foreground.drive_calls() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        foreground.drive_calls(),
        1,
        "阻塞式运行循环应在挂起后驱动平台主循环"
    );
    while foreground.pending_target().is_some() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        foreground.pending_target(),
        None,
        "驱动激活后应轮询完成恢复"
    );

    handle
        .send(ResidentEvent::Tray(TrayCommand::Quit))
        .expect("运行循环应接收退出事件");
    let report = runner.join().expect("运行线程不应 panic");
    assert!(!report.view.running);
    assert!(!report.view.quick_picker_visible);
}

/// 验证 Library 挂起选择期间按 Esc 或关闭按钮会取消恢复且不再迟到粘贴
#[test]
fn library_close_during_pending_selection_cancels_restore() {
    let foreground = FakeDeferredForeground::new("editor");
    let mut runtime = deferred_runtime(
        vec![clip_record(1, "first", 10)],
        foreground.clone(),
        FakeAutoPaste::default(),
    );
    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenLibrary));
    let events = runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    assert_eq!(events, vec![UiEvent::ClipboardWriteCompleted { id: 1 }]);
    assert!(runtime.view().library_visible);
    assert!(runtime.has_pending_foreground_restore());

    let escape_events = runtime.dispatch(ResidentEvent::Input(ShellInput::Escape));

    assert!(escape_events.is_empty());
    assert!(!runtime.view().library_visible);
    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(foreground.cancel_calls(), 1);
    assert_eq!(foreground.pending_target(), None);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(!runtime.take_host_wake_request());

    runtime.dispatch(ResidentEvent::Tray(TrayCommand::OpenLibrary));
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::SelectResult { index: 0 },
    )));
    assert!(runtime.has_pending_foreground_restore());
    runtime.dispatch(ResidentEvent::Input(ShellInput::Pointer(
        PointerInput::CloseClicked,
    )));

    assert!(!runtime.view().library_visible);
    assert!(!runtime.has_pending_foreground_restore());
    assert_eq!(foreground.cancel_calls(), 2);
    assert_eq!(foreground.pending_target(), None);
    assert_eq!(runtime.poll_pending_foreground_restore(), None);
    assert!(!runtime.take_host_wake_request());
}

//! 错误原因与通知/诊断脱敏回归测试
//!
//! 验证外部端口错误即使携带绝对路径或剪贴板正文，也不会进入通知正文或诊断日志
//!
//! @author LumaClip Contributors
//! @since 2026-12-26

use clipboard_domain::{PinnedFilter, SearchQuery, UiCommand, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDiagnostics, FakeForeground, FakeHistory,
    FakeNotifications, FakeThumbnail,
};
use lumaclip_application::{ApplicationService, ClipboardObservation, PortError};

/// 构造同时含绝对路径与剪贴板正文的不可信端口错误
///
/// @param code 端口错误代码
/// @return 带敏感说明的端口错误
fn untrusted_port_error(code: &str) -> PortError {
    PortError::new(
        code,
        "open /Users/private/secret/clip.txt failed: clipboard-secret-body",
    )
}

/// 缩略图降级通知与诊断不得泄露端口原始错误中的路径或剪贴板正文
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[test]
fn thumbnail_degradation_notifications_and_diagnostics_are_redacted() {
    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let notifications = FakeNotifications::default();
    let notification_events = notifications.notifications.clone();
    let thumbnail = FakeThumbnail {
        schedule_error: Some(untrusted_port_error("thumbnail_queue_full")),
        ..FakeThumbnail::default()
    };
    let mut service = ApplicationService::new(
        FakeHistory::default(),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_diagnostics(diagnostics)
    .with_notifications(notifications)
    .with_thumbnail(thumbnail);

    let events = service.capture(ClipboardObservation::new("normal-control-content", None, 1));

    let serialized_events = format!("{events:?}");
    assert!(!serialized_events.contains("/Users/private"));
    assert!(!serialized_events.contains("clipboard-secret-body"));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code, message }
            if code == "thumbnail_queue_full" && message.contains("剪切板历史仍已保存")
    )));

    let recorded = diagnostic_events.lock().expect("诊断记录锁不应中毒");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].code, "thumbnail_queue_full");
    assert!(!recorded[0].message.contains("/Users/private"));
    assert!(!recorded[0].message.contains("clipboard-secret-body"));

    let notified = notification_events.lock().expect("通知记录锁不应中毒");
    assert_eq!(notified.len(), 1);
    assert_eq!(notified[0].code, "thumbnail_degraded");
    assert!(!notified[0].message.contains("/Users/private"));
    assert!(!notified[0].message.contains("clipboard-secret-body"));
    assert!(!notified[0].message.contains("normal-control-content"));
}

/// 外部端口错误进入诊断时只记录稳定错误码与固定说明
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[test]
fn port_error_diagnostics_keep_only_stable_code_and_fixed_message() {
    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let mut service = ApplicationService::new(
        FakeHistory::default().failing_search(untrusted_port_error("history_unavailable")),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_diagnostics(diagnostics);

    let _events = service.handle(UiCommand::Search(SearchQuery {
        text: String::new(),
        offset: 0,
        limit: 10,
        kind: None,
        pinned_filter: PinnedFilter::All,
    }));

    let recorded = diagnostic_events.lock().expect("诊断记录锁不应中毒");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].code, "history_unavailable");
    assert_eq!(recorded[0].message, "外部端口操作失败");
    assert!(!recorded[0].message.contains("/Users/private"));
    assert!(!recorded[0].message.contains("clipboard-secret-body"));
}
